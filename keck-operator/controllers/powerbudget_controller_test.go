// SPDX-License-Identifier: Apache-2.0

package controllers

import (
	"bytes"
	"context"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"testing"

	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/types"
	ctrl "sigs.k8s.io/controller-runtime"
	"sigs.k8s.io/controller-runtime/pkg/client/fake"

	keckv1alpha1 "github.com/avivgt/keck/keck-operator/api/v1alpha1"
)

func newPowerBudget(name, namespace string, maxWatts float64) *keckv1alpha1.PowerBudget {
	return &keckv1alpha1.PowerBudget{
		TypeMeta: metav1.TypeMeta{
			APIVersion: "keck.io/v1alpha1",
			Kind:       "PowerBudget",
		},
		ObjectMeta: metav1.ObjectMeta{
			Name:      name,
			Namespace: namespace,
		},
		Spec: keckv1alpha1.PowerBudgetSpec{
			MaxWatts: maxWatts,
			Action:   "alert",
		},
	}
}

func TestPowerBudgetReconcileNotFound(t *testing.T) {
	scheme := newScheme()
	client := fake.NewClientBuilder().
		WithScheme(scheme).
		Build()

	reconciler := &PowerBudgetReconciler{Client: client, Scheme: scheme}
	req := ctrl.Request{NamespacedName: types.NamespacedName{
		Name:      "nonexistent",
		Namespace: "default",
	}}

	result, err := reconciler.Reconcile(context.Background(), req)
	if err != nil {
		t.Fatalf("reconcile should not error for not found: %v", err)
	}
	if result.Requeue {
		t.Error("should not requeue for not found")
	}
}

func TestPowerBudgetReconcileBasic(t *testing.T) {
	scheme := newScheme()
	budget := newPowerBudget("test-budget", "production", 500.0)

	client := fake.NewClientBuilder().
		WithScheme(scheme).
		WithObjects(budget).
		WithStatusSubresource(budget).
		Build()

	reconciler := &PowerBudgetReconciler{Client: client, Scheme: scheme}
	req := ctrl.Request{NamespacedName: types.NamespacedName{
		Name:      "test-budget",
		Namespace: "production",
	}}

	_, err := reconciler.Reconcile(context.Background(), req)
	if err != nil {
		t.Fatalf("reconcile failed: %v", err)
	}

	// Verify status was updated
	updated := &keckv1alpha1.PowerBudget{}
	err = client.Get(context.Background(), req.NamespacedName, updated)
	if err != nil {
		t.Fatalf("failed to get budget: %v", err)
	}
	if updated.Status.LastUpdated.IsZero() {
		t.Error("LastUpdated should be set")
	}
}

func TestPowerBudgetExceeded(t *testing.T) {
	scheme := newScheme()
	budget := newPowerBudget("test-budget", "production", 100.0)
	budget.Status.CurrentWatts = 150.0 // Exceeds 100W budget

	client := fake.NewClientBuilder().
		WithScheme(scheme).
		WithObjects(budget).
		WithStatusSubresource(budget).
		Build()

	reconciler := &PowerBudgetReconciler{Client: client, Scheme: scheme}
	req := ctrl.Request{NamespacedName: types.NamespacedName{
		Name:      "test-budget",
		Namespace: "production",
	}}

	_, err := reconciler.Reconcile(context.Background(), req)
	if err != nil {
		t.Fatalf("reconcile failed: %v", err)
	}

	updated := &keckv1alpha1.PowerBudget{}
	_ = client.Get(context.Background(), req.NamespacedName, updated)
	if !updated.Status.Exceeded {
		t.Error("budget should be marked as exceeded")
	}
	if updated.Status.UsagePercent != "150%" {
		t.Errorf("expected 150%%, got %s", updated.Status.UsagePercent)
	}
}

func TestPowerBudgetNotExceeded(t *testing.T) {
	scheme := newScheme()
	budget := newPowerBudget("test-budget", "production", 500.0)
	budget.Status.CurrentWatts = 200.0

	client := fake.NewClientBuilder().
		WithScheme(scheme).
		WithObjects(budget).
		WithStatusSubresource(budget).
		Build()

	reconciler := &PowerBudgetReconciler{Client: client, Scheme: scheme}
	req := ctrl.Request{NamespacedName: types.NamespacedName{
		Name:      "test-budget",
		Namespace: "production",
	}}

	_, err := reconciler.Reconcile(context.Background(), req)
	if err != nil {
		t.Fatalf("reconcile failed: %v", err)
	}

	updated := &keckv1alpha1.PowerBudget{}
	_ = client.Get(context.Background(), req.NamespacedName, updated)
	if updated.Status.Exceeded {
		t.Error("budget should not be exceeded")
	}
	if updated.Status.UsagePercent != "40%" {
		t.Errorf("expected 40%%, got %s", updated.Status.UsagePercent)
	}
}

