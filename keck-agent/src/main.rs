// SPDX-License-Identifier: Apache-2.0

//! Keck node agent — reads real hardware power data and reports to the controller.
//!
//! Pipeline:
//! 1. Discover hardware sources (RAPL, hwmon)
//! 2. Query K8s API for pods on this node (name, namespace, UID)
//! 3. Read energy counters every interval
//! 4. Compute deltas (energy consumed since last read)
//! 5. Map processes to pods via /proc cgroup → pod UID → K8s metadata
//! 6. POST report to keck-controller

mod attribution;
mod ebpf;
mod hardware;
mod k8s;
mod output;
mod perf_counters;

use std::collections::HashMap;
use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use log::{info, warn};
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use output::{AgentMetrics, PodMetric, PrometheusExporter, http_response, request_path};

use ebpf::EbpfObserver;
use hardware::{Component, PowerSource, discover_sources, procfs_root};
use k8s::workload::{PodIdentity, classify_category, capture_labels, parse_label_config, select_controller_owner, OwnerMapping, discover_operator_namespaces};
use kube::{Api, Client, api::ListParams};
use k8s_openapi::api::apps::v1::ReplicaSet;
use k8s_openapi::api::batch::v1::Job;
use k8s_openapi::api::core::v1::Pod as K8sPod;

// ─── Wire types ──────────────────────────────────────────────────

#[derive(Serialize)]
struct AgentReport {
    node: NodePowerReport,
    pods: Vec<PodPowerReport>,
}

#[derive(Serialize)]
struct NodePowerReport {
    node_name: String,
    cpu_uw: u64,
    memory_uw: u64,
    gpu_uw: u64,
    platform_uw: Option<u64>,
    #[serde(default)]
    psu_output_uw: Option<u64>,
    idle_uw: u64,
    error_ratio: f64,
    pod_count: u32,
    process_count: u32,
    timestamp: SystemTime,
    /// Source used for CPU power
    cpu_source: String,
    /// Source used for memory power
    memory_source: String,
    /// Reading type for CPU: "measured", "estimated", or "none"
    cpu_reading_type: String,
    /// All discovered sources with their status
    sources: Vec<SourceStatus>,
}

#[derive(Serialize)]
struct SourceStatus {
    name: String,
    node_name: String,
    component: String,
    reading_type: String,
    available: bool,
    selected: bool,
    power_uw: u64,
}

#[derive(Serialize)]
struct PodPowerReport {
    node_name: String,
    pod_uid: String,
    pod_name: String,
    namespace: String,
    cpu_uw: u64,
    memory_uw: u64,
    gpu_uw: u64,
    #[serde(default)]
    storage_uw: u64,
    #[serde(default)]
    io_uw: u64,
    total_uw: u64,
    timestamp: SystemTime,
    #[serde(default)]
    workload_uid: String,
    #[serde(default)]
    workload_name: String,
    #[serde(default)]
    workload_kind: String,
    #[serde(default)]
    workload_category: String,
    #[serde(default)]
    labels: HashMap<String, String>,
}

type OwnerCache = HashMap<String, OwnerMapping>;

impl PodPowerReport {
    fn recalculate_total(&mut self) {
        self.total_uw = self.cpu_uw + self.memory_uw + self.gpu_uw + self.storage_uw + self.io_uw;
    }
}

fn report_pods_to_metrics(pods: &[PodPowerReport]) -> Vec<PodMetric> {
    pods.iter()
        .map(|p| PodMetric {
            namespace: p.namespace.clone(),
            name: p.pod_name.clone(),
            cpu_uw: p.cpu_uw,
            memory_uw: p.memory_uw,
            gpu_uw: p.gpu_uw,
        })
        .collect()
}

