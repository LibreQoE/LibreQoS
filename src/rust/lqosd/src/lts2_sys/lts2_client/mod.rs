//#![warn(missing_docs)]
//! LTS Client. This is designed to be dynamically linked and loaded at runtime in
//! `lqosd`. As such, it exposes a relatively simple API.
//!
//! Since Rust lacks a stable ABI, the API is defined as a stable C ABI. This reduces
//! the range of things we can do - but means we won't run into "DLL Hell" issues.

mod client_commands;
mod ingestor;
mod license_check;
mod remote_commands;

use crate::lts2_sys::shared_types;
use crate::lts2_sys::shared_types::CircuitRetransmits;
use client_commands::LtsClientCommand;
pub(crate) use license_check::{LicenseStatus, get_license_status, set_license_status};
use lqos_config::load_config;
pub(crate) use remote_commands::enqueue;
use std::sync::mpsc;
use tokio::sync::oneshot;
use tracing::{error, warn};

pub fn spawn_lts2(
    control_tx: tokio::sync::mpsc::Sender<super::control_channel::ControlChannelCommand>,
) -> anyhow::Result<()> {
    // Channel construction
    let (tx, rx) = mpsc::channel::<LtsClientCommand>();
    client_commands::set_command_channel(tx)?;

    // Launch the ingestor thread
    let ingestor = ingestor::start_ingestor();

    // Message Pump
    std::thread::spawn(move || {
        while let Ok(msg) = rx.recv() {
            match msg {
                LtsClientCommand::IngestData(data) => {
                    if let Err(e) = ingestor.send(data) {
                        warn!("Failed to send data to ingestor: {:?}", e);
                    }
                }
                LtsClientCommand::LicenseStatus(channel) => {
                    let status = get_license_status();
                    let _ = channel.send(status.license_type);
                }
                LtsClientCommand::TrialDaysRemaining(channel) => {
                    let status = get_license_status();
                    let _ = channel.send(status.trial_expires);
                }
                LtsClientCommand::IngestBatchComplete => {
                    // Submit to the unified channel system
                    let _ =
                        ingestor.send(ingestor::commands::IngestorCommand::IngestBatchComplete {
                            submit: control_tx.clone(),
                        });
                }
            }
        }
        warn!("Insight Client message pump exited");
    });

    Ok(()) // Success
}

pub fn submit_network_tree(timestamp: u64, tree: &[u8]) -> anyhow::Result<()> {
    if let Ok(tx) = client_commands::get_command_channel() {
        let tree = tree.to_vec();
        if tx
            .send(LtsClientCommand::IngestData(
                ingestor::commands::IngestorCommand::NetworkTree { timestamp, tree },
            ))
            .is_err()
        {
            println!("Failed to send network tree to LTS2 client");
            return Err(anyhow::anyhow!(
                "Failed to send network tree to LTS2 client"
            ));
        }
    }
    Ok(()) // SUCCESS
}

pub fn submit_shaped_devices(timestamp: u64, devices: &[u8]) -> anyhow::Result<()> {
    let devices = devices.to_vec();
    if let Ok(tx) = client_commands::get_command_channel()
        && tx
            .send(LtsClientCommand::IngestData(
                ingestor::commands::IngestorCommand::ShapedDevices { timestamp, devices },
            ))
            .is_err()
    {
        println!("Failed to send shaped devices to LTS2 client");
        return Err(anyhow::anyhow!(
            "Failed to send shaped devices to LTS2 client"
        ));
    }
    Ok(()) // SUCCESS
}

