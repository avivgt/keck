// SPDX-License-Identifier: Apache-2.0

//! Prometheus metrics exporter.
//!
//! Exposes node, pod, and namespace power as Prometheus text on /metrics.

use std::collections::BTreeMap;

/// Per-pod power used to populate pod and namespace gauges.
#[derive(Clone, Debug)]
pub struct PodMetric {
    pub namespace: String,
    pub name: String,
    pub cpu_uw: u64,
    pub memory_uw: u64,
    pub gpu_uw: u64,
}

/// One collection interval of agent-side power readings.
#[derive(Clone, Debug)]
pub struct AgentMetrics {
    pub cpu_uw: u64,
    pub memory_uw: u64,
    pub gpu_uw: u64,
    pub platform_uw: Option<u64>,
    pub idle_uw: u64,
    pub error_ratio: f64,
    pub attribution_method: String,
    pub pods: Vec<PodMetric>,
}

/// Prometheus metrics exporter.
pub struct PrometheusExporter {
    expose_process_metrics: bool,
    snapshot: Option<AgentMetrics>,
}

impl PrometheusExporter {
    pub fn new(expose_process_metrics: bool) -> Self {
        Self {
            expose_process_metrics,
            snapshot: None,
        }
    }

    /// Update metrics from a new collection interval.
    pub fn update(&mut self, snapshot: AgentMetrics) {
        self.snapshot = Some(snapshot);
    }

    /// Render metrics in Prometheus text format.
    pub fn render(&self) -> String {
        match &self.snapshot {
            Some(snapshot) => render_snapshot(snapshot, self.expose_process_metrics),
            None => String::from("# No metrics yet\n"),
        }
    }
}

/// Extract the request path from a raw HTTP request.
pub fn request_path(request: &str) -> &str {
    request
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
}

/// Build a minimal HTTP/1.1 response for the agent listener.
pub fn http_response(path: &str, healthy: bool, metrics_body: &str) -> (u16, &'static str, String) {
    match path.split('?').next().unwrap_or(path) {
        "/healthz" | "/healthz/" => {
            if healthy {
                (200, "text/plain", "ok".into())
            } else {
                (503, "text/plain", "not ready".into())
            }
        }
        "/metrics" | "/metrics/" => (
            200,
            "text/plain; version=0.0.4; charset=utf-8",
            metrics_body.to_string(),
        ),
        _ => (404, "text/plain", "not found".into()),
    }
}

fn uw_to_watts(uw: u64) -> f64 {
    uw as f64 / 1e6
}

