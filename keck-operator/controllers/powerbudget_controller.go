// SPDX-License-Identifier: Apache-2.0

package controllers

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"os"
	"strings"
	"time"

	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/runtime"
	ctrl "sigs.k8s.io/controller-runtime"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/log"

	keckv1alpha1 "github.com/avivgt/keck/keck-operator/api/v1alpha1"
)

const powerBudgetRequeue = 30 * time.Second

// PowerQuerier returns current namespace power in watts from the controller API.
type PowerQuerier interface {
	NamespaceWatts(ctx context.Context, namespace string) (float64, error)
}

// BudgetAlerter notifies an external webhook when a budget is exceeded.
type BudgetAlerter interface {
	Notify(ctx context.Context, webhook string, budget *keckv1alpha1.PowerBudget) error
}

// PowerBudgetReconciler reconciles PowerBudget objects.
// Queries keck-controller for live namespace power and updates status.
type PowerBudgetReconciler struct {
	client.Client
	Scheme  *runtime.Scheme
	Querier PowerQuerier
	Alerter BudgetAlerter
}

// ControllerPowerClient GETs /api/v1/namespaces from keck-controller.
type ControllerPowerClient struct {
	BaseURL string
	APIKey  string
	HTTP    *http.Client
}

type namespacePowerJSON struct {
	Namespace  string  `json:"namespace"`
	TotalWatts float64 `json:"total_watts"`
}

func (c *ControllerPowerClient) NamespaceWatts(ctx context.Context, namespace string) (float64, error) {
	if c.HTTP == nil {
		c.HTTP = http.DefaultClient
	}
	url := strings.TrimRight(c.BaseURL, "/") + "/api/v1/namespaces"
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, url, nil)
	if err != nil {
		return 0, err
	}
	if c.APIKey != "" {
		req.Header.Set("Authorization", "Bearer "+c.APIKey)
	}

	resp, err := c.HTTP.Do(req)
	if err != nil {
		return 0, err
	}
	defer resp.Body.Close()
	body, err := io.ReadAll(io.LimitReader(resp.Body, 1<<20))
	if err != nil {
		return 0, err
	}
	if resp.StatusCode != http.StatusOK {
		return 0, fmt.Errorf("controller returned %s: %s", resp.Status, body)
	}

	var list []namespacePowerJSON
	if err := json.Unmarshal(body, &list); err != nil {
		return 0, fmt.Errorf("decode namespaces: %w", err)
	}
	for _, ns := range list {
		if ns.Namespace == namespace {
			return ns.TotalWatts, nil
		}
	}
	return 0, nil
}

// HTTPAlerter POSTs a JSON payload to a PowerBudget alert webhook.
type HTTPAlerter struct {
	HTTP *http.Client
}

func (a *HTTPAlerter) Notify(ctx context.Context, webhook string, budget *keckv1alpha1.PowerBudget) error {
	if webhook == "" {
		return nil
	}
	if a.HTTP == nil {
		a.HTTP = http.DefaultClient
	}
	payload, err := json.Marshal(map[string]any{
		"namespace":    budget.Namespace,
		"name":         budget.Name,
		"maxWatts":     budget.Spec.MaxWatts,
		"currentWatts": budget.Status.CurrentWatts,
		"usagePercent": budget.Status.UsagePercent,
		"exceeded":     budget.Status.Exceeded,
		"action":       budget.Spec.Action,
	})
	if err != nil {
		return err
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, webhook, bytes.NewReader(payload))
	if err != nil {
		return err
	}
	req.Header.Set("Content-Type", "application/json")
	resp, err := a.HTTP.Do(req)
	if err != nil {
		return err
	}
	defer resp.Body.Close()
	_, _ = io.Copy(io.Discard, io.LimitReader(resp.Body, 1<<16))
	if resp.StatusCode >= 300 {
		return fmt.Errorf("webhook returned %s", resp.Status)
	}
	return nil
}

func NewControllerPowerClientFromEnv() *ControllerPowerClient {
	base := os.Getenv("KECK_CONTROLLER_URL")
	if base == "" {
		base = "http://keck-controller.keck-system.svc:8080"
	}
	return &ControllerPowerClient{
		BaseURL: base,
		APIKey:  os.Getenv("KECK_API_KEY"),
		HTTP:    &http.Client{Timeout: 5 * time.Second},
	}
}

// +kubebuilder:rbac:groups=keck.io,resources=powerbudgets,verbs=get;list;watch;create;update;patch;delete
// +kubebuilder:rbac:groups=keck.io,resources=powerbudgets/status,verbs=get;update;patch

func (r *PowerBudgetReconciler) Reconcile(ctx context.Context, req ctrl.Request) (ctrl.Result, error) {
	logger := log.FromContext(ctx)

	var budget keckv1alpha1.PowerBudget
	if err := r.Get(ctx, req.NamespacedName, &budget); err != nil {
		return ctrl.Result{}, client.IgnoreNotFound(err)
	}

	logger.Info("Reconciling PowerBudget",
		"namespace", budget.Namespace,
		"maxWatts", budget.Spec.MaxWatts,
		"action", budget.Spec.Action,
	)

	if r.Querier != nil {
		watts, err := r.Querier.NamespaceWatts(ctx, budget.Namespace)
		if err != nil {
			logger.Error(err, "Failed to query controller for namespace power")
			return ctrl.Result{RequeueAfter: powerBudgetRequeue}, nil
		}
		budget.Status.CurrentWatts = watts
	}

	budget.Status.LastUpdated = metav1.Now()

	if budget.Spec.MaxWatts > 0 && budget.Status.CurrentWatts > budget.Spec.MaxWatts {
		budget.Status.Exceeded = true
		budget.Status.UsagePercent = fmt.Sprintf("%.0f%%",
			(budget.Status.CurrentWatts/budget.Spec.MaxWatts)*100)

		logger.Info("PowerBudget exceeded",
			"namespace", budget.Namespace,
			"current", budget.Status.CurrentWatts,
			"max", budget.Spec.MaxWatts,
		)

		if budget.Spec.Action == "alert" && budget.Spec.AlertWebhook != "" && r.Alerter != nil {
			if err := r.Alerter.Notify(ctx, budget.Spec.AlertWebhook, &budget); err != nil {
				logger.Error(err, "Failed to send PowerBudget alert webhook")
			}
		}
	} else {
		budget.Status.Exceeded = false
		if budget.Spec.MaxWatts > 0 {
			budget.Status.UsagePercent = fmt.Sprintf("%.0f%%",
				(budget.Status.CurrentWatts/budget.Spec.MaxWatts)*100)
		}
	}

	if err := r.Status().Update(ctx, &budget); err != nil {
		logger.Error(err, "Failed to update PowerBudget status")
		return ctrl.Result{}, err
	}

	return ctrl.Result{RequeueAfter: powerBudgetRequeue}, nil
}

func (r *PowerBudgetReconciler) SetupWithManager(mgr ctrl.Manager) error {
	return ctrl.NewControllerManagedBy(mgr).
		For(&keckv1alpha1.PowerBudget{}).
		Complete(r)
}