pub fn submit_total_throughput(throughput: shared_types::ShaperThroughput) -> anyhow::Result<()> {
    if let Ok(tx) = client_commands::get_command_channel() {
        if tx
            .send(LtsClientCommand::IngestData(
                ingestor::commands::IngestorCommand::TotalThroughput {
                    timestamp: throughput.tick,
                    download_bytes: throughput.bytes_per_second_down as u64,
                    upload_bytes: throughput.bytes_per_second_up as u64,
                    shaped_download_bytes: throughput.shaped_bytes_per_second_down as u64,
                    shaped_upload_bytes: throughput.shaped_bytes_per_second_up as u64,
                    packets_down: throughput.packets_down as u64,
                    packets_up: throughput.packets_up as u64,
                    tcp_packets_down: throughput.tcp_packets_down as u64,
                    tcp_packets_up: throughput.tcp_packets_up as u64,
                    udp_packets_down: throughput.udp_packets_down as u64,
                    udp_packets_up: throughput.udp_packets_up as u64,
                    icmp_packets_down: throughput.icmp_packets_down as u64,
                    icmp_packets_up: throughput.icmp_packets_up as u64,
                    max_rtt: throughput.max_rtt,
                    min_rtt: throughput.min_rtt,
                    median_rtt: throughput.median_rtt,
                    tcp_retransmits_down: throughput.tcp_retransmits_down,
                    tcp_retransmits_up: throughput.tcp_retransmits_up,
                    cake_marks_down: throughput.cake_marks_down,
                    cake_marks_up: throughput.cake_marks_up,
                    cake_drops_down: throughput.cake_drops_down,
                    cake_drops_up: throughput.cake_drops_up,
                },
            ))
            .is_err()
        {
            println!("Failed to send total throughput to LTS2 client");
            return Err(anyhow::anyhow!(
                "Failed to send total throughput to LTS2 client"
            ));
        }
    } else {
        println!("Failed to get command channel");
        return Err(anyhow::anyhow!("Failed to get command channel"));
    }
    Ok(()) // SUCCESS
}

pub fn submit_shaper_utilization(
    timestamp: u64,
    average_cpu: f32,
    peak_cpu: f32,
    memory_percent: f32,
) -> anyhow::Result<()> {
    if let Ok(tx) = client_commands::get_command_channel()
        && let Err(e) = tx.send(LtsClientCommand::IngestData(
            ingestor::commands::IngestorCommand::ShaperUtilization {
                tick: timestamp,
                average_cpu,
                peak_cpu,
                memory_percent,
            },
        ))
    {
        println!("Failed to send shaper utilization to LTS2 client: {e:?}");
        return Err(anyhow::anyhow!(
            "Failed to send shaper utilization to LTS2 client"
        ));
    }
    Ok(()) // SUCCESS
}

pub fn submit_circuit_throughput_batch(
    batch: &[crate::lts2_sys::shared_types::CircuitThroughput],
) -> anyhow::Result<()> {
    if let Ok(tx) = client_commands::get_command_channel()
        && tx
            .send(LtsClientCommand::IngestData(
                ingestor::commands::IngestorCommand::CircuitThroughputBatch(batch.to_vec()),
            ))
            .is_err()
    {
        error!("Failed to send circuit throughput batch to LTS2 client");
        return Err(anyhow::anyhow!(
            "Failed to send circuit throughput batch to LTS2 client"
        ));
    }
    Ok(()) // SUCCESS
}

pub fn submit_circuit_retransmits_batch(batch: &[CircuitRetransmits]) -> anyhow::Result<()> {
    if let Ok(tx) = client_commands::get_command_channel()
        && tx
            .send(LtsClientCommand::IngestData(
                ingestor::commands::IngestorCommand::CircuitRetransmitsBatch(batch.to_vec()),
            ))
            .is_err()
    {
        println!("Failed to send circuit retransmits batch to LTS2 client");
        return Err(anyhow::anyhow!(
            "Failed to send circuit retransmits batch to LTS2 client"
        ));
    }
    Ok(()) // SUCCESS
}

pub fn submit_circuit_rtt_batch(
    batch: &[crate::lts2_sys::shared_types::CircuitRtt],
) -> anyhow::Result<()> {
    if let Ok(tx) = client_commands::get_command_channel()
        && tx
            .send(LtsClientCommand::IngestData(
                ingestor::commands::IngestorCommand::CircuitRttBatch(batch.to_vec()),
            ))
            .is_err()
    {
        error!("Failed to send circuit RTT batch to LTS2 client");
        return Err(anyhow::anyhow!(
            "Failed to send circuit RTT batch to LTS2 client"
        ));
    }
    Ok(()) // SUCCESS
}

