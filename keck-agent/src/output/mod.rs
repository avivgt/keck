// SPDX-License-Identifier: Apache-2.0

//! Output sinks: how the agent exposes data to the outside world.

mod prometheus;

pub use self::prometheus::{
    AgentMetrics, PodMetric, PrometheusExporter, http_response, request_path,
};
