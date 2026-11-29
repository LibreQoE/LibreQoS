use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use lqos_api::api::CpuTopologySection;
use lqos_bus::{BusRequest, BusResponse, LibreqosBusClient};
use serde_json::{Value, json};
use std::sync::OnceLock;

/// The shaping-CPU topology, computed once at daemon startup (off the request
/// path). `None` = not initialized yet; the endpoint reports topology
/// unavailable instead of guessing.
///
/// The cell holds the mount's own section type on purpose: the daemon's CPU &
/// Workers page and `/api/v3/cpu_workers` read ONE detection result, so the
/// two surfaces cannot disagree and no second detector runs.
static CPU_TOPOLOGY: OnceLock<Option<CpuTopologySection>> = OnceLock::new();

/// The cell above, for the process that builds the mount's state.
pub(crate) fn topology_cell() -> &'static OnceLock<Option<CpuTopologySection>> {
    &CPU_TOPOLOGY
}

/// `lqos-74t.118.3`: initialize the CPU topology section at startup from the
/// same detector the public API reads.
pub(crate) fn init_topology(config: &lqos_config::Config) {
    let detection = lqos_config::detect_shaping_cpus(config);
    let _ = CPU_TOPOLOGY.set(Some(CpuTopologySection::from_detection(detection)));
}

/// The shared section as the page's JSON object.
///
/// The page and the API read one typed snapshot; serialising it here keeps a
/// single construction of the shape (field names and order included).
fn topology_section() -> Value {
    let section = CPU_TOPOLOGY
        .get()
        .and_then(|section| section.clone())
        .unwrap_or_else(|| CpuTopologySection::unavailable("topology_pending"));
    serde_json::to_value(section).unwrap_or_else(|error| {
        json!({
            "available": false,
            "reason": format!("topology_unserialisable: {error}"),
        })
    })
}

/// Build the CPU-usage section from the daemon's 1 Hz sampler. A 0 CPU count
/// means the sampler has not ticked yet (unavailable, not zeros); a length
/// mismatch means the CPU-id join is unproven.
fn cpu_usage_section(snapshot: &crate::system_stats::CpuUsageSnapshot) -> Value {
    if snapshot.num_cpus == 0 {
        return json!({
            "available": false,
            "reason": "system_monitor_unavailable",
            "num_cpus": null,
            "per_cpu": null,
        });
    }
    if snapshot.cpu_usage.len() != snapshot.cpu_ids.len() {
        return json!({
            "available": false,
            "reason": "cpu_id_mapping_unproven",
            "num_cpus": snapshot.num_cpus,
            "per_cpu": null,
        });
    }
    let per_cpu: Vec<Value> = snapshot
        .cpu_usage
        .iter()
        .zip(snapshot.cpu_ids.iter())
        .map(|(percent, cpu_id)| {
            json!({
                "cpu_id": if *cpu_id == u32::MAX {
                    Value::Null
                } else {
                    json!(cpu_id)
                },
                "percent": percent,
            })
        })
        .collect();
    json!({
        "available": true,
        "reason": null,
        "num_cpus": snapshot.num_cpus,
        "per_cpu": per_cpu,
    })
}

fn cpu_usage_json() -> Value {
    cpu_usage_section(&crate::system_stats::cpu_usage_snapshot())
}

fn section_available(section: &Value) -> bool {
    section.get("available").and_then(Value::as_bool) == Some(true)
}

fn section_reason(section: &Value, fallback: &str) -> String {
    section
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or(fallback)
        .to_string()
}

fn push_reason(reasons: &mut Vec<String>, available: bool, section: &Value, fallback: &str) {
    if available {
        return;
    }
    let reason = section_reason(section, fallback);
    if !reasons.contains(&reason) {
        reasons.push(reason);
    }
}