pub fn submit_circuit_cake_drops_batch(
    batch: &[crate::lts2_sys::shared_types::CircuitCakeDrops],
) -> anyhow::Result<()> {
    if let Ok(tx) = client_commands::get_command_channel()
        && tx
            .send(LtsClientCommand::IngestData(
                ingestor::commands::IngestorCommand::CircuitCakeDropsBatch(batch.to_vec()),
            ))
            .is_err()
    {
        println!("Failed to send circuit cake drops batch to LTS2 client");
        return Err(anyhow::anyhow!(
            "Failed to send circuit cake drops batch to LTS2 client"
        ));
    }
    Ok(()) // SUCCESS
}

pub fn submit_circuit_cake_marks_batch(
    batch: &[crate::lts2_sys::shared_types::CircuitCakeMarks],
) -> anyhow::Result<()> {
    if let Ok(tx) = client_commands::get_command_channel()
        && tx
            .send(LtsClientCommand::IngestData(
                ingestor::commands::IngestorCommand::CircuitCakeMarksBatch(batch.to_vec()),
            ))
            .is_err()
    {
        println!("Failed to send circuit cake marks batch to LTS2 client");
        return Err(anyhow::anyhow!(
            "Failed to send circuit cake marks batch to LTS2 client"
        ));
    }
    Ok(()) // SUCCESS
}

pub fn submit_site_throughput_batch(batch: &[shared_types::SiteThroughput]) -> anyhow::Result<()> {
    if let Ok(tx) = client_commands::get_command_channel()
        && tx
            .send(LtsClientCommand::IngestData(
                ingestor::commands::IngestorCommand::SiteThroughputBatch(batch.to_vec()),
            ))
            .is_err()
    {
        error!("Failed to send site throughput batch to LTS2 client");
        return Err(anyhow::anyhow!(
            "Failed to send site throughput batch to LTS2 client"
        ));
    }
    Ok(()) // SUCCESS
}

pub fn submit_site_retransmits_batch(
    batch: &[shared_types::SiteRetransmits],
) -> anyhow::Result<()> {
    if let Ok(tx) = client_commands::get_command_channel()
        && tx
            .send(LtsClientCommand::IngestData(
                ingestor::commands::IngestorCommand::SiteRetransmitsBatch(batch.to_vec()),
            ))
            .is_err()
    {
        error!("Failed to send site retransmits batch to LTS2 client");
        return Err(anyhow::anyhow!(
            "Failed to send site retransmits batch to LTS2 client"
        ));
    }
    Ok(()) // SUCCESS
}

pub fn submit_site_cake_drops_batch(batch: &[shared_types::SiteCakeDrops]) -> anyhow::Result<()> {
    if let Ok(tx) = client_commands::get_command_channel()
        && tx
            .send(LtsClientCommand::IngestData(
                ingestor::commands::IngestorCommand::SiteCakeDropsBatch(batch.to_vec()),
            ))
            .is_err()
    {
        println!("Failed to send site cake drops batch to LTS2 client");
        return Err(anyhow::anyhow!(
            "Failed to send site cake drops batch to LTS2 client"
        ));
    }
    Ok(()) // SUCCESS
}

pub fn submit_site_cake_marks_batch(batch: &[shared_types::SiteCakeMarks]) -> anyhow::Result<()> {
    if let Ok(tx) = client_commands::get_command_channel()
        && tx
            .send(LtsClientCommand::IngestData(
                ingestor::commands::IngestorCommand::SiteCakeMarksBatch(batch.to_vec()),
            ))
            .is_err()
    {
        println!("Failed to send site cake marks batch to LTS2 client");
        return Err(anyhow::anyhow!(
            "Failed to send site cake marks batch to LTS2 client"
        ));
    }
    Ok(()) // SUCCESS
}

pub fn submit_site_rtt_batch(batch: &[shared_types::SiteRtt]) -> anyhow::Result<()> {
    if let Ok(tx) = client_commands::get_command_channel()
        && tx
            .send(LtsClientCommand::IngestData(
                ingestor::commands::IngestorCommand::SiteRttBatch(batch.to_vec()),
            ))
            .is_err()
    {
        println!("Failed to send site RTT batch to LTS2 client");
        return Err(anyhow::anyhow!(
            "Failed to send site RTT batch to LTS2 client"
        ));
    }
    Ok(()) // SUCCESS
}