func TestPowerBudgetUsesControllerWatts(t *testing.T) {
	scheme := newScheme()
	budget := newPowerBudget("test-budget", "production", 500.0)

	client := fake.NewClientBuilder().
		WithScheme(scheme).
		WithObjects(budget).
		WithStatusSubresource(budget).
		Build()

	querier := &fakeQuerier{watts: 250}
	reconciler := &PowerBudgetReconciler{Client: client, Scheme: scheme, Querier: querier}
	req := ctrl.Request{NamespacedName: types.NamespacedName{
		Name:      "test-budget",
		Namespace: "production",
	}}

	result, err := reconciler.Reconcile(context.Background(), req)
	if err != nil {
		t.Fatalf("reconcile failed: %v", err)
	}
	if result.RequeueAfter == 0 {
		t.Error("expected periodic requeue so status stays current")
	}
	if querier.gotNS != "production" {
		t.Errorf("queried namespace %q, want production", querier.gotNS)
	}

	updated := &keckv1alpha1.PowerBudget{}
	_ = client.Get(context.Background(), req.NamespacedName, updated)
	if updated.Status.CurrentWatts != 250 {
		t.Errorf("CurrentWatts = %v, want 250", updated.Status.CurrentWatts)
	}
	if updated.Status.Exceeded {
		t.Error("250W of 500W should not be exceeded")
	}
	if updated.Status.UsagePercent != "50%" {
		t.Errorf("UsagePercent = %s, want 50%%", updated.Status.UsagePercent)
	}
}

func TestPowerBudgetExceededFromQuery(t *testing.T) {
	scheme := newScheme()
	budget := newPowerBudget("test-budget", "production", 100.0)

	client := fake.NewClientBuilder().
		WithScheme(scheme).
		WithObjects(budget).
		WithStatusSubresource(budget).
		Build()

	reconciler := &PowerBudgetReconciler{
		Client:  client,
		Scheme:  scheme,
		Querier: &fakeQuerier{watts: 150},
	}
	req := ctrl.Request{NamespacedName: types.NamespacedName{
		Name:      "test-budget",
		Namespace: "production",
	}}

	_, err := reconciler.Reconcile(context.Background(), req)
	if err != nil {
		t.Fatalf("reconcile failed: %v", err)
	}

	updated := &keckv1alpha1.PowerBudget{}
	_ = client.Get(context.Background(), req.NamespacedName, updated)
	if !updated.Status.Exceeded {
		t.Error("budget should be marked as exceeded")
	}
	if updated.Status.UsagePercent != "150%" {
		t.Errorf("expected 150%%, got %s", updated.Status.UsagePercent)
	}
}

func TestPowerBudgetQueryErrorDoesNotClearStatus(t *testing.T) {
	scheme := newScheme()
	budget := newPowerBudget("test-budget", "production", 500.0)
	budget.Status.CurrentWatts = 80

	client := fake.NewClientBuilder().
		WithScheme(scheme).
		WithObjects(budget).
		WithStatusSubresource(budget).
		Build()

	reconciler := &PowerBudgetReconciler{
		Client:  client,
		Scheme:  scheme,
		Querier: &fakeQuerier{err: fmt.Errorf("controller down")},
	}
	req := ctrl.Request{NamespacedName: types.NamespacedName{
		Name:      "test-budget",
		Namespace: "production",
	}}

	result, err := reconciler.Reconcile(context.Background(), req)
	if err != nil {
		t.Fatalf("query errors should requeue, not fail hard: %v", err)
	}
	if result.RequeueAfter == 0 {
		t.Error("expected requeue after query error")
	}

	updated := &keckv1alpha1.PowerBudget{}
	_ = client.Get(context.Background(), req.NamespacedName, updated)
	if updated.Status.CurrentWatts != 80 {
		t.Errorf("CurrentWatts cleared to %v, want last known 80", updated.Status.CurrentWatts)
	}
}