// ─── Main ────────────────────────────────────────────────────────

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("info"),
    )
    .init();

    let node_name = get_node_name();
    let controller_url = std::env::var("KECK_CONTROLLER_URL")
        .unwrap_or_else(|_| "http://keck-controller.keck-system.svc:8080".into());
    let interval = Duration::from_secs(
        std::env::var("KECK_INTERVAL_SECS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(10),
    );

    let healthy = Arc::new(AtomicBool::new(false));
    let expose_process_metrics = std::env::var("KECK_PROFILE").ok().as_deref() == Some("full");
    let exporter = Arc::new(Mutex::new(PrometheusExporter::new(expose_process_metrics)));

    // Spawn /healthz and /metrics on port 9100
    {
        let healthy = healthy.clone();
        let exporter = exporter.clone();
        tokio::spawn(async move {
            let listener = match tokio::net::TcpListener::bind("0.0.0.0:9100").await {
                Ok(l) => l,
                Err(e) => {
                    log::warn!("Failed to bind metrics listener on :9100: {}", e);
                    return;
                }
            };
            log::info!("Agent HTTP listening on :9100 (/healthz, /metrics)");
            loop {
                if let Ok((mut stream, _)) = listener.accept().await {
                    let mut buf = [0u8; 1024];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = request_path(&req);
                    let is_healthy = healthy.load(Ordering::Relaxed);
                    let metrics_body = exporter
                        .lock()
                        .map(|e| e.render())
                        .unwrap_or_else(|_| "# lock poisoned\n".into());
                    let (code, content_type, body) = http_response(path, is_healthy, &metrics_body);
                    let reason = if code == 200 {
                        "OK"
                    } else if code == 503 {
                        "Service Unavailable"
                    } else {
                        "Not Found"
                    };
                    let resp = format!(
                        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        code, reason, content_type, body.len(), body
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                }
            }
        });
    }

    info!("Keck agent starting");
    info!("  Node: {}", node_name);
    info!("  Controller: {}", controller_url);
    info!("  Interval: {:?}", interval);

    // Discover hardware power sources
    let sources = discover_sources();
    info!("Discovered {} power source(s)", sources.len());

    if sources.is_empty() {
        warn!("No power sources found — agent will report zero power");
    }

    // Load eBPF programs for per-core scheduling data
    let mut ebpf_observer = match EbpfObserver::load() {
        Ok(obs) => {
            info!("eBPF loaded — using per-core CPU time attribution");
            Some(obs)
        }
        Err(e) => {
            warn!("eBPF not available ({}), falling back to /proc-based attribution", e);
            None
        }
    };

    // Open per-core hardware counters (instructions, cycles, LLC misses).
    // Skip if eBPF per-PID PMC is active (avoids double perf FDs).
    let has_pid_pmc = ebpf_observer.as_ref().map(|o| o.has_pid_counters()).unwrap_or(false);
    let mut hw_counter_reader = if has_pid_pmc {
        info!("Per-PID PMC active via eBPF — skipping standalone per-core hardware counters");
        None
    } else {
        match perf_counters::HwCounterReader::new() {
            Ok(reader) => {
                info!("Hardware counters enabled (instructions, cycles, LLC misses) — per-core power model active");
                Some(reader)
            }
            Err(e) => {
                info!("Hardware counters unavailable ({}), using CPU time ratio fallback", e);
                None
            }
        }
    };

    // Initialize online auto-tuner for α/β coefficients (opt-in)
    let mut coefficient_tuner = if std::env::var("KECK_AUTO_TUNE").ok().as_deref() == Some("true") {
        let init_alpha = std::env::var("KECK_ALPHA")
            .ok().and_then(|s| s.parse().ok()).unwrap_or(0.3);
        let init_beta = std::env::var("KECK_BETA")
            .ok().and_then(|s| s.parse().ok()).unwrap_or(1.5);
        info!("Online auto-tuning enabled (initial alpha={}, beta={})", init_alpha, init_beta);
        Some(attribution::tuner::CoefficientTuner::new(init_alpha, init_beta))
    } else {
        None
    };

    // Build K8s API client using in-cluster service account (retry with backoff)
    let k8s_client = {
        let mut attempts = 0u32;
        loop {
            match Client::try_default().await {
                Ok(c) => break c,
                Err(e) => {
                    attempts += 1;
                    if attempts >= 10 {
                        return Err(format!("Failed to create K8s client after {} attempts: {}", attempts, e).into());
                    }
                    let delay = Duration::from_secs(2u64.pow(attempts.min(5)));
                    warn!("K8s client not ready (attempt {}/10): {}, retrying in {:?}", attempts, e, delay);
                    tokio::time::sleep(delay).await;
                }
            }
        }
    };

    let (exact_labels, prefix_labels) = {
        let raw = std::env::var("KECK_CAPTURED_LABELS").unwrap_or_default();
        if raw.is_empty() {
            let exact: Vec<String> = k8s::workload::DEFAULT_CAPTURED_LABELS.iter().map(|s| s.to_string()).collect();
            let prefixes: Vec<String> = k8s::workload::DEFAULT_CAPTURED_PREFIXES.iter().map(|s| s.to_string()).collect();
            (exact, prefixes)
        } else {
            parse_label_config(&raw)
        }
    };
    let operator_namespaces = discover_operator_namespaces(&k8s_client).await;
    let mut owner_cache: OwnerCache = HashMap::new();

    // HTTP client for reporting to controller
    let http_client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()?;

    let report_url = format!("{}/api/v1/report", controller_url);
    let api_key = std::env::var("KECK_API_KEY").ok();
    if api_key.is_some() {
        info!("API key configured for controller authentication");
    }

    // Previous readings for delta computation
    let mut prev_readings: HashMap<String, u64> = HashMap::new();

    // Per-process caches for computing deltas
    let mut prev_cpu_ticks: HashMap<u32, u64> = HashMap::new();
    let mut prev_page_faults: HashMap<u32, (u64, u64)> = HashMap::new(); // (minflt, majflt)
    let mut pss_cache: HashMap<u32, u64> = HashMap::new(); // pid → PSS in KB (refreshed every 5 cycles)
    let mut prev_io_bytes: HashMap<u32, u64> = HashMap::new(); // pid → cumulative I/O bytes
    let mut tick_count: u64 = 0;

    // Pod metadata cache: uid → PodIdentity
    let mut pod_cache: HashMap<String, PodIdentity> = HashMap::new();
    let mut last_pod_refresh = std::time::Instant::now();
    let pod_refresh_interval = Duration::from_secs(30);

    // Initial read to populate prev_readings
    for source in &sources {
        if let Ok(reading) = source.read() {
            if let Some(energy) = reading.energy_uj {
                prev_readings.insert(source.id().0.clone(), energy);
            }
        }
    }

    // Initial pod cache
    refresh_pod_cache(&k8s_client, &node_name, &mut pod_cache, &mut owner_cache, &exact_labels, &prefix_labels, &operator_namespaces).await;
    info!("Cached {} pods from K8s API", pod_cache.len());

    info!("Initial hardware read complete, entering collection loop");

    loop {
        tokio::time::sleep(interval).await;

        // Refresh pod cache periodically
        if last_pod_refresh.elapsed() >= pod_refresh_interval {
            refresh_pod_cache(&k8s_client, &node_name, &mut pod_cache, &mut owner_cache, &exact_labels, &prefix_labels, &operator_namespaces).await;
            last_pod_refresh = std::time::Instant::now();
        }

        // Read all sources and select the best per component.
        // Priority: Measured (Redfish) > Estimated (RAPL) > Unavailable
        struct ComponentReading {
            power_uw: u64,
            source: String,
            reading_type: hardware::ReadingType,
        }

        // Track ALL source readings for the sources list
        let mut all_source_readings: Vec<(String, String, String, bool, u64)> = Vec::new(); // (name, component, type, available, power)

        let mut cpu_best: Option<ComponentReading> = None;
        let mut mem_best: Option<ComponentReading> = None;
        let mut gpu_best: Option<ComponentReading> = None;
        let mut platform_reading: Option<ComponentReading> = None;
        let mut io_best: Option<ComponentReading> = None;
        let mut storage_best: Option<ComponentReading> = None;
        let mut fan_best: Option<ComponentReading> = None;

        for source in &sources {
            let reading = match source.read() {
                Ok(r) => r,
                Err(e) => {
                    log::debug!("Failed to read {}: {}", source.name(), e);
                    let type_str = match source.reading_type() {
                        hardware::ReadingType::Measured => "measured",
                        hardware::ReadingType::Estimated => "estimated",
                        hardware::ReadingType::Derived => "derived",
                    };
                    all_source_readings.push((
                        source.name().to_string(),
                        format!("{}", source.component()),
                        type_str.to_string(),
                        false,
                        0,
                    ));
                    continue;
                }
            };

            // Convert to power (microwatts)
            let power_uw = if let Some(current_energy) = reading.energy_uj {
                let prev = prev_readings
                    .get(&source.id().0)
                    .copied()
                    .unwrap_or(current_energy);

                let delta = if current_energy >= prev {
                    current_energy - prev
                } else if reading.max_energy_uj > 0 {
                    (reading.max_energy_uj - prev) + current_energy
                } else {
                    current_energy
                };

                prev_readings.insert(source.id().0.clone(), current_energy);
                energy_to_power(delta, interval.as_nanos() as u64)
            } else if let Some(pw) = reading.power_uw {
                pw
            } else {
                0
            };

            let type_str = match reading.reading_type {
                hardware::ReadingType::Measured => "measured",
                hardware::ReadingType::Estimated => "estimated",
                hardware::ReadingType::Derived => "derived",
            };
            let comp_str = format!("{}", source.component());
            all_source_readings.push((
                source.name().to_string(),
                comp_str,
                type_str.to_string(),
                power_uw > 0,
                power_uw,
            ));

            if power_uw == 0 {
                continue;
            }

            let cr = ComponentReading {
                power_uw,
                source: source.name().to_string(),
                reading_type: reading.reading_type,
            };

            // Select best source per component: Measured beats Estimated
            let is_better = |existing: &Option<ComponentReading>, new: &ComponentReading| -> bool {
                match existing {
                    None => true,
                    Some(old) => {
                        // Measured > Estimated > Derived
                        let old_rank = match old.reading_type {
                            hardware::ReadingType::Measured => 3,
                            hardware::ReadingType::Estimated => 2,
                            hardware::ReadingType::Derived => 1,
                        };
                        let new_rank = match new.reading_type {
                            hardware::ReadingType::Measured => 3,
                            hardware::ReadingType::Estimated => 2,
                            hardware::ReadingType::Derived => 1,
                        };
                        new_rank > old_rank
                    }
                }
            };

            match source.component() {
                Component::Cpu => {
                    if is_better(&cpu_best, &cr) { cpu_best = Some(cr); }
                }
                Component::Memory => {
                    if is_better(&mem_best, &cr) { mem_best = Some(cr); }
                }
                Component::Gpu => {
                    if is_better(&gpu_best, &cr) { gpu_best = Some(cr); }
                }
                Component::Platform => {
                    // For Platform, prefer PSU Total (highest value = full server power)
                    // over subsystem readings (Platform Subsystem = chipset only)
                    match &platform_reading {
                        None => platform_reading = Some(cr),
                        Some(existing) => {
                            if cr.power_uw > existing.power_uw {
                                platform_reading = Some(cr);
                            }
                        }
                    }
                }
                Component::Nic => {
                    if is_better(&io_best, &cr) { io_best = Some(cr); }
                }
                Component::Storage => {
                    if is_better(&storage_best, &cr) { storage_best = Some(cr); }
                }
                Component::Fan => {
                    if is_better(&fan_best, &cr) { fan_best = Some(cr); }
                }
            }
        }

        // Extract selected values
        let cpu_uw = cpu_best.as_ref().map(|r| r.power_uw).unwrap_or(0);
        let mem_uw = mem_best.as_ref().map(|r| r.power_uw).unwrap_or(0);
        let gpu_uw = gpu_best.as_ref().map(|r| r.power_uw).unwrap_or(0);
        let platform_uw = platform_reading.as_ref().map(|r| r.power_uw);

        // Log which source was selected per component
        let cpu_source = cpu_best.as_ref().map(|r| r.source.as_str()).unwrap_or("none");
        let mem_source = mem_best.as_ref().map(|r| r.source.as_str()).unwrap_or("none");
        let cpu_type = cpu_best.as_ref().map(|r| match r.reading_type {
            hardware::ReadingType::Measured => "measured",
            hardware::ReadingType::Estimated => "estimated",
            hardware::ReadingType::Derived => "derived",
        }).unwrap_or("none");

        let io_uw = io_best.as_ref().map(|r| r.power_uw).unwrap_or(0);
        let storage_uw = storage_best.as_ref().map(|r| r.power_uw).unwrap_or(0);
        let fan_uw = fan_best.as_ref().map(|r| r.power_uw).unwrap_or(0);

        // PSU output = sum of all PSU output source readings (DC side)
        let psu_output_uw: Option<u64> = {
            let total: u64 = all_source_readings.iter()
                .filter(|(name, _, _, available, _)| *available && name.contains("Output"))
                .map(|(_, _, _, _, power)| *power)
                .sum();
            if total > 0 { Some(total) } else { None }
        };

        let total_attributed = cpu_uw + mem_uw + gpu_uw + io_uw + storage_uw + fan_uw;
        // Use PSU output (DC) for idle calculation when available, otherwise PSU input (AC)
        let reference_power = psu_output_uw.or(platform_uw);
        let idle_uw = reference_power.map(|p| p.saturating_sub(total_attributed)).unwrap_or(0);

        let error_ratio = if let Some(p) = reference_power {
            if p > 0 {
                (p as i64 - total_attributed as i64).unsigned_abs() as f64 / p as f64
            } else {
                0.0
            }
        } else {
            0.0
        };

        // Read per-core hardware counter deltas (instructions, cycles, LLC misses)
        let core_counters = hw_counter_reader.as_mut()
            .map(|r| r.read_deltas())
            .unwrap_or_default();
        let total_llc_misses: u64 = core_counters.iter().map(|c| c.cache_misses).sum();

        // Drain eBPF maps
        let ebpf_snapshot = ebpf_observer.as_mut().and_then(|obs| obs.drain().ok());

        // Feed data to online auto-tuner (if enabled)
        if let Some(ref mut tuner) = coefficient_tuner {
            if let Some(ref snapshot) = ebpf_snapshot {
                tuner.update(&snapshot.pid_hw_counters, &snapshot.pid_cpu_times);
            }
        }

        let ebpf_net_bytes = ebpf_snapshot.as_ref()
            .map(|s| &s.pid_net_bytes)
            .cloned()
            .unwrap_or_default();

        let mut pods = enumerate_pods(&node_name, cpu_uw, mem_uw, storage_uw, io_uw,
            total_llc_misses, &core_counters, &pod_cache, &mut prev_cpu_ticks,
            &mut prev_page_faults, &mut prev_io_bytes, &mut pss_cache,
            &ebpf_net_bytes, tick_count);

        if cpu_type == "estimated" {
            if let Some(ref snapshot) = ebpf_snapshot {
                if !snapshot.pid_cpu_times.is_empty() {
                    let (ab_alpha, ab_beta) = coefficient_tuner.as_ref()
                        .map(|t| t.current())
                        .unwrap_or_else(|| {
                            let a = std::env::var("KECK_ALPHA").ok().and_then(|s| s.parse().ok()).unwrap_or(0.3);
                            let b = std::env::var("KECK_BETA").ok().and_then(|s| s.parse().ok()).unwrap_or(1.5);
                            (a, b)
                        });

                    let ebpf_pods = enumerate_pods_ebpf_weighted(
                        &node_name, cpu_uw, mem_uw, total_llc_misses,
                        &core_counters, &pod_cache, snapshot,
                        ab_alpha, ab_beta,
                    );

                    if !ebpf_pods.is_empty() {
                        let ebpf_map: HashMap<String, (u64, u64)> = ebpf_pods.iter()
                            .map(|p| (p.pod_uid.clone(), (p.cpu_uw, p.memory_uw)))
                            .collect();

                        for pod in &mut pods {
                            if let Some(&(ebpf_cpu, ebpf_mem)) = ebpf_map.get(&pod.pod_uid) {
                                pod.cpu_uw = ebpf_cpu;
                                pod.memory_uw = ebpf_mem;
                                pod.recalculate_total();
                            }
                        }
                    }
                }
            }
        }

        // Add per-pod GPU power from DCGM exporter metrics
        if gpu_uw > 0 {
            add_gpu_power_to_pods(&node_name, &mut pods, &http_client, &pod_cache).await;
        }

        // Periodically clean up stale PIDs from caches and BPF maps
        tick_count += 1;
        if tick_count % 30 == 0 {
            cleanup_stale_pids(&mut prev_cpu_ticks, &mut prev_page_faults, &mut pss_cache, &mut prev_io_bytes);
            if let Some(ref mut observer) = ebpf_observer {
                match observer.cleanup_dead_pids() {
                    Ok(n) if n > 0 => info!("Cleaned {} dead PIDs from BPF PID_CGROUP map", n),
                    Err(e) => warn!("BPF PID_CGROUP cleanup failed: {}", e),
                    _ => {}
                }
            }
        }
        let pod_count = pods.len() as u32;

        // Build source status list with selection markers
        let sources_status: Vec<SourceStatus> = all_source_readings.iter().map(|(name, comp, rtype, available, power)| {
            let selected = match comp.as_str() {
                "cpu" => cpu_source == name,
                "memory" => mem_source == name,
                "gpu" => gpu_uw > 0 && *available,
                "platform" => platform_uw.is_some() && *available,
                _ => false,
            };
            SourceStatus {
                name: name.clone(),
                node_name: node_name.clone(),
                component: comp.clone(),
                reading_type: rtype.clone(),
                available: *available,
                selected,
                power_uw: *power,
            }
        }).collect();

        let attribution_method = if cpu_type == "estimated" {
            "FrequencyWeighted"
        } else {
            "CpuTimeRatio"
        };
        if let Ok(mut exp) = exporter.lock() {
            exp.update(AgentMetrics {
                cpu_uw,
                memory_uw: mem_uw,
                gpu_uw,
                platform_uw,
                idle_uw,
                error_ratio,
                attribution_method: attribution_method.to_string(),
                pods: report_pods_to_metrics(&pods),
            });
        }

        let report = AgentReport {
            node: NodePowerReport {
                node_name: node_name.clone(),
                cpu_uw,
                memory_uw: mem_uw,
                gpu_uw,
                platform_uw,
                psu_output_uw,
                idle_uw,
                error_ratio,
                pod_count,
                process_count: count_processes(),
                timestamp: SystemTime::now(),
                cpu_source: cpu_source.to_string(),
                memory_source: mem_source.to_string(),
                cpu_reading_type: cpu_type.to_string(),
                sources: sources_status,
            },
            pods,
        };

        let mut req = http_client.post(&report_url).json(&report);
        if let Some(ref key) = api_key {
            req = req.bearer_auth(key);
        }
        match req.send().await {
            Ok(resp) if resp.status().is_success() => {
                healthy.store(true, Ordering::Relaxed);
                info!(
                    "Reported: cpu={:.1}W({}) mem={:.1}W platform={} pods={}",
                    cpu_uw as f64 / 1e6,
                    cpu_type,
                    mem_uw as f64 / 1e6,
                    platform_uw
                        .map(|p| format!("{:.1}W", p as f64 / 1e6))
                        .unwrap_or("N/A".into()),
                    pod_count,
                );
            }
            Ok(resp) => warn!("Controller returned {}", resp.status()),
            Err(e) => warn!("Failed to report to controller: {}", e),
        }
    }
}

// ─── K8s API ─────────────────────────────────────────────────────

async fn refresh_pod_cache(
    client: &Client,
    node_name: &str,
    cache: &mut HashMap<String, PodIdentity>,
    owner_cache: &mut OwnerCache,
    exact_labels: &[String],
    prefix_labels: &[String],
    operator_namespaces: &std::collections::HashSet<String>,
) {
    let pods: Api<K8sPod> = Api::all(client.clone());
    let lp = ListParams::default()
        .fields(&format!("spec.nodeName={}", node_name));

    let pod_list = match pods.list(&lp).await {
        Ok(pl) => pl,
        Err(e) => {
            warn!("Failed to list pods: {}", e);
            return;
        }
    };

    cache.clear();
    for pod in pod_list {
        let meta = &pod.metadata;
        let uid = match &meta.uid {
            Some(u) => u.clone(),
            None => continue,
        };
        let name = meta.name.clone().unwrap_or_default();
        let namespace = meta.namespace.clone().unwrap_or_default();
        let pod_labels = meta.labels.clone().unwrap_or_default();
        let owner_refs = meta.owner_references.clone().unwrap_or_default();

        let captured = capture_labels(&pod_labels, exact_labels, prefix_labels);
        let category = classify_category(&namespace, &pod_labels, operator_namespaces);

        let (wl_uid, wl_name, wl_kind) = resolve_owner(
            client, &uid, &name, &namespace, &owner_refs, owner_cache
        ).await;

        cache.insert(uid, PodIdentity {
            name,
            namespace,
            workload_uid: wl_uid,
            workload_name: wl_name,
            workload_kind: wl_kind,
            workload_category: category,
            labels: captured,
        });
    }

    log::debug!("Refreshed pod cache: {} pods on node {}", cache.len(), node_name);
}

async fn resolve_owner(
    client: &Client,
    pod_uid: &str,
    pod_name: &str,
    namespace: &str,
    owner_refs: &[k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference],
    owner_cache: &mut OwnerCache,
) -> (String, String, String) {
    let owner = match select_controller_owner(owner_refs) {
        Some(o) => o,
        None => return (pod_uid.to_string(), pod_name.to_string(), "Pod".to_string()),
    };

    let owner_uid = &owner.uid;
    let owner_kind = &owner.kind;
    let owner_name = &owner.name;

    match owner_kind.as_str() {
        "ReplicaSet" | "Job" => {
            if let Some(cached) = owner_cache.get(owner_uid) {
                return (cached.uid.clone(), cached.name.clone(), cached.kind.clone());
            }

            let resolved = resolve_intermediate_owner(client, namespace, owner_name, owner_kind).await;
            let mapping = resolved.unwrap_or(OwnerMapping {
                uid: owner_uid.clone(),
                name: owner_name.clone(),
                kind: owner_kind.clone(),
            });
            let result = (mapping.uid.clone(), mapping.name.clone(), mapping.kind.clone());
            owner_cache.insert(owner_uid.clone(), mapping);
            result
        }
        "StatefulSet" | "DaemonSet" | "CronJob" => {
            (owner_uid.clone(), owner_name.clone(), owner_kind.clone())
        }
        _ => {
            (owner_uid.clone(), owner_name.clone(), owner_kind.clone())
        }
    }
}

async fn resolve_intermediate_owner(
    client: &Client,
    namespace: &str,
    owner_name: &str,
    owner_kind: &str,
) -> Option<OwnerMapping> {
    match owner_kind {
        "ReplicaSet" => {
            let rs_api: Api<ReplicaSet> = Api::namespaced(client.clone(), namespace);
            let rs = rs_api.get(owner_name).await.ok()?;
            let rs_owners = rs.metadata.owner_references.unwrap_or_default();
            let deployment = select_controller_owner(&rs_owners)?;
            Some(OwnerMapping {
                uid: deployment.uid.clone(),
                name: deployment.name.clone(),
                kind: deployment.kind.clone(),
            })
        }
        "Job" => {
            let job_api: Api<Job> = Api::namespaced(client.clone(), namespace);
            let job = job_api.get(owner_name).await.ok()?;
            let job_owners = job.metadata.owner_references.unwrap_or_default();
            let cronjob = select_controller_owner(&job_owners)?;
            Some(OwnerMapping {
                uid: cronjob.uid.clone(),
                name: cronjob.name.clone(),
                kind: cronjob.kind.clone(),
            })
        }
        _ => None,
    }
}

// ─── Pod enumeration via eBPF (most accurate) ───────────────────

/// Enumerate pods using eBPF per-PID per-core time data.
///
/// This is the most accurate attribution method:
/// - Per-core CPU time from sched_switch tracepoint (nanosecond precision)
/// - Per-core frequency data for weighting
/// - Pod mapping via cgroup IDs from eBPF (no /proc reads needed)
/// - RSS from /proc for memory attribution
fn enumerate_pods_ebpf(
    node_name: &str,
    total_cpu_uw: u64,
    total_mem_uw: u64,
    pod_cache: &HashMap<String, PodIdentity>,
    snapshot: &ebpf::EbpfSnapshot,
) -> Vec<PodPowerReport> {
    // Build pid → pod_uid mapping from cgroup data
    // eBPF gives us pid → cgroup_id, but we need pod_uid.
    // For now, fall back to /proc cgroup parsing for the pod_uid mapping
    // and use eBPF for the CPU time data.

    let mut pid_pod_uid: HashMap<u32, String> = HashMap::new();
    for &(_, pid, _) in &snapshot.pid_cpu_times {
        if pid_pod_uid.contains_key(&pid) {
            continue;
        }
        let cgroup_path = format!("{}/{}/cgroup", procfs_root(), pid);
        if let Ok(content) = fs::read_to_string(&cgroup_path) {
            if let Some(uid) = extract_pod_uid(&content) {
                pid_pod_uid.insert(pid, uid);
            }
        }
    }

    // Aggregate per-PID per-core CPU time to per-pod
    // Key: pod_uid → total CPU nanoseconds across all cores
    let mut pod_cpu_ns: HashMap<String, u64> = HashMap::new();

    for &(cpu, pid, time_ns) in &snapshot.pid_cpu_times {
        if let Some(pod_uid) = pid_pod_uid.get(&pid) {
            *pod_cpu_ns.entry(pod_uid.clone()).or_default() += time_ns;
        }
    }

    if pod_cpu_ns.is_empty() {
        return Vec::new();
    }

    // Total CPU nanoseconds across all pods (for normalization)
    let total_cpu_ns: u64 = pod_cpu_ns.values().sum();

    // Collect RSS per pod for memory attribution
    let mut pod_rss: HashMap<String, u64> = HashMap::new();
    for (&pid, pod_uid) in &pid_pod_uid {
        let rss = read_rss_pages(&pid.to_string()).unwrap_or(0);
        *pod_rss.entry(pod_uid.clone()).or_default() += rss;
    }
    let total_rss: u64 = pod_rss.values().sum();

    // Build reports
    pod_cpu_ns
        .iter()
        .map(|(pod_uid, &cpu_ns)| {
            let cpu_ratio = if total_cpu_ns > 0 {
                cpu_ns as f64 / total_cpu_ns as f64
            } else {
                0.0
            };
            let pod_cpu_uw = (total_cpu_uw as f64 * cpu_ratio) as u64;

            let rss = pod_rss.get(pod_uid).copied().unwrap_or(0);
            let mem_ratio = if total_rss > 0 {
                rss as f64 / total_rss as f64
            } else {
                0.0
            };
            let pod_mem_uw = (total_mem_uw as f64 * mem_ratio) as u64;

            let identity = pod_cache.get(pod_uid);
            let (pod_name, namespace) = match identity {
                Some(info) => (info.name.clone(), info.namespace.clone()),
                None => (pod_uid.clone(), "unknown".into()),
            };

            PodPowerReport {
                node_name: node_name.to_string(),
                pod_uid: pod_uid.clone(),
                pod_name,
                namespace,
                cpu_uw: pod_cpu_uw,
                memory_uw: pod_mem_uw,
                gpu_uw: 0,
                storage_uw: 0,
                io_uw: 0,
                total_uw: pod_cpu_uw + pod_mem_uw,
                timestamp: SystemTime::now(),
                workload_uid: identity.map(|i| i.workload_uid.clone()).unwrap_or_default(),
                workload_name: identity.map(|i| i.workload_name.clone()).unwrap_or_default(),
                workload_kind: identity.map(|i| i.workload_kind.clone()).unwrap_or_default(),
                workload_category: identity.map(|i| i.workload_category.as_str().to_string()).unwrap_or("application".into()),
                labels: identity.map(|i| i.labels.clone()).unwrap_or_default(),
            }
        })
        .collect()
}

// ─── Pod enumeration via eBPF with frequency weighting (RAPL path) ──

/// Frequency-weighted per-core attribution using eBPF data.
///
/// Only used when CPU source is RAPL (estimated). When Redfish is available,
/// this function is not called.
///
/// Algorithm:
/// 1. Compute per-core weighted busy time: freq² × time_at_freq
/// 2. Split RAPL socket energy to cores proportionally
/// 3. Attribute per-core energy to PIDs by their time on each core
/// 4. Sum across cores for per-PID total
///
/// This is more accurate than flat CPU time ratios because:
/// - A process on a core at 3.5GHz gets ~3× more power than one at 1.2GHz
/// - Cross-socket attribution is correct (socket 0 energy goes only to
///   processes that ran on socket 0 cores)
fn enumerate_pods_ebpf_weighted(
    node_name: &str,
    total_cpu_uw: u64,
    total_mem_uw: u64,
    total_llc_misses: u64,
    core_counters: &[perf_counters::CoreCounterDeltas],
    pod_cache: &HashMap<String, PodIdentity>,
    snapshot: &ebpf::EbpfSnapshot,
    alpha: f64,
    beta: f64,
) -> Vec<PodPowerReport> {
    // Step 1: Compute per-core power weight.
    // Priority: hardware cycles (best) > frequency² × time > equal time
    //
    // Cycles directly reflect power: P ∝ V²f, and cycles = f × time.
    // A core running at 3.5GHz for 1ms has 3.5M cycles = 3× more power
    // than a core at 1.2GHz for 1ms with 1.2M cycles.
    let mut core_weight: HashMap<u32, f64> = HashMap::new();

    // Best: use hardware cycle counters (directly measured)
    let has_cycle_counters = core_counters.iter().any(|c| c.cycles > 0);
    if has_cycle_counters {
        for c in core_counters {
            if c.cycles > 0 {
                core_weight.insert(c.core_id, c.cycles as f64);
            }
        }
    }

    // Fallback: use eBPF frequency² × time
    if core_weight.is_empty() {
        for &(cpu, freq_khz, time_ns) in &snapshot.cpu_freq_times {
            let freq_factor = (freq_khz as f64 / 1_000_000.0).powi(2);
            *core_weight.entry(cpu).or_default() += freq_factor * time_ns as f64;
        }
    }

    // Last resort: equal weighting by time
    if core_weight.is_empty() {
        for &(cpu, _, time_ns) in &snapshot.pid_cpu_times {
            *core_weight.entry(cpu).or_default() += time_ns as f64;
        }
    }

    let total_weight: f64 = core_weight.values().sum();
    if total_weight <= 0.0 {
        return Vec::new();
    }

    // Step 2: Compute per-core energy (split total proportionally)
    let mut core_energy: HashMap<u32, f64> = HashMap::new();
    for (&cpu, &weight) in &core_weight {
        let ratio = weight / total_weight;
        core_energy.insert(cpu, total_cpu_uw as f64 * ratio);
    }

    // Step 3: Build per-PID per-core time and map to pods
    let mut pid_pod: HashMap<u32, String> = HashMap::new();
    let mut core_pid_time: HashMap<u32, Vec<(u32, u64)>> = HashMap::new(); // core → [(pid, ns)]

    for &(cpu, pid, time_ns) in &snapshot.pid_cpu_times {
        // Resolve PID to pod UID
        if !pid_pod.contains_key(&pid) {
            let cgroup_path = format!("{}/{}/cgroup", procfs_root(), pid);
            if let Ok(content) = fs::read_to_string(&cgroup_path) {
                if let Some(uid) = extract_pod_uid(&content) {
                    pid_pod.insert(pid, uid);
                }
            }
        }

        core_pid_time.entry(cpu).or_default().push((pid, time_ns));
    }

    // Step 4: Attribute per-core energy to PIDs
    //
    // When per-PID hardware counters are available (from eBPF sched_switch
    // PMC reading), use the full model:
    //   weight = time × (1 + α·IPC + β·cache_miss_ratio)
    // This differentiates compute-heavy vs memory-heavy processes on the
    // same core. Without per-PID counters, falls back to time-only ratio.
    let has_pid_counters = !snapshot.pid_hw_counters.is_empty();

    let mut pod_cpu_uw: HashMap<String, f64> = HashMap::new();

    for (&cpu, pids) in &core_pid_time {
        let ce = core_energy.get(&cpu).copied().unwrap_or(0.0);
        if ce <= 0.0 { continue; }

        // Compute per-PID weights on this core
        let mut pid_weights: Vec<(u32, f64)> = Vec::with_capacity(pids.len());
        for &(pid, time_ns) in pids {
            let weight = if has_pid_counters {
                let (instr, cyc, misses) = snapshot.pid_hw_counters
                    .get(&(cpu, pid)).copied().unwrap_or((0, 0, 0));
                let ipc = if cyc > 0 { instr as f64 / cyc as f64 } else { 0.0 };
                // Use cache_misses / instructions as a dimensionless ratio
                // (avoids the scaling problem of misses-per-1000-instructions)
                let miss_ratio = if instr > 0 {
                    misses as f64 / instr as f64
                } else {
                    0.0
                };
                let workload_factor = 1.0 + alpha * ipc + beta * miss_ratio;
                time_ns as f64 * workload_factor
            } else {
                time_ns as f64
            };
            pid_weights.push((pid, weight));
        }

        let total_weight: f64 = pid_weights.iter().map(|&(_, w)| w).sum();
        if total_weight <= 0.0 { continue; }

        for (pid, weight) in pid_weights {
            if let Some(pod_uid) = pid_pod.get(&pid) {
                let ratio = weight / total_weight;
                *pod_cpu_uw.entry(pod_uid.clone()).or_default() += ce * ratio;
            }
        }
    }

    // Step 5: Get PSS for memory attribution
    // Read PSS for all pod processes
    let mut pod_pss: HashMap<String, u64> = HashMap::new();
    let mut total_pss: u64 = 0;
    for (&pid, pod_uid) in &pid_pod {
        let pss = read_pss_kb(&pid.to_string()).unwrap_or(0);
        *pod_pss.entry(pod_uid.clone()).or_default() += pss;
        total_pss += pss;
    }

    // Step 6: Build reports
    let total_pod_cpu: f64 = pod_cpu_uw.values().sum();

    // Collect all pod UIDs
    let all_uids: std::collections::HashSet<&String> = pod_cpu_uw.keys()
        .chain(pod_pss.keys())
        .collect();

    all_uids.iter().map(|pod_uid| {
        let cpu = pod_cpu_uw.get(*pod_uid).copied().unwrap_or(0.0) as u64;

        let pss = pod_pss.get(*pod_uid).copied().unwrap_or(0);
        let pss_ratio = if total_pss > 0 { pss as f64 / total_pss as f64 } else { 0.0 };
        let llc_ratio = if total_pod_cpu > 0.0 {
            pod_cpu_uw.get(*pod_uid).copied().unwrap_or(0.0) / total_pod_cpu
        } else { 0.0 };

        let has_llc = total_llc_misses > 0;
        let mem_ratio = if has_llc {
            0.6 * pss_ratio + 0.4 * llc_ratio
        } else {
            pss_ratio
        };
        let mem = (total_mem_uw as f64 * mem_ratio) as u64;

        let identity = pod_cache.get(*pod_uid);
        let (pod_name, namespace) = match identity {
            Some(info) => (info.name.clone(), info.namespace.clone()),
            None => ((*pod_uid).clone(), "unknown".into()),
        };

        PodPowerReport {
            node_name: node_name.to_string(),
            pod_uid: (*pod_uid).clone(),
            pod_name,
            namespace,
            cpu_uw: cpu,
            memory_uw: mem,
            gpu_uw: 0,
            storage_uw: 0,
            io_uw: 0,
            total_uw: cpu + mem,
            timestamp: SystemTime::now(),
            workload_uid: identity.map(|i| i.workload_uid.clone()).unwrap_or_default(),
            workload_name: identity.map(|i| i.workload_name.clone()).unwrap_or_default(),
            workload_kind: identity.map(|i| i.workload_kind.clone()).unwrap_or_default(),
            workload_category: identity.map(|i| i.workload_category.as_str().to_string()).unwrap_or("application".into()),
            labels: identity.map(|i| i.labels.clone()).unwrap_or_default(),
        }
    }).collect()
}

// ─── Pod enumeration via /proc (fallback) ────────────────────────

/// Per-process metrics read from /proc/[pid]/stat and /proc/[pid]/statm.
struct ProcessMetrics {
    pod_uid: String,
    /// CPU time in clock ticks (utime + stime)
    cpu_ticks: u64,
    /// Resident set size in pages
    rss_pages: u64,
    /// Minor page faults (memory accesses served from page cache)
    minflt_delta: u64,
    /// Major page faults (actual disk reads → memory)
    majflt_delta: u64,
    /// Disk I/O bytes (read_bytes + write_bytes from /proc/[pid]/io)
    io_bytes_delta: u64,
    /// Network I/O bytes (tx + rx from eBPF tcp kprobes)
    net_bytes: u64,
}

/// Fields parsed from /proc/[pid]/stat.
struct ProcStat {
    cpu_ticks: u64,
    minflt: u64,
    majflt: u64,
}

/// Read CPU time and page fault counters from /proc/[pid]/stat.
///
/// Fields in /proc/[pid]/stat (after the closing ')'):
///   index 7:  minflt  — minor page faults
///   index 9:  majflt  — major page faults
///   index 11: utime   — user mode CPU time in clock ticks
///   index 12: stime   — kernel mode CPU time in clock ticks
fn read_proc_stat(pid_str: &str) -> Option<ProcStat> {
    let stat_path = format!("{}/{}/stat", procfs_root(), pid_str);
    let content = fs::read_to_string(&stat_path).ok()?;

    let after_comm = content.rsplit_once(')')?.1;
    let fields: Vec<&str> = after_comm.split_whitespace().collect();

    if fields.len() < 13 {
        return None;
    }

    let minflt: u64 = fields[7].parse().ok()?;
    let majflt: u64 = fields[9].parse().ok()?;
    let utime: u64 = fields[11].parse().ok()?;
    let stime: u64 = fields[12].parse().ok()?;

    Some(ProcStat {
        cpu_ticks: utime + stime,
        minflt,
        majflt,
    })
}

/// Backward-compatible wrapper.
fn read_cpu_ticks(pid_str: &str) -> Option<u64> {
    read_proc_stat(pid_str).map(|s| s.cpu_ticks)
}

/// Read PSS (Proportional Set Size) from /proc/[pid]/smaps_rollup.
///
/// PSS splits shared pages proportionally among all processes using them,
/// avoiding the double-counting problem of RSS.
/// Returns PSS in KB.
fn read_pss_kb(pid_str: &str) -> Option<u64> {
    let path = format!("{}/{}/smaps_rollup", procfs_root(), pid_str);
    let content = fs::read_to_string(&path).ok()?;
    for line in content.lines() {
        if line.starts_with("Pss:") {
            let kb: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
            return Some(kb);
        }
    }
    None
}

/// Read RSS (resident set size) from /proc/[pid]/statm (fallback for PSS).
fn read_rss_pages(pid_str: &str) -> Option<u64> {
    let statm_path = format!("{}/{}/statm", procfs_root(), pid_str);
    let content = fs::read_to_string(&statm_path).ok()?;
    let fields: Vec<&str> = content.split_whitespace().collect();
    if fields.len() < 2 {
        return None;
    }
    fields[1].parse().ok()
}

/// Read disk I/O bytes from /proc/[pid]/io.
/// Returns read_bytes + write_bytes (actual disk I/O, not page cache).
fn read_io_bytes(pid_str: &str) -> Option<u64> {
    let path = format!("{}/{}/io", procfs_root(), pid_str);
    let content = fs::read_to_string(&path).ok()?;
    let mut total = 0u64;
    for line in content.lines() {
        if line.starts_with("read_bytes:") || line.starts_with("write_bytes:") {
            if let Some(val) = line.split_whitespace().nth(1).and_then(|v| v.parse::<u64>().ok()) {
                total += val;
            }
        }
    }
    Some(total)
}

/// Enumerate pods with accurate per-process attribution.
///
/// Power is distributed based on:
///   CPU power → proportional to each pod's CPU time delta (utime + stime)
///   Memory power → weighted combination of:
///     - PSS (Proportional Set Size) — static DRAM power (60% weight)
///       PSS splits shared pages proportionally, avoiding double-counting
///     - Page fault delta (minflt + majflt) — dynamic DRAM access power (40% weight)
///       Processes actively accessing memory cause more DRAM power
///
/// This is significantly more accurate than process-count-based attribution
/// because a pod running at 100% CPU gets proportionally more power than
/// an idle pod, and a pod with 4GB RSS gets more memory power than one
/// with 100MB.
fn enumerate_pods(
    node_name: &str,
    total_cpu_uw: u64,
    total_mem_uw: u64,
    total_storage_uw: u64,
    total_io_uw: u64,
    total_llc_misses: u64,
    core_counters: &[perf_counters::CoreCounterDeltas],
    pod_cache: &HashMap<String, PodIdentity>,
    prev_cpu_ticks: &mut HashMap<u32, u64>,
    prev_page_faults: &mut HashMap<u32, (u64, u64)>,
    prev_io_bytes: &mut HashMap<u32, u64>,
    pss_cache: &mut HashMap<u32, u64>,
    pid_net_bytes: &HashMap<u32, (u64, u64)>,
    tick_count: u64,
) -> Vec<PodPowerReport> {
    // Only refresh PSS every 5 cycles (~50s) — smaps_rollup is expensive
    let refresh_pss = tick_count % 5 == 0;
    // Phase 1: Scan ALL processes for CPU time, PSS, and disk I/O.
    // Normalize against ALL processes (not just pods) for proper attribution.
    let mut process_metrics: Vec<ProcessMetrics> = Vec::new();
    let mut total_all_cpu_ticks: u64 = 0;
    let mut total_all_pss: u64 = 0;
    let mut total_all_pgfaults: u64 = 0;
    let mut total_all_io_bytes: u64 = 0;

    let proc_entries = match fs::read_dir(procfs_root()) {
        Ok(entries) => entries,
        Err(_) => return Vec::new(),
    };

    for entry in proc_entries.filter_map(|e| e.ok()) {
        let pid_str = entry.file_name().to_string_lossy().to_string();
        if !pid_str.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }

        // Skip threads — only process leaders (Tgid == PID)
        let tgid_path = format!("{}/{}/status", procfs_root(), pid_str);
        if let Ok(status) = fs::read_to_string(&tgid_path) {
            if let Some(tgid_line) = status.lines().find(|l| l.starts_with("Tgid:")) {
                let tgid = tgid_line.split_whitespace().nth(1).unwrap_or("");
                if tgid != pid_str {
                    continue;
                }
            }
        }

        // Read CPU time + page faults from /proc/[pid]/stat
        let proc_stat = match read_proc_stat(&pid_str) {
            Some(s) => s,
            None => continue,
        };

        let pid: u32 = pid_str.parse().unwrap_or(0);

        // CPU time delta
        let prev_ticks = prev_cpu_ticks.get(&pid).copied().unwrap_or(proc_stat.cpu_ticks);
        let cpu_delta = proc_stat.cpu_ticks.saturating_sub(prev_ticks);
        prev_cpu_ticks.insert(pid, proc_stat.cpu_ticks);
        total_all_cpu_ticks += cpu_delta;

        // Page fault deltas
        let (prev_min, prev_maj) = prev_page_faults.get(&pid).copied()
            .unwrap_or((proc_stat.minflt, proc_stat.majflt));
        let minflt_delta = proc_stat.minflt.saturating_sub(prev_min);
        let majflt_delta = proc_stat.majflt.saturating_sub(prev_maj);
        prev_page_faults.insert(pid, (proc_stat.minflt, proc_stat.majflt));
        let pgfaults = minflt_delta + majflt_delta * 10; // Major faults weighted 10× (disk I/O)
        total_all_pgfaults += pgfaults;

        // Read PSS — only refresh from /proc every 5 cycles (smaps_rollup is expensive)
        let pss = if refresh_pss {
            let val = read_pss_kb(&pid_str).unwrap_or_else(|| {
                read_rss_pages(&pid_str).unwrap_or(0) * 4 // pages → KB
            });
            pss_cache.insert(pid, val);
            val
        } else {
            pss_cache.get(&pid).copied().unwrap_or_else(|| {
                // First time seeing this PID — must read
                let val = read_pss_kb(&pid_str).unwrap_or_else(|| {
                    read_rss_pages(&pid_str).unwrap_or(0) * 4
                });
                pss_cache.insert(pid, val);
                val
            })
        };
        total_all_pss += pss;

        // Disk I/O delta from /proc/[pid]/io
        let current_io = read_io_bytes(&pid_str).unwrap_or(0);
        let prev_io = prev_io_bytes.get(&pid).copied().unwrap_or(current_io);
        let io_delta = current_io.saturating_sub(prev_io);
        prev_io_bytes.insert(pid, current_io);
        total_all_io_bytes += io_delta;

        // Check if this process belongs to a pod
        let cgroup_path = format!("{}/{}/cgroup", procfs_root(), pid_str);
        let cgroup_content = match fs::read_to_string(&cgroup_path) {
            Ok(c) => c,
            Err(_) => continue,
        };

        if let Some(pod_uid) = extract_pod_uid(&cgroup_content) {
            // Network bytes from eBPF (if available)
            let net = pid_net_bytes.get(&pid)
                .map(|(tx, rx)| tx + rx)
                .unwrap_or(0);

            process_metrics.push(ProcessMetrics {
                pod_uid,
                cpu_ticks: cpu_delta,
                rss_pages: pss,
                minflt_delta,
                majflt_delta,
                io_bytes_delta: io_delta,
                net_bytes: net,
            });
        }
    }

    if process_metrics.is_empty() {
        return Vec::new();
    }

    // Phase 2: Aggregate per-process metrics to per-pod
    struct PodMetrics {
        cpu_ticks: u64,
        pss_kb: u64,
        pgfaults: u64,
        io_bytes: u64,
        net_bytes: u64,
    }

    let mut pod_metrics: HashMap<String, PodMetrics> = HashMap::new();
    let mut total_all_net_bytes: u64 = 0;

    for pm in &process_metrics {
        let entry = pod_metrics.entry(pm.pod_uid.clone()).or_insert(PodMetrics {
            cpu_ticks: 0,
            pss_kb: 0,
            pgfaults: 0,
            io_bytes: 0,
            net_bytes: 0,
        });
        entry.cpu_ticks += pm.cpu_ticks;
        entry.pss_kb += pm.rss_pages;
        entry.pgfaults += pm.minflt_delta + pm.majflt_delta * 10;
        entry.io_bytes += pm.io_bytes_delta;
        entry.net_bytes += pm.net_bytes;
        total_all_net_bytes += pm.net_bytes;
    }

    // Phase 3: Normalize against ALL processes
    let total_cpu_ticks = total_all_cpu_ticks;
    let total_pss = total_all_pss;
    let total_pgfaults = total_all_pgfaults;

    // Phase 4: Attribute power proportionally
    //
    // CPU power model:
    //   When per-core hardware counters are available:
    //     Per-core power estimated from cycles (frequency-weighted work).
    //     Pod's share of each core = pod's CPU time on that core / total.
    //     Pod CPU power = Σ(pod_share × core_power), calibrated to Redfish total.
    //   When counters unavailable:
    //     Fallback to simple CPU time ratio.
    //
    // Memory power model:
    //   When LLC miss counters are available:
    //     60% PSS (static DRAM refresh) + 40% LLC misses (dynamic DRAM access)
    //   When unavailable: 100% PSS.

    // Build per-core power weights from hardware counters
    // Cycles are the best proxy for power: P ∝ V²f, and cycles = f × time.
    // More cycles on a core = more power consumed by that core.
    let has_core_counters = !core_counters.is_empty();
    let total_cycles: u64 = core_counters.iter().map(|c| c.cycles).sum();

    let has_llc = total_llc_misses > 0;
    let pss_weight = if has_llc { 0.6 } else { 1.0 };
    let llc_weight = if has_llc { 0.4 } else { 0.0 };

    pod_metrics
        .iter()
        .map(|(pod_uid, metrics)| {
            // CPU power attribution
            let cpu_ratio = if total_cpu_ticks > 0 {
                metrics.cpu_ticks as f64 / total_cpu_ticks as f64
            } else {
                0.0
            };

            // CPU power: falls back to time ratio for now.
            // When eBPF per-PID per-core time is available (tracefs mounted),
            // the separate enumerate_pods_ebpf_weighted path overrides this
            // with per-core frequency-weighted attribution.
            let pod_cpu_uw = (total_cpu_uw as f64 * cpu_ratio) as u64;

            // Memory power: PSS (static) + LLC misses (dynamic)
            let pss_ratio = if total_pss > 0 {
                metrics.pss_kb as f64 / total_pss as f64
            } else {
                0.0
            };
            let llc_ratio = cpu_ratio; // proxy: LLC misses ∝ CPU activity
            let mem_ratio = pss_weight * pss_ratio + llc_weight * llc_ratio;
            let pod_mem_uw = (total_mem_uw as f64 * mem_ratio) as u64;

            // Storage power proportional to disk I/O bytes
            let disk_io_ratio = if total_all_io_bytes > 0 {
                metrics.io_bytes as f64 / total_all_io_bytes as f64
            } else {
                0.0
            };
            let pod_storage_uw = (total_storage_uw as f64 * disk_io_ratio) as u64;

            // Network I/O power proportional to TCP bytes (from eBPF)
            // Falls back to CPU ratio when eBPF net data unavailable
            let net_ratio = if total_all_net_bytes > 0 {
                metrics.net_bytes as f64 / total_all_net_bytes as f64
            } else {
                cpu_ratio // proxy: more CPU activity ≈ more network
            };
            let pod_io_uw = (total_io_uw as f64 * net_ratio) as u64;

            // Resolve pod name and namespace
            let identity = pod_cache.get(pod_uid);
            let (pod_name, namespace) = match identity {
                Some(info) => (info.name.clone(), info.namespace.clone()),
                None => (pod_uid.clone(), "unknown".into()),
            };

            PodPowerReport {
                node_name: node_name.to_string(),
                pod_uid: pod_uid.clone(),
                pod_name,
                namespace,
                cpu_uw: pod_cpu_uw,
                memory_uw: pod_mem_uw,
                gpu_uw: 0,
                storage_uw: pod_storage_uw,
                io_uw: pod_io_uw,
                total_uw: pod_cpu_uw + pod_mem_uw + pod_storage_uw + pod_io_uw,
                timestamp: SystemTime::now(),
                workload_uid: identity.map(|i| i.workload_uid.clone()).unwrap_or_default(),
                workload_name: identity.map(|i| i.workload_name.clone()).unwrap_or_default(),
                workload_kind: identity.map(|i| i.workload_kind.clone()).unwrap_or_default(),
                workload_category: identity.map(|i| i.workload_category.as_str().to_string()).unwrap_or("application".into()),
                labels: identity.map(|i| i.labels.clone()).unwrap_or_default(),
            }
        })
        .collect()
}