/// Assemble the exact public API shape from the raw `GetCpuWorkers` document
/// plus the daemon-local CPU sources. Pure and unit-testable: no timestamps are
/// invented, and a missing raw section becomes an explicit unavailable object.
pub(crate) fn assemble_cpu_workers(raw: &Value, cpu_usage: Value, topology: Value) -> Value {
    let bridge = raw
        .get("bridge")
        .cloned()
        .unwrap_or_else(|| json!({"available": false, "reason": "bus_payload_incomplete"}));
    let workers = raw
        .get("workers")
        .cloned()
        .unwrap_or_else(|| json!({"available": false, "reason": "bus_payload_incomplete"}));
    let ownership = raw
        .get("ownership")
        .cloned()
        .unwrap_or_else(|| json!({"available": false, "reason": "bus_payload_incomplete"}));
    let moves = raw
        .get("moves")
        .cloned()
        .unwrap_or_else(|| json!({"available": false, "reason": "bus_payload_incomplete"}));

    let sections = [
        (&cpu_usage, "cpu_usage_unavailable"),
        (&topology, "cpu_topology_unavailable"),
        (&bridge, "bridge_unavailable"),
        (&workers, "workers_unavailable"),
        (&ownership, "ownership_unavailable"),
        (&moves, "moves_unavailable"),
    ];
    let mut unavailable_reasons = Vec::new();
    let mut all_available = true;
    let mut any_available = false;
    for (section, fallback) in sections {
        let available = section_available(section);
        all_available &= available;
        any_available |= available;
        push_reason(&mut unavailable_reasons, available, section, fallback);
    }
    let state = if all_available {
        "ok"
    } else if any_available {
        "partial"
    } else {
        "unavailable"
    };
    let generated_at_unix = raw.get("generated_at_unix").cloned().unwrap_or(Value::Null);

    json!({
        "state": state,
        "unavailable_reasons": unavailable_reasons,
        "generated_at_unix": generated_at_unix,
        "cpu_usage": cpu_usage,
        "cpu_topology": topology,
        "bridge": bridge,
        "workers": workers,
        "ownership": ownership,
        "moves": moves,
    })
}

/// 74t171: the additive per-worker utilization section for the CPU page.
/// Served from the bridge snapshot's `workers` rows (busy_ppm/phase_cycles/…)
/// — read-only; an empty set is an explicit unavailable object, never zeros.
pub(crate) fn utilization_section(workers: &[analytics_ipc::WorkerUtilRow]) -> Value {
    if workers.is_empty() {
        json!({
            "available": false,
            "reason": "no_worker_utilization_rows",
            "rows": [],
        })
    } else {
        json!({
            "available": true,
            "reason": null,
            "rows": workers,
        })
    }
}

/// `lqosd --print-cpu-workers [--socket PATH]`: one JSON line for the support
/// bundle's 60 s / 1 s hot-core capture (triage rank 2). Read-only: the
/// bridge's per-worker utilization rows straight from its analytics socket
/// (`--socket`, else `LIBREQOS_ANALYTICS_SOCKET`), plus the running daemon's
/// `GetCpuWorkers` document (ownership, affinity, CPU usage) over the bus.
/// Either source may be absent; that is reported, never invented.
pub fn print_cpu_workers(socket: Option<std::path::PathBuf>) -> i32 {
    let socket = socket.or_else(|| std::env::var_os("LIBREQOS_ANALYTICS_SOCKET").map(Into::into));
    let utilization = match socket.as_ref().map(|path| analytics_ipc::connect_snapshot(path, 1)) {
        Some(Ok(snapshot)) => utilization_section(&snapshot.workers),
        Some(Err(error)) => json!({"available": false, "reason": format!("snapshot: {error:?}"), "rows": []}),
        None => json!({"available": false, "reason": "no analytics socket", "rows": []}),
    };
    let bus = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()
        .and_then(|runtime| {
            runtime.block_on(async {
                let mut client = LibreqosBusClient::new().await.ok()?;
                let responses = client.request(vec![BusRequest::GetCpuWorkers]).await.ok()?;
                responses.into_iter().find_map(|response| match response {
                    BusResponse::CpuWorkers(document) => serde_json::from_str::<Value>(&document).ok(),
                    _ => None,
                })
            })
        });
    let unix_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    println!(
        "{}",
        json!({
            "unix_ms": unix_ms,
            "utilization": utilization,
            "cpu_workers": bus.unwrap_or_else(|| json!({"available": false, "reason": "bus unavailable"})),
        })
    );
    0
}