fn escape_label(value: &str) -> String {
    value
        .replace('\\', r"\\")
        .replace('"', r#"\""#)
        .replace('\n', r"\n")
}

fn gauge_line(name: &str, labels: &[(&str, &str)], value: f64) -> String {
    if labels.is_empty() {
        return format!("{} {}\n", name, format_value(value));
    }
    let joined: Vec<String> = labels
        .iter()
        .map(|(k, v)| format!("{}=\"{}\"", k, escape_label(v)))
        .collect();
    format!("{}{{{}}} {}\n", name, joined.join(","), format_value(value))
}

fn format_value(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e15 {
        format!("{:.1}", value)
    } else {
        format!("{}", value)
    }
}

#[allow(dead_code)]
fn render_snapshot(snapshot: &AgentMetrics, expose_process_metrics: bool) -> String {
    let _ = expose_process_metrics;
    let mut out = String::new();

    out.push_str("# HELP keck_agent_node_power_watts Node-level power by component\n");
    out.push_str("# TYPE keck_agent_node_power_watts gauge\n");
    out.push_str(&gauge_line(
        "keck_agent_node_power_watts",
        &[("component", "cpu")],
        uw_to_watts(snapshot.cpu_uw),
    ));
    out.push_str(&gauge_line(
        "keck_agent_node_power_watts",
        &[("component", "memory")],
        uw_to_watts(snapshot.memory_uw),
    ));
    out.push_str(&gauge_line(
        "keck_agent_node_power_watts",
        &[("component", "gpu")],
        uw_to_watts(snapshot.gpu_uw),
    ));
    if let Some(platform) = snapshot.platform_uw {
        out.push_str(&gauge_line(
            "keck_agent_node_power_watts",
            &[("component", "platform")],
            uw_to_watts(platform),
        ));
    }
    out.push_str(&gauge_line(
        "keck_agent_node_power_watts",
        &[("component", "idle")],
        uw_to_watts(snapshot.idle_uw),
    ));

    out.push_str("# HELP keck_agent_reconciliation_error_ratio PSU vs component error ratio\n");
    out.push_str("# TYPE keck_agent_reconciliation_error_ratio gauge\n");
    out.push_str(&gauge_line(
        "keck_agent_reconciliation_error_ratio",
        &[],
        snapshot.error_ratio,
    ));

    out.push_str("# HELP keck_agent_attribution_method Attribution model in use (1 = active)\n");
    out.push_str("# TYPE keck_agent_attribution_method gauge\n");
    out.push_str(&gauge_line(
        "keck_agent_attribution_method",
        &[("method", &snapshot.attribution_method)],
        1.0,
    ));

    out.push_str("# HELP keck_agent_pod_power_watts Pod-level power by component\n");
    out.push_str("# TYPE keck_agent_pod_power_watts gauge\n");
    for pod in &snapshot.pods {
        for (component, uw) in [
            ("cpu", pod.cpu_uw),
            ("memory", pod.memory_uw),
            ("gpu", pod.gpu_uw),
        ] {
            out.push_str(&gauge_line(
                "keck_agent_pod_power_watts",
                &[
                    ("namespace", &pod.namespace),
                    ("pod", &pod.name),
                    ("component", component),
                ],
                uw_to_watts(uw),
            ));
        }
    }

    let mut ns_totals: BTreeMap<String, (u64, u64, u64)> = BTreeMap::new();
    for pod in &snapshot.pods {
        let entry = ns_totals.entry(pod.namespace.clone()).or_default();
        entry.0 += pod.cpu_uw;
        entry.1 += pod.memory_uw;
        entry.2 += pod.gpu_uw;
    }

    out.push_str("# HELP keck_agent_namespace_power_watts Namespace-level power by component\n");
    out.push_str("# TYPE keck_agent_namespace_power_watts gauge\n");
    for (namespace, (cpu, mem, gpu)) in ns_totals {
        for (component, uw) in [("cpu", cpu), ("memory", mem), ("gpu", gpu)] {
            out.push_str(&gauge_line(
                "keck_agent_namespace_power_watts",
                &[("namespace", &namespace), ("component", component)],
                uw_to_watts(uw),
            ));
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_metrics() -> AgentMetrics {
        AgentMetrics {
            cpu_uw: 12_500_000,
            memory_uw: 4_000_000,
            gpu_uw: 50_000_000,
            platform_uw: Some(80_000_000),
            idle_uw: 13_500_000,
            error_ratio: 0.12,
            attribution_method: "FrequencyWeighted".into(),
            pods: vec![
                PodMetric {
                    namespace: "prod".into(),
                    name: "api-0".into(),
                    cpu_uw: 8_000_000,
                    memory_uw: 2_500_000,
                    gpu_uw: 0,
                },
                PodMetric {
                    namespace: "prod".into(),
                    name: "gpu-job".into(),
                    cpu_uw: 4_500_000,
                    memory_uw: 1_500_000,
                    gpu_uw: 50_000_000,
                },
            ],
        }
    }

    #[test]
    fn render_includes_node_component_gauges() {
        let mut exporter = PrometheusExporter::new(false);
        exporter.update(sample_metrics());
        let body = exporter.render();

        assert!(
            body.contains(r#"keck_agent_node_power_watts{component="cpu"} 12.5"#),
            "missing cpu gauge: {body}"
        );
        assert!(body.contains(r#"keck_agent_node_power_watts{component="memory"} 4.0"#));
        assert!(body.contains(r#"keck_agent_node_power_watts{component="gpu"} 50.0"#));
        assert!(body.contains(r#"keck_agent_node_power_watts{component="platform"} 80.0"#));
        assert!(body.contains(r#"keck_agent_node_power_watts{component="idle"} 13.5"#));
    }

    #[test]
    fn render_includes_error_ratio_and_method() {
        let mut exporter = PrometheusExporter::new(false);
        exporter.update(sample_metrics());
        let body = exporter.render();

        assert!(body.contains("keck_agent_reconciliation_error_ratio 0.12"));
        assert!(body.contains(
            r#"keck_agent_attribution_method{method="FrequencyWeighted"} 1.0"#
        ));
    }

    #[test]
    fn render_aggregates_namespace_from_pods() {
        let mut exporter = PrometheusExporter::new(false);
        exporter.update(sample_metrics());
        let body = exporter.render();

        assert!(body.contains(
            r#"keck_agent_pod_power_watts{namespace="prod",pod="api-0",component="cpu"} 8.0"#
        ));
        assert!(body.contains(
            r#"keck_agent_namespace_power_watts{namespace="prod",component="cpu"} 12.5"#
        ));
        assert!(body.contains(
            r#"keck_agent_namespace_power_watts{namespace="prod",component="gpu"} 50.0"#
        ));
    }

    #[test]
    fn render_without_update_is_empty_comment() {
        let exporter = PrometheusExporter::new(false);
        assert_eq!(exporter.render(), "# No metrics yet\n");
    }

    #[test]
    fn request_path_parses_get_line() {
        assert_eq!(
            request_path("GET /metrics HTTP/1.1\r\nHost: x\r\n\r\n"),
            "/metrics"
        );
        assert_eq!(request_path("GET /healthz HTTP/1.1\r\n\r\n"), "/healthz");
    }

    #[test]
    fn http_healthz_reflects_ready_flag() {
        let (code, _, body) = http_response("/healthz", true, "");
        assert_eq!(code, 200);
        assert_eq!(body, "ok");

        let (code, _, body) = http_response("/healthz", false, "");
        assert_eq!(code, 503);
        assert_eq!(body, "not ready");
    }

    #[test]
    fn http_metrics_returns_body() {
        let (code, ctype, body) = http_response("/metrics", true, "keck_agent_node_power_watts 1\n");
        assert_eq!(code, 200);
        assert!(ctype.contains("text/plain"));
        assert!(body.contains("keck_agent_node_power_watts"));
    }
}