/// Clean up stale PIDs from the CPU ticks cache.
/// Called periodically to prevent unbounded growth.
fn cleanup_stale_pids(
    prev_cpu_ticks: &mut HashMap<u32, u64>,
    prev_page_faults: &mut HashMap<u32, (u64, u64)>,
    pss_cache: &mut HashMap<u32, u64>,
    prev_io_bytes: &mut HashMap<u32, u64>,
) {
    let active_pids: std::collections::HashSet<u32> = fs::read_dir(procfs_root())
        .map(|entries| {
            entries
                .filter_map(|e| e.ok())
                .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
                .collect()
        })
        .unwrap_or_default();

    prev_cpu_ticks.retain(|pid, _| active_pids.contains(pid));
    prev_page_faults.retain(|pid, _| active_pids.contains(pid));
    pss_cache.retain(|pid, _| active_pids.contains(pid));
    prev_io_bytes.retain(|pid, _| active_pids.contains(pid));
}

// ─── Helpers ─────────────────────────────────────────────────────

fn energy_to_power(energy_uj: u64, interval_ns: u64) -> u64 {
    if interval_ns == 0 { return 0; }
    ((energy_uj as u128 * 1_000_000_000) / interval_ns as u128) as u64
}

fn get_node_name() -> String {
    std::env::var("NODE_NAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .or_else(|_| fs::read_to_string("/etc/hostname").map(|s| s.trim().to_string()))
        .unwrap_or_else(|_| "unknown".into())
}

fn count_processes() -> u32 {
    fs::read_dir(procfs_root())
        .map(|entries| {
            entries
                .filter_map(|e| e.ok())
                .filter(|e| {
                    e.file_name()
                        .to_str()
                        .map(|s| s.chars().all(|c| c.is_ascii_digit()))
                        .unwrap_or(false)
                })
                .count() as u32
        })
        .unwrap_or(0)
}

/// Add per-pod GPU power from DCGM exporter metrics.
///
/// DCGM metrics include pod name and namespace directly:
///   DCGM_FI_DEV_POWER_USAGE{...,namespace="default",pod="gpu-workload-xxx",...} 49.157
async fn add_gpu_power_to_pods(node_name: &str, pods: &mut Vec<PodPowerReport>, http_client: &reqwest::Client, pod_cache: &HashMap<String, PodIdentity>) {
    let dcgm_url = if let Ok(url) = std::env::var("DCGM_EXPORTER_URL") {
        if url.contains(".svc") {
            hardware::gpu::discover_dcgm_url_pub().unwrap_or(url)
        } else {
            url
        }
    } else {
        match hardware::gpu::discover_dcgm_url_pub() {
            Some(url) => url,
            None => return,
        }
    };

    let resp = match http_client.get(&dcgm_url).send().await {
        Ok(r) => r,
        Err(_) => return,
    };
    let body = match resp.text().await {
        Ok(b) => b,
        Err(_) => return,
    };

    for line in body.lines() {
        if !line.starts_with("DCGM_FI_DEV_POWER_USAGE{") {
            continue;
        }

        // Filter by this node's hostname
        if let Some(h) = extract_dcgm_label(line, "Hostname") {
            if h != node_name { continue; }
        }

        let pod_name = match extract_dcgm_label(line, "pod") {
            Some(p) if !p.is_empty() => p,
            _ => continue,
        };
        let namespace = extract_dcgm_label(line, "namespace").unwrap_or_default();

        let watts: f64 = line.rsplit_once(' ')
            .and_then(|(_, v)| v.parse().ok())
            .unwrap_or(0.0);
        if watts <= 0.0 { continue; }

        let gpu_uw = (watts * 1_000_000.0) as u64;

        // Find matching pod and add GPU power
        if let Some(pod) = pods.iter_mut().find(|p| p.pod_name == pod_name && p.namespace == namespace) {
            pod.gpu_uw += gpu_uw;
            pod.recalculate_total();
        } else {
            // Pod not in cgroup scan -- look up real UID from K8s API cache
            let found = pod_cache.iter()
                .find(|(_, info)| info.name == pod_name && info.namespace == namespace);

            if let Some((uid, identity)) = found {
                pods.push(PodPowerReport {
                    node_name: node_name.to_string(),
                    pod_uid: uid.clone(),
                    pod_name,
                    namespace,
                    cpu_uw: 0,
                    memory_uw: 0,
                    gpu_uw: gpu_uw,
                    storage_uw: 0,
                    io_uw: 0,
                    total_uw: gpu_uw,
                    timestamp: SystemTime::now(),
                    workload_uid: identity.workload_uid.clone(),
                    workload_name: identity.workload_name.clone(),
                    workload_kind: identity.workload_kind.clone(),
                    workload_category: identity.workload_category.as_str().to_string(),
                    labels: identity.labels.clone(),
                });
            } else {
                log::debug!("GPU pod {}/{} not in K8s cache — skipping", namespace, pod_name);
            }
        }
    }
}

/// Extract a label from a Prometheus DCGM metric line.
fn extract_dcgm_label(line: &str, label: &str) -> Option<String> {
    let pattern = format!("{}=\"", label);
    let start = line.find(&pattern)? + pattern.len();
    let end = start + line[start..].find('"')?;
    Some(line[start..end].to_string())
}

/// Extract pod UID from cgroup v2 content.
///
/// OpenShift format:
///   0::/kubepods.slice/kubepods-burstable.slice/kubepods-burstable-pod<UID>.slice/crio-...
fn extract_pod_uid(cgroup_content: &str) -> Option<String> {
    for line in cgroup_content.lines() {
        let path = line.rsplit(':').next().unwrap_or("");
        if let Some(pos) = path.find("-pod") {
            let after = &path[pos + 4..];
            let uid: String = after
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                .collect();
            if uid.len() >= 8 {
                return Some(uid.replace('_', "-"));
            }
        }
    }
    None
}