#[allow(dead_code)]
pub fn get_lts_license_status() -> anyhow::Result<i32> {
    if let Ok(tx) = client_commands::get_command_channel() {
        let (otx, orx) = oneshot::channel();
        if tx.send(LtsClientCommand::LicenseStatus(otx)).is_err() {
            error!("Failed to send license status request to LTS2 client");
            return Err(anyhow::anyhow!(
                "Failed to send license status request to LTS2 client"
            ));
        }
        return if let Ok(result) = orx.blocking_recv() {
            Ok(result)
        } else {
            error!("Failed to receive license status response from LTS2 client");
            Err(anyhow::anyhow!(
                "Failed to receive license status response from LTS2 client"
            ))
        };
    }
    Err(anyhow::anyhow!("Failed to get command channel"))
}

#[allow(dead_code)]
pub fn get_lts_license_trial_remaining() -> anyhow::Result<i32> {
    if let Ok(tx) = client_commands::get_command_channel() {
        let (otx, orx) = oneshot::channel();
        if tx.send(LtsClientCommand::TrialDaysRemaining(otx)).is_err() {
            error!("Failed to send trial days remaining request to LTS2 client");
            return Err(anyhow::anyhow!(
                "Failed to send trial days remaining request to LTS2 client"
            ));
        }
        return if let Ok(result) = orx.blocking_recv() {
            Ok(result)
        } else {
            error!("Failed to receive trial days remaining response from LTS2 client");
            Err(anyhow::anyhow!(
                "Failed to receive trial days remaining response from LTS2 client"
            ))
        };
    }
    Err(anyhow::anyhow!("Failed to get command channel"))
}

pub async fn get_lts_license_status_async() -> anyhow::Result<i32> {
    if let Ok(tx) = client_commands::get_command_channel() {
        let (otx, orx) = oneshot::channel();
        if tx.send(LtsClientCommand::LicenseStatus(otx)).is_err() {
            error!("Failed to send license status request to LTS2 client");
            return Err(anyhow::anyhow!(
                "Failed to send license status request to LTS2 client"
            ));
        }
        return if let Ok(result) = orx.await {
            Ok(result)
        } else {
            error!("Failed to receive license status response from LTS2 client");
            Err(anyhow::anyhow!(
                "Failed to receive license status response from LTS2 client"
            ))
        };
    }
    Err(anyhow::anyhow!("Failed to get command channel"))
}

pub async fn get_lts_license_trial_remaining_async() -> anyhow::Result<i32> {
    if let Ok(tx) = client_commands::get_command_channel() {
        let (otx, orx) = oneshot::channel();
        if tx.send(LtsClientCommand::TrialDaysRemaining(otx)).is_err() {
            error!("Failed to send trial days remaining request to LTS2 client");
            return Err(anyhow::anyhow!(
                "Failed to send trial days remaining request to LTS2 client"
            ));
        }
        return if let Ok(result) = orx.await {
            Ok(result)
        } else {
            error!("Failed to receive trial days remaining response from LTS2 client");
            Err(anyhow::anyhow!(
                "Failed to receive trial days remaining response from LTS2 client"
            ))
        };
    }
    Err(anyhow::anyhow!("Failed to get command channel"))
}

pub fn ingest_batch_complete() -> anyhow::Result<()> {
    if !crate::lts2_sys::can_submit_long_term_stats() {
        return Ok(());
    }
    if let Ok(tx) = client_commands::get_command_channel()
        && tx.send(LtsClientCommand::IngestBatchComplete).is_err()
    {
        error!("Failed to send ingest batch complete message to LTS2 client");
        return Err(anyhow::anyhow!(
            "Failed to send ingest batch complete message to LTS2 client"
        ));
    }
    Ok(())
}