func TestPowerBudgetAlertWebhookFiredWhenExceeded(t *testing.T) {
	scheme := newScheme()
	budget := newPowerBudget("test-budget", "production", 100.0)
	budget.Spec.Action = "alert"
	budget.Spec.AlertWebhook = "http://alerts.example/hook"

	client := fake.NewClientBuilder().
		WithScheme(scheme).
		WithObjects(budget).
		WithStatusSubresource(budget).
		Build()

	alerter := &fakeAlerter{}
	reconciler := &PowerBudgetReconciler{
		Client:  client,
		Scheme:  scheme,
		Querier: &fakeQuerier{watts: 200},
		Alerter: alerter,
	}
	req := ctrl.Request{NamespacedName: types.NamespacedName{
		Name:      "test-budget",
		Namespace: "production",
	}}

	_, err := reconciler.Reconcile(context.Background(), req)
	if err != nil {
		t.Fatalf("reconcile failed: %v", err)
	}
	if alerter.calls != 1 {
		t.Errorf("alert calls = %d, want 1", alerter.calls)
	}
}

func TestControllerPowerClientParsesNamespaceList(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/api/v1/namespaces" {
			t.Errorf("path = %s, want /api/v1/namespaces", r.URL.Path)
		}
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write([]byte(`[
			{"namespace":"kube-system","total_watts":12.5},
			{"namespace":"production","total_watts":321.75}
		]`))
	}))
	defer server.Close()

	client := &ControllerPowerClient{
		BaseURL: server.URL,
		HTTP:    server.Client(),
	}
	watts, err := client.NamespaceWatts(context.Background(), "production")
	if err != nil {
		t.Fatalf("NamespaceWatts: %v", err)
	}
	if watts != 321.75 {
		t.Errorf("watts = %v, want 321.75", watts)
	}
}

func TestControllerPowerClientMissingNamespaceIsZero(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte(`[{"namespace":"other","total_watts":9}]`))
	}))
	defer server.Close()

	client := &ControllerPowerClient{BaseURL: server.URL, HTTP: server.Client()}
	watts, err := client.NamespaceWatts(context.Background(), "production")
	if err != nil {
		t.Fatalf("missing namespace should be 0W, not error: %v", err)
	}
	if watts != 0 {
		t.Errorf("watts = %v, want 0", watts)
	}
}

func TestWebhookAlerterPostsJSON(t *testing.T) {
	var gotBody []byte
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		gotBody, _ = io.ReadAll(r.Body)
		w.WriteHeader(http.StatusOK)
	}))
	defer server.Close()

	alerter := &HTTPAlerter{HTTP: server.Client()}
	budget := newPowerBudget("test-budget", "production", 100)
	budget.Status.CurrentWatts = 150
	budget.Status.Exceeded = true
	budget.Spec.AlertWebhook = server.URL

	if err := alerter.Notify(context.Background(), budget.Spec.AlertWebhook, budget); err != nil {
		t.Fatalf("Notify: %v", err)
	}
	if !bytes.Contains(gotBody, []byte(`"namespace":"production"`)) {
		t.Errorf("payload missing namespace: %s", gotBody)
	}
	if !bytes.Contains(gotBody, []byte(`"currentWatts":150`)) {
		t.Errorf("payload missing currentWatts: %s", gotBody)
	}
}

type fakeQuerier struct {
	watts float64
	err   error
	gotNS string
}

func (f *fakeQuerier) NamespaceWatts(_ context.Context, ns string) (float64, error) {
	f.gotNS = ns
	return f.watts, f.err
}

type fakeAlerter struct {
	calls int
}

func (f *fakeAlerter) Notify(_ context.Context, _ string, _ *keckv1alpha1.PowerBudget) error {
	f.calls++
	return nil
}

func TestPowerBudgetIdempotent(t *testing.T) {
	scheme := newScheme()
	budget := newPowerBudget("test-budget", "production", 500.0)

	client := fake.NewClientBuilder().
		WithScheme(scheme).
		WithObjects(budget).
		WithStatusSubresource(budget).
		Build()

	reconciler := &PowerBudgetReconciler{Client: client, Scheme: scheme}
	req := ctrl.Request{NamespacedName: types.NamespacedName{
		Name:      "test-budget",
		Namespace: "production",
	}}

	// Run twice
	_, err := reconciler.Reconcile(context.Background(), req)
	if err != nil {
		t.Fatalf("first reconcile failed: %v", err)
	}
	_, err = reconciler.Reconcile(context.Background(), req)
	if err != nil {
		t.Fatalf("second reconcile failed: %v", err)
	}
}