/// `GET /local-api/cpu-workers` — the same-origin browser surface for the CPU &
/// Workers page. It reuses the daemon's `GetCpuWorkers` bus request and
/// assembles the SAME shape as the public `/cpu_workers` endpoint; the session
/// gate is the node-manager `auth_layer`, not an API key.
pub async fn get_cpu_workers() -> Result<Response, (StatusCode, String)> {
    let mut client = LibreqosBusClient::new().await.map_err(|_| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "lqosd bus unavailable".to_string(),
        )
    })?;
    let responses = client
        .request(vec![BusRequest::GetCpuWorkers])
        .await
        .map_err(|_| {
            (
                StatusCode::BAD_GATEWAY,
                "cpu-workers request failed".to_string(),
            )
        })?;
    for response in responses {
        if let BusResponse::CpuWorkers(document) = response {
            let raw = serde_json::from_str::<Value>(&document).map_err(|_| {
                (
                    StatusCode::BAD_GATEWAY,
                    "cpu-workers payload invalid".to_string(),
                )
            })?;
            let mut assembled = assemble_cpu_workers(&raw, cpu_usage_json(), topology_section());
            // 74t171: additive read-only worker-utilization section (the CPU
            // page's occupancy + phase stack). Empty on an old bridge.
            assembled["utilization"] =
                utilization_section(&crate::bridge_analytics::snapshot().workers);
            let mut response = Json(assembled).into_response();
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            return Ok(response);
        }
    }
    Err((
        StatusCode::BAD_GATEWAY,
        "unexpected bus response for cpu-workers".to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn raw_bus() -> Value {
        json!({
            "schema": 1,
            "generated_at_unix": 123,
            "bridge": {"available": true, "reason": null, "state": "healthy"},
            "workers": {
                "available": true,
                "reason": null,
                "schema": 1,
                "rx_queue_count": 1,
                "tx_queue_count": 1,
                "counter_support": "unsupported",
                "rows": [{
                    "worker_id": 0,
                    "lcore_id": null,
                    "numa_node": null,
                    "rx_queue_ids": null,
                    "tx_queue_id": null,
                    "shared_tx_queue": null,
                    "circuit_count": 0,
                    "solely_owned_node_count": 0,
                    "counters": null,
                    "throughput": null,
                    "throughput_support": "unsupported",
                    "drops": null,
                    "drops_support": "unsupported",
                }],
            },
            "ownership": {
                "available": true,
                "reason": null,
                "generation": "gen",
                "circuits": [
                    {"circuit_id": "c1", "parent_node_id": "root", "name": "Circuit One", "worker_id": 0},
                    {"circuit_id": "c2", "parent_node_id": "root", "name": null, "worker_id": null},
                ],
                "nodes": [
                    {"node_id": "root", "parent_node_id": null, "name": "Root", "worker_ids": [0], "crossing": false},
                    {"node_id": "site:1", "parent_node_id": "root", "name": null, "worker_ids": [0], "crossing": false},
                ],
                "crossings": [],
                "unowned_circuits": 1,
            },
            "moves": {
                "available": false,
                "reason": "no_history_source_v1",
                "source": null,
                "since_unix": null,
                "items": null,
            },
        })
    }

    fn cpu() -> Value {
        json!({
            "available": true,
            "reason": null,
            "num_cpus": 1,
            "per_cpu": [{"cpu_id": 0, "percent": 10}],
        })
    }

    fn topo() -> Value {
        json!({
            "available": true,
            "reason": null,
            "source": "exclusion_disabled",
            "exclude_efficiency_cores": false,
            "from_cache": false,
            "has_hybrid_split": false,
            "possible": [0],
            "performance": [0],
            "efficiency": [],
            "shaping": [0],
            "detail": "Efficiency-core exclusion disabled",
        })
    }

    #[test]
    fn local_response_has_the_exact_assembled_shape() {
        let assembled = assemble_cpu_workers(&raw_bus(), cpu(), topo());
        let keys: BTreeSet<&str> = assembled
            .as_object()
            .expect("object")
            .keys()
            .map(String::as_str)
            .collect();
        let expected: BTreeSet<&str> = [
            "state",
            "unavailable_reasons",
            "generated_at_unix",
            "cpu_usage",
            "cpu_topology",
            "bridge",
            "workers",
            "ownership",
            "moves",
        ]
        .into_iter()
        .collect();
        assert_eq!(
            keys, expected,
            "the local route must expose the public shape"
        );
        assert!(
            assembled.get("schema").is_none(),
            "the raw bus schema marker must not leak into the page shape"
        );
        assert_eq!(
            assembled["state"].as_str(),
            Some("partial"),
            "moves v1 is unavailable"
        );
        assert!(
            assembled["unavailable_reasons"]
                .as_array()
                .expect("reasons")
                .iter()
                .any(|reason| reason.as_str() == Some("no_history_source_v1"))
        );
        assert_eq!(
            assembled["workers"]["counter_support"].as_str(),
            Some("unsupported")
        );
        assert!(assembled["workers"]["rows"][0]["throughput"].is_null());
        assert_eq!(
            assembled["workers"]["rows"][0]["throughput_support"].as_str(),
            Some("unsupported")
        );
        assert_eq!(
            assembled["ownership"]["circuits"][0]["name"].as_str(),
            Some("Circuit One")
        );
        assert!(
            assembled["ownership"]["circuits"][1]["name"].is_null(),
            "an absent name is null, never an empty string"
        );
        assert_eq!(
            assembled["ownership"]["nodes"][0]["name"].as_str(),
            Some("Root")
        );
        assert!(assembled["ownership"]["nodes"][1]["name"].is_null());
        assert_eq!(assembled["generated_at_unix"].as_u64(), Some(123));
        assert!(!assembled.to_string().contains("\"throughput\":0"));
    }

    #[test]
    fn missing_raw_sections_are_unavailable_not_zero() {
        let assembled = assemble_cpu_workers(&json!({}), cpu(), topo());
        assert_eq!(assembled["state"].as_str(), Some("partial"));
        assert_eq!(assembled["workers"]["available"].as_bool(), Some(false));
        assert_eq!(
            assembled["workers"]["reason"].as_str(),
            Some("bus_payload_incomplete")
        );
        assert!(assembled["workers"].get("rows").is_none());
        assert_eq!(assembled["ownership"]["available"].as_bool(), Some(false));
        assert!(assembled.get("schema").is_none());
    }

    #[test]
    fn cpu_usage_length_mismatch_is_unavailable() {
        let snapshot = crate::system_stats::CpuUsageSnapshot {
            cpu_usage: vec![1, 2],
            cpu_ids: vec![0],
            num_cpus: 2,
        };
        let section = cpu_usage_section(&snapshot);
        assert_eq!(section["available"].as_bool(), Some(false));
        assert_eq!(section["reason"].as_str(), Some("cpu_id_mapping_unproven"));
        assert!(section["per_cpu"].is_null());
    }
}

#[cfg(test)]
mod utilization_section_tests {
    use super::*;

    #[test]
    fn empty_rows_are_an_explicit_unavailable_not_zeroed() {
        let section = utilization_section(&[]);
        assert_eq!(section["available"], false);
        assert_eq!(section["reason"], "no_worker_utilization_rows");
        assert_eq!(section["rows"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn rows_are_served_additively() {
        let row = analytics_ipc::WorkerUtilRow {
            queue_id: 3,
            busy_ppm: 492_000,
            busy_ppm_recent: Some(780_000),
            idle_ppm: 150_000,
            laps_per_s: 40,
            busy_laps: 34,
            backlog_mean: 12,
            cycles_per_busy_lap: 1_000,
            phase_cycles: vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10],
            ..Default::default()
        };
        let section = utilization_section(&[row]);
        assert_eq!(section["available"], true);
        assert_eq!(section["rows"][0]["busy_ppm"], 492_000);
        assert_eq!(section["rows"][0]["busy_ppm_recent"], 780_000);
        assert_eq!(section["rows"][0]["phase_cycles"][0], 1);
    }
}