pub fn one_way_flow(flow: shared_types::OneWayFlow) -> anyhow::Result<()> {
    if let Ok(tx) = client_commands::get_command_channel()
        && tx
            .send(LtsClientCommand::IngestData(
                ingestor::commands::IngestorCommand::OneWayFlow {
                    start_time: flow.start_time,
                    end_time: flow.end_time,
                    local_ip: flow.local_ip,
                    remote_ip: flow.remote_ip,
                    protocol: flow.protocol,
                    dst_port: flow.dst_port,
                    src_port: flow.src_port,
                    bytes: flow.bytes,
                    circuit_hash: flow.circuit_hash,
                },
            ))
            .is_err()
    {
        error!("Failed to send one-way flow to LTS2 client");
        return Err(anyhow::anyhow!(
            "Failed to send one-way flow to LTS2 client"
        ));
    }
    Ok(())
}

pub fn two_way_flow(flow: shared_types::TwoWayFlow) -> anyhow::Result<()> {
    if let Ok(tx) = client_commands::get_command_channel()
        && tx
            .send(LtsClientCommand::IngestData(
                ingestor::commands::IngestorCommand::TwoWayFlow {
                    start_time: flow.start_time,
                    end_time: flow.end_time,
                    local_ip: flow.local_ip,
                    remote_ip: flow.remote_ip,
                    protocol: flow.protocol,
                    dst_port: flow.dst_port,
                    src_port: flow.src_port,
                    bytes_down: flow.bytes_down,
                    bytes_up: flow.bytes_up,
                    retransmit_times_down: flow.retransmit_times_down,
                    retransmit_times_up: flow.retransmit_times_up,
                    rtt1: flow.rtt[0],
                    rtt2: flow.rtt[1],
                    circuit_hash: flow.circuit_hash,
                    packets_down: flow.packets_down.unwrap_or_default(),
                    packets_up: flow.packets_up.unwrap_or_default(),
                },
            ))
            .is_err()
    {
        error!("Failed to send two-way flow to LTS2 client");
        return Err(anyhow::anyhow!(
            "Failed to send two-way flow to LTS2 client"
        ));
    }
    Ok(())
}

pub fn allow_subnet(ip_string: String) -> anyhow::Result<()> {
    if let Ok(tx) = client_commands::get_command_channel()
        && tx
            .send(LtsClientCommand::IngestData(
                ingestor::commands::IngestorCommand::AllowSubnet(ip_string),
            ))
            .is_err()
    {
        error!("Failed to send allow subnet to LTS2 client");
        return Err(anyhow::anyhow!(
            "Failed to send allow subnet to LTS2 client"
        ));
    }
    Ok(())
}

pub fn ignore_subnet(ip_string: String) -> anyhow::Result<()> {
    if let Ok(tx) = client_commands::get_command_channel()
        && tx
            .send(LtsClientCommand::IngestData(
                ingestor::commands::IngestorCommand::IgnoreSubnet(ip_string),
            ))
            .is_err()
    {
        error!("Failed to send ignore subnet to LTS2 client");
        return Err(anyhow::anyhow!(
            "Failed to send ignore subnet to LTS2 client"
        ));
    }
    Ok(())
}

/// `.2.2` Shape A: hand the ordered blackboard fragments to the ingestor. Each
/// fragment becomes its own `IngestSession` (see
/// `ingestor::message_queue::emit_blackboard_fragments`); the lts2 server
/// byte-concatenates them within one arena batch and decodes one `Blackboard`.
pub fn submit_blackboard_fragments(fragments: Vec<Vec<u8>>) -> anyhow::Result<()> {
    if fragments.is_empty() {
        return Ok(());
    }
    if let Ok(tx) = client_commands::get_command_channel()
        && tx
            .send(LtsClientCommand::IngestData(
                ingestor::commands::IngestorCommand::BlackboardFragments(fragments),
            ))
            .is_err()
    {
        error!("Failed to send blackboard fragments to LTS2 client");
        return Err(anyhow::anyhow!(
            "Failed to send blackboard fragments to LTS2 client"
        ));
    }
    Ok(())
}

/// `.2.2` Shape A: the board split size (bytes), delegated to the ingestor which
/// owns the session budget.
pub(crate) fn blackboard_fragment_max_bytes() -> usize {
    ingestor::blackboard_fragment_max_bytes()
}

/// Hand one complete, decoded device-telemetry snapshot to the ingestor loop.
pub fn submit_device_telemetry(
    snapshot: Vec<crate::lts2_sys::protocol_v3::DeviceTelemetry>,
) -> anyhow::Result<()> {
    if let Ok(tx) = client_commands::get_command_channel()
        && tx
            .send(LtsClientCommand::IngestData(
                ingestor::commands::IngestorCommand::DeviceTelemetry(snapshot),
            ))
            .is_err()
    {
        error!("Failed to send device telemetry snapshot to LTS2 client");
        return Err(anyhow::anyhow!(
            "Failed to send device telemetry snapshot to LTS2 client"
        ));
    }
    Ok(())
}

fn submit_ingest_command(
    command: ingestor::commands::IngestorCommand,
    what: &str,
) -> anyhow::Result<()> {
    if let Ok(tx) = client_commands::get_command_channel()
        && tx.send(LtsClientCommand::IngestData(command)).is_err()
    {
        error!("Failed to send {what} to LTS2 client");
        return Err(anyhow::anyhow!("Failed to send {what} to LTS2 client"));
    }
    Ok(())
}

/// Hand the inline P3 RTT p95 extras for this flush window to the ingestor.
pub fn submit_p3_rtt_extras(
    extras: crate::lts2_sys::p3_extras::P3RttExtras,
) -> anyhow::Result<()> {
    submit_ingest_command(
        ingestor::commands::IngestorCommand::P3RttExtras(extras),
        "P3 RTT extras",
    )
}

/// Hand P4a Impact/KPI rows to the ingestor (transport-only).
pub fn submit_impact_kpi_batch(
    rows: &[crate::lts2_sys::protocol_v3::ImpactKpi],
) -> anyhow::Result<()> {
    submit_ingest_command(
        ingestor::commands::IngestorCommand::ImpactKpiBatch(rows.to_vec()),
        "impact_kpi batch",
    )
}

/// Hand P4b DNS latency rows to the ingestor (transport-only).
pub fn submit_dns_latency_batch(
    rows: &[crate::lts2_sys::protocol_v3::DnsLatency],
) -> anyhow::Result<()> {
    submit_ingest_command(
        ingestor::commands::IngestorCommand::DnsLatencyBatch(rows.to_vec()),
        "dns_latency batch",
    )
}

/// Hand P4c CAKE tin rows to the ingestor (transport-only).
pub fn submit_cake_tin_batch(rows: &[crate::lts2_sys::protocol_v3::CakeTin]) -> anyhow::Result<()> {
    submit_ingest_command(
        ingestor::commands::IngestorCommand::CakeTinBatch(rows.to_vec()),
        "cake_tin batch",
    )
}

pub fn flow_count(timestamp: u64, flow_count: u64) -> anyhow::Result<()> {
    if let Ok(tx) = client_commands::get_command_channel()
        && tx
            .send(LtsClientCommand::IngestData(
                ingestor::commands::IngestorCommand::FlowCount {
                    timestamp,
                    flow_count,
                },
            ))
            .is_err()
    {
        error!("Failed to send flow count to LTS2 client");
        return Err(anyhow::anyhow!("Failed to send flow count to LTS2 client"));
    }
    Ok(())
}

// Command Interface

pub fn remote_command_count() -> u64 {
    remote_commands::count() as u64
}

pub fn get_commands(callback: fn(Vec<u8>)) {
    // Obtain a local list of commands, clearing the global list
    let commands_to_send = remote_commands::get();

    // Serialize the commands to CBOR
    let Ok(cbor) = serde_cbor::to_vec(&commands_to_send) else {
        warn!("Unable to deserialize remote commands.");
        return;
    };

    // Submit via the callback
    callback(cbor);

    // This ensures that the Vec is dropped and the Mutex is unlocked
}

pub fn get_remote_host() -> String {
    if let Ok(config) = load_config() {
        return config
            .long_term_stats
            .lts_url
            .clone()
            .unwrap_or("insight.libreqos.com".to_string());
    }
    "insight.libreqos.com".to_string()
}
