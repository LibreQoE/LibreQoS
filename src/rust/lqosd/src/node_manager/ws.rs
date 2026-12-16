//! Websocket handling for the node manager. This module provides a websocket router that can be mounted in
//! the main application. Websocket connections are multi-user, and based on a time-based "ticker". They send
//! out updates to all subscribers at a regular interval, sharing the latest information about the system.
//!
//! Private websocket commands are routed through the same `/ws` entrypoint as pubsub subscriptions.
//! Both types of websocket are authenticated using the auth layer.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use crate::lts2_sys::control_channel::ControlChannelCommand;
use crate::node_manager::auth::{LoginResult, login_from_cookie_header};
use crate::node_manager::local_api::{
    circuit, circuit_count, circuit_override, config, dashboard_themes,
    device_counts, directories, dpdk_status, ethernet_caps, executive, flow_explorer, flow_map,
    local_api_keys, lts, network_tree, network_tree_lite, node_rate_overrides,
    node_topology_overrides, packet_analysis, reload_libreqos, scheduler, search,
    shaped_device_api, shaped_devices_page, topology_manager, topology_probes, unknown_ips,
    urgent, warnings,
};
use crate::node_manager::shaper_queries_actor::ShaperQueryCommand;
use crate::node_manager::ws::messages::{
    WS_HANDSHAKE_REQUIREMENT, WsHello, WsRequest, WsResponse, encode_ws_message,
};
use crate::node_manager::ws::publish_subscribe::PubSub;
use crate::node_manager::ws::published_channels::PublishedChannels;
use crate::node_manager::ws::single_user_channels::circuit::{
    circuit_devices_result, circuit_devices_snapshot,
};
use crate::node_manager::ws::single_user_channels::flows_by_circuit::{
    circuit_flow_sankey_result, circuit_top_asns_result, circuit_traffic_flows_result,
};
use crate::node_manager::ws::ticker::channel_ticker;
use crate::system_stats::SystemStats;
use axum::{
    Extension, Router,
    extract::{
        WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{HeaderMap, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::get,
};
use futures_util::{SinkExt, StreamExt};
use lqos_bus::BusRequest;
use lqos_probe::ProbeClient;
use once_cell::sync::Lazy;
use serde_cbor::Value as CborValue;
use tokio::sync::{Semaphore, mpsc::Sender};
use tracing::{debug, warn};

pub(crate) mod messages;
mod publish_subscribe;
mod published_channels;
mod single_user_channels;
mod ticker;

/// The ACM v2 summary mapping, shared with the `/api/v3/virtual_lanes` document.
///
/// The module stays private to the ticker; only this one pure function is
/// re-exported, so the API reads the same fleet mapping the Virtual Lanes page
/// does without widening the WebSocket surface.
pub(crate) use ticker::acm_v2::acm_v2_summary_data_with_context;

const WS_VERSION: &str = include_str!("../../../../VERSION_STRING");
const HANDSHAKE_TIMEOUT_SECS: u64 = 10;
const CONTROL_CHANNEL_SEND_TIMEOUT: Duration = Duration::from_secs(5);
const TOPOLOGY_MANAGER_BLOCKING_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT_SECS: u64 = 15;
static TOPOLOGY_MANAGER_READ_PERMITS: Lazy<Arc<Semaphore>> =
    Lazy::new(|| Arc::new(Semaphore::new(1)));
static TOPOLOGY_MANAGER_BLOCKING_PERMITS: Lazy<Arc<Semaphore>> =
    Lazy::new(|| Arc::new(Semaphore::new(1)));

struct WsUpgradeContext {
    channels: Arc<PubSub>,
    bus_tx: Sender<(tokio::sync::oneshot::Sender<lqos_bus::BusReply>, BusRequest)>,
    control_tx: tokio::sync::mpsc::Sender<ControlChannelCommand>,
    probe_client: ProbeClient,
    shaper_query: Sender<ShaperQueryCommand>,
    browser_language: Option<String>,
    login: LoginResult,
}

async fn send_control_command(
    control_tx: &tokio::sync::mpsc::Sender<ControlChannelCommand>,
    command: ControlChannelCommand,
) -> bool {
    match tokio::time::timeout(CONTROL_CHANNEL_SEND_TIMEOUT, control_tx.send(command)).await {
        Ok(Ok(())) => true,
        Ok(Err(_)) => false,
        Err(_) => {
            warn!("Timed out queueing websocket control-channel command");
            false
        }
    }
}

async fn run_topology_manager_blocking<F>(
    operation: &'static str,
    work: F,
) -> Result<topology_manager::TopologyManagerStateData, StatusCode>
where
    F: FnOnce() -> Result<topology_manager::TopologyManagerStateData, StatusCode> + Send + 'static,
{
    run_topology_manager_blocking_with_timeout(
        operation,
        TOPOLOGY_MANAGER_BLOCKING_TIMEOUT,
        TOPOLOGY_MANAGER_READ_PERMITS.clone(),
        work,
    )
    .await
}

async fn run_topology_manager_mutation_blocking<F>(
    operation: &'static str,
    work: F,
) -> Result<topology_manager::TopologyManagerStateData, StatusCode>
where
    F: FnOnce() -> Result<topology_manager::TopologyManagerStateData, StatusCode> + Send + 'static,
{
    run_topology_manager_blocking_with_timeout(
        operation,
        TOPOLOGY_MANAGER_BLOCKING_TIMEOUT,
        TOPOLOGY_MANAGER_BLOCKING_PERMITS.clone(),
        work,
    )
    .await
}

async fn run_topology_manager_blocking_with_timeout<F>(
    operation: &'static str,
    timeout_duration: Duration,
    permits: Arc<Semaphore>,
    work: F,
) -> Result<topology_manager::TopologyManagerStateData, StatusCode>
where
    F: FnOnce() -> Result<topology_manager::TopologyManagerStateData, StatusCode> + Send + 'static,
{
    let permit = match tokio::time::timeout(timeout_duration, permits.acquire_owned()).await {
        Ok(Ok(permit)) => permit,
        Ok(Err(_)) => {
            warn!(
                operation,
                "Topology manager blocking semaphore is unavailable"
            );
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        Err(_) => {
            warn!(
                operation,
                timeout_ms = timeout_duration.as_millis(),
                "Timed out waiting for topology manager blocking slot"
            );
            return Err(StatusCode::GATEWAY_TIMEOUT);
        }
    };

    tokio::task::block_in_place(move || {
        let _permit = permit;
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)) {
            Ok(result) => result,
            Err(_) => {
                warn!(operation, "Topology manager blocking task panicked");
                Err(StatusCode::INTERNAL_SERVER_ERROR)
            }
        }
    })
}

/// Provides an Axum router for the websocket system. Exposes a single /ws route that supports
/// pubsub subscriptions and private commands.
pub fn websocket_router(
    bus_tx: Sender<(tokio::sync::oneshot::Sender<lqos_bus::BusReply>, BusRequest)>,
    system_usage_tx: crossbeam_channel::Sender<tokio::sync::oneshot::Sender<SystemStats>>,
    control_tx: tokio::sync::mpsc::Sender<crate::lts2_sys::control_channel::ControlChannelCommand>,
    probe_client: ProbeClient,
    shaper_query: Sender<ShaperQueryCommand>,
) -> Router {
    let channels = PubSub::new();
    let ticker_handle = tokio::spawn(channel_ticker(
        channels.clone(),
        bus_tx.clone(),
        system_usage_tx.clone(),
    ));
    tokio::spawn(async move {
        if let Err(err) = ticker_handle.await {
            warn!("Channel ticker task exited: {err}");
        }
    });
    Router::new()
        .route("/ws", get(ws_handler))
        .layer(Extension(channels))
        .layer(Extension(bus_tx.clone()))
        .layer(Extension(control_tx.clone()))
        .layer(Extension(probe_client.clone()))
        .layer(Extension(shaper_query.clone()))
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    Extension(channels): Extension<Arc<PubSub>>,
    Extension(bus_tx): Extension<
        Sender<(tokio::sync::oneshot::Sender<lqos_bus::BusReply>, BusRequest)>,
    >,
    Extension(control_tx): Extension<
        tokio::sync::mpsc::Sender<crate::lts2_sys::control_channel::ControlChannelCommand>,
    >,
    Extension(probe_client): Extension<ProbeClient>,
    Extension(shaper_query): Extension<Sender<ShaperQueryCommand>>,
    headers: HeaderMap,
) -> Response {
    if !websocket_origin_allowed(&headers) {
        warn!("Rejected websocket upgrade with cross-origin Origin header");
        return StatusCode::FORBIDDEN.into_response();
    }

    let has_cookie = headers.contains_key(header::COOKIE);
    let user_agent = headers
        .get(header::USER_AGENT)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("unknown");
    debug!("WS upgrade requested (cookie present: {has_cookie}, ua: {user_agent})");
    let channels = channels.clone();
    let browser_language = headers
        .get(header::ACCEPT_LANGUAGE)
        .and_then(|h| h.to_str().ok())
        .map(|s| s.to_string());
    let login = login_from_cookie_header(
        headers
            .get(header::COOKIE)
            .and_then(|value| value.to_str().ok()),
    )
    .await;
    ws.on_upgrade(move |socket| async move {
        handle_socket(
            socket,
            WsUpgradeContext {
                channels,
                bus_tx,
                control_tx,
                probe_client,
                shaper_query,
                browser_language,
                login,
            },
        )
        .await;
    })
    .into_response()
}

fn websocket_origin_allowed(headers: &HeaderMap) -> bool {
    let Some(origin) = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
    else {
        return true;
    };

    let Some(host) = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
    else {
        return false;
    };

    let Ok(uri) = origin.parse::<Uri>() else {
        return false;
    };
    let Some(scheme) = uri.scheme_str() else {
        return false;
    };
    if scheme != "http" && scheme != "https" {
        return false;
    }

    uri.authority()
        .map(|authority| authority.as_str().eq_ignore_ascii_case(host))
        .unwrap_or(false)
}

async fn handle_socket(socket: WebSocket, context: WsUpgradeContext) {
    debug!("Websocket connected");

    let WsUpgradeContext {
        channels,
        bus_tx,
        control_tx,
        probe_client,
        shaper_query,
        browser_language,
        mut login,
    } = context;

    let (mut ws_tx, mut ws_rx) = socket.split();

    // Larger buffer helps absorb bursts of pubsub updates without stalling
    // interactive request/response messages.
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Arc<Vec<u8>>>(1024);
    let outbound_handle = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            if ws_tx
                .send(Message::Binary((*msg).clone().into()))
                .await
                .is_err()
            {
                break;
            }
        }
    });
    let mut subscribed_channels = HashSet::new();
    let mut handshake_complete = false;
    let handshake_timeout =
        tokio::time::sleep(std::time::Duration::from_secs(HANDSHAKE_TIMEOUT_SECS));
    tokio::pin!(handshake_timeout);

    let hello = WsResponse::Hello {
        hello: WsHello {
            version: WS_VERSION.trim().to_string(),
            requirement: WS_HANDSHAKE_REQUIREMENT.to_string(),
        },
    };
    if send_ws_response(&tx, hello).await {
        outbound_handle.abort();
        let _ = outbound_handle.await;
        return;
    }

    let mut private_state = single_user_channels::PrivateState::new(
        tx.clone(),
        bus_tx,
        control_tx,
        probe_client,
        browser_language,
    );
    loop {
        tokio::select! {
            _ = &mut handshake_timeout, if !handshake_complete => {
                debug!("Websocket handshake timed out");
                break;
            }
            inbound = ws_rx.next() => {
                // Received a websocket message
                match inbound {
                    Some(Ok(msg)) => {
                        let should_close = match tokio::time::timeout(
                            std::time::Duration::from_secs(REQUEST_TIMEOUT_SECS),
                            receive_channel_message(
                                msg,
                                channels.clone(),
                                tx.clone(),
                                &mut subscribed_channels,
                                &mut handshake_complete,
                                &mut WsRequestState {
                                    private_state: &mut private_state,
                                    login: &mut login,
                                    shaper_query: shaper_query.clone(),
                                },
                            ),
                        )
                        .await
                        {
                            Ok(should_close) => should_close,
                            Err(_) => {
                                warn!("Websocket request timed out; closing connection");
                                true
                            }
                        };
                        if should_close {
                            break;
                        }
                    }
                    Some(Err(err)) => {
                        if is_benign_recv_error(&err, handshake_complete) {
                            debug!("Websocket client disconnected: {err}");
                        } else {
                            warn!("Websocket recv error: {err}");
                        }
                        break;
                    }
                    None => break, // The channel has closed
                }
            }
        }
    }
    for channel in subscribed_channels.drain() {
        channels.unsubscribe(channel, tx.clone()).await;
    }
    drop(private_state);
    drop(tx);
    outbound_handle.abort();
    let _ = outbound_handle.await;
    debug!("Websocket disconnected");
}

fn is_benign_recv_error(err: &axum::Error, handshake_complete: bool) -> bool {
    if !handshake_complete {
        return false;
    }
    let err_text = err.to_string();
    err_text.contains("Connection reset by peer") || err_text.contains("Broken pipe")
}

struct WsRequestState<'a> {
    private_state: &'a mut single_user_channels::PrivateState,
    login: &'a mut LoginResult,
    shaper_query: Sender<ShaperQueryCommand>,
}

fn can_write_dashboard_themes(login: LoginResult) -> bool {
    login == LoginResult::Admin
}

async fn receive_channel_message(
    msg: Message,
    channels: Arc<PubSub>,
    tx: Sender<Arc<Vec<u8>>>,
    subscribed_channels: &mut HashSet<PublishedChannels>,
    handshake_complete: &mut bool,
    request_state: &mut WsRequestState<'_>,
) -> bool {
    let payload = match msg {
        Message::Binary(data) => data,
        Message::Text(text) => {
            warn!(
                "Websocket text message received (len {}, hint {})",
                text.len(),
                payload_hint(text.as_bytes())
            );
            return true;
        }
        Message::Ping(_) | Message::Pong(_) => {
            return false;
        }
        Message::Close(frame) => {
            if is_benign_close_frame(frame.as_ref()) {
                debug!("Websocket close frame received: {:?}", frame);
            } else {
                warn!("Websocket close frame received: {:?}", frame);
            }
            return true;
        }
    };

    let request = match decode_ws_request(&payload) {
        Ok(request) => request,
        Err(err) => {
            let prefix = payload_prefix_hex(&payload, 24);
            let hint = payload_hint(&payload);
            warn!(
                "Websocket decode failed: {err} (len {}, prefix {prefix}, hint {hint})",
                payload.len()
            );
            return true;
        }
    };

    if !*handshake_complete {
        if let WsRequest::HelloReply(reply) = request {
            if reply.ack != WS_HANDSHAKE_REQUIREMENT {
                warn!("Websocket handshake ack mismatch");
                return true;
            }
            if *request_state.login == LoginResult::Denied {
                tracing::debug!("Websocket handshake cookie rejected");
                return true;
            }
            *handshake_complete = true;
            debug!("Websocket handshake completed");
            return false;
        }
        warn!("Websocket message received before handshake complete");
        return true;
    }

    match request {
        WsRequest::Subscribe { channel } => {
            // Unknown/retired channels (the lenient decoder's sentinel) are
            // silently skipped: a stale client must neither spam the log nor
            // drop the connection.
            if channel != PublishedChannels::Unknown && !subscribed_channels.contains(&channel) {
                channels.subscribe(channel, tx.clone()).await;
                subscribed_channels.insert(channel);
            }
        }
        WsRequest::Unsubscribe { channel } => {
            if channel != PublishedChannels::Unknown {
                subscribed_channels.remove(&channel);
                channels.unsubscribe(channel, tx.clone()).await;
            }
        }
        WsRequest::Private(command) => {
            request_state.private_state.handle_request(command).await;
        }
        WsRequest::DashletThemes => {
            let response = WsResponse::DashletThemes {
                entries: dashboard_themes::list_theme_entries(),
            };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::DashletSave { name, entries } => {
            let response = if can_write_dashboard_themes(*request_state.login) {
                let data = dashboard_themes::DashletSave { name, entries };
                match dashboard_themes::save_theme_data(&data) {
                    Ok(_) => WsResponse::DashletSaveResult {
                        ok: true,
                        error: None,
                    },
                    Err(err) => WsResponse::DashletSaveResult {
                        ok: false,
                        error: Some(err),
                    },
                }
            } else {
                WsResponse::DashletSaveResult {
                    ok: false,
                    error: Some(
                        "Only administrators can save shared dashboard layouts.".to_string(),
                    ),
                }
            };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::DashletGet { name } => {
            let entries = dashboard_themes::load_theme_entries(&name);
            let response = WsResponse::DashletTheme { name, entries };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::DashletDelete { name } => {
            let response = if can_write_dashboard_themes(*request_state.login) {
                match dashboard_themes::delete_theme_file(&name) {
                    Ok(_) => WsResponse::DashletDeleteResult {
                        ok: true,
                        error: None,
                    },
                    Err(err) => WsResponse::DashletDeleteResult {
                        ok: false,
                        error: Some(err),
                    },
                }
            } else {
                WsResponse::DashletDeleteResult {
                    ok: false,
                    error: Some(
                        "Only administrators can delete shared dashboard layouts.".to_string(),
                    ),
                }
            };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::SchedulerStatus => {
            let response = WsResponse::SchedulerStatus {
                data: scheduler::scheduler_status_data(),
            };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::BridgeHealthStatus => {
            let response = WsResponse::BridgeHealthStatus {
                data: (*crate::bridge_supervisor::bridge_health_status()).clone(),
            };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::DpdkStatus => match dpdk_status::dpdk_status_data(*request_state.login) {
            Ok(data) => {
                let response = WsResponse::DpdkStatusResult { data };
                if send_ws_response(&tx, response).await {
                    return true;
                }
            }
            Err(StatusCode::FORBIDDEN) => {
                let response = WsResponse::Error {
                    message: "Unauthorized".to_string(),
                };
                if send_ws_response(&tx, response).await {
                    return true;
                }
            }
            Err(_) => {
                let response = WsResponse::Error {
                    message: "Unable to load DPDK status".to_string(),
                };
                if send_ws_response(&tx, response).await {
                    return true;
                }
            }
        },
        WsRequest::BridgePublishStatus => {
            let response = WsResponse::BridgePublishStatus {
                data: crate::bridge_broker::outcomes::publish_outcomes(),
            };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::BridgeConvergence => {
            let response = WsResponse::BridgeConvergence {
                data: crate::bridge_broker::convergence_snapshot(),
            };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::BridgeMaintenanceOverride {
            apply_now,
            break_glass_minutes,
        } => {
            let is_admin = *request_state.login == crate::node_manager::auth::LoginResult::Admin;
            let (ok, message) = if !is_admin {
                (false, "Admin required".to_string())
            } else {
                match lqos_config::load_config() {
                    Err(_) => (false, "Unable to load config".to_string()),
                    Ok(config) => {
                        let path = crate::bridge_broker::maintenance_control_path(&config);
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_secs())
                            .unwrap_or(0);
                        let control =
                            crate::bridge_broker::maintenance::MaintenanceControl {
                                apply_now,
                                break_glass_until_unix: break_glass_minutes
                                    .map(|mins| now.saturating_add(mins.saturating_mul(60))),
                                requested_by: Some(format!("{:?}", request_state.login)),
                                requested_at_unix: Some(now),
                            };
                        let json = serde_json::to_string_pretty(&control).unwrap_or_default();
                        match std::fs::write(&path, json) {
                            Ok(()) => (
                                true,
                                "maintenance override recorded (the broker applies it next tick)"
                                    .to_string(),
                            ),
                            Err(err) => (false, format!("write failed: {err}")),
                        }
                    }
                }
            };
            let response = WsResponse::BridgeMaintenanceOverride { ok, message };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::GetCircuitSpeedOverride { circuit_id } => {
            let response =
                match circuit_override::get_circuit_speed_override_data(
                    *request_state.login,
                    circuit_id.clone(),
                ) {
                    Ok(data) => WsResponse::GetCircuitSpeedOverrideResult {
                        circuit_id,
                        data,
                    },
                    Err(_) => WsResponse::Error {
                        message: "Unable to read the circuit override".to_string(),
                    },
                };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::SetCircuitSpeedOverride { circuit_id, speeds } => {
            let suspended = speeds
                .as_ref()
                .is_some_and(|speeds| speeds.is_suspend_floor());
            let response =
                match circuit_override::set_circuit_speed_override_data(
                    *request_state.login,
                    circuit_id.clone(),
                    speeds,
                ) {
                    Ok(changed) => {
                        // F-NA: mint the post-write generation ONLY for a
                        // real write — a no-op never publishes, and a mint
                        // is wasted (and wrong) for it. A mint failure with
                        // changed=true surfaces as generation=None; the UI
                        // then runs to the honest watchdog rather than
                        // guessing a correlation key.
                        let generation = if changed {
                            match lqos_config::load_config().as_ref() {
                                Ok(config) => {
                                    lqos_topology::mint_next_shaping_generation(config)
                                        .ok()
                                        .flatten()
                                }
                                Err(_) => None,
                            }
                        } else {
                            None
                        };
                        WsResponse::SetCircuitSpeedOverrideResult {
                            ok: true,
                            changed,
                            message: if changed { "Ok".to_string() } else { "Already in this state".to_string() },
                            suspended,
                            generation,
                        }
                    }
                    Err(message) => WsResponse::SetCircuitSpeedOverrideResult {
                        ok: false,
                        changed: false,
                        message,
                        suspended: false,
                        generation: None,
                    },
                };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::SchedulerDetails => {
            let response = WsResponse::SchedulerDetails {
                data: scheduler::scheduler_details_data(),
            };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::DeviceCount => {
            let response = WsResponse::DeviceCount {
                data: device_counts::device_count(),
            };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::DevicesAll => {
            let response = WsResponse::DevicesAll {
                data: shaped_device_api::all_shaped_devices_data(),
            };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::ShapedDevicesPage { query } => {
            let response = WsResponse::ShapedDevicesPage {
                data: shaped_devices_page::shaped_devices_page(query),
            };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::EthernetCapsPage { query } => {
            let response = WsResponse::EthernetCapsPage {
                data: ethernet_caps::ethernet_caps_page(query),
            };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::ExecutiveHeatmapPage { query } => {
            let response = WsResponse::ExecutiveHeatmapPage {
                data: executive::executive_heatmap_page(query),
            };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::ExecutiveLeaderboardPage { query } => {
            let response = WsResponse::ExecutiveLeaderboardPage {
                data: executive::executive_leaderboard_page(query),
            };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::NetworkTree => {
            let response = WsResponse::NetworkTree {
                data: network_tree::network_tree_data(),
            };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::NetworkTreeLite => {
            let response = WsResponse::NetworkTreeLite {
                data: network_tree_lite::network_tree_lite_data(),
            };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::FlowMap => {
            let response = WsResponse::FlowMap {
                data: flow_map::flow_map_data(),
            };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::CircuitById { id } => {
            let (ok, data) = match circuit::circuit_by_id_data(&id) {
                Some(data) => (true, Some(data)),
                None => (false, None),
            };
            let response = WsResponse::CircuitByIdResult { id, data, ok };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::CircuitDevices { circuit } => {
            let devices =
                circuit_devices_snapshot(&circuit, request_state.private_state.bus_tx()).await;
            let response = circuit_devices_result(circuit, devices);
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::CircuitFlowSankey { circuit } => {
            let response = WsResponse::CircuitFlowSankeyResult {
                circuit_id: circuit.clone(),
                flows: circuit_flow_sankey_result(&circuit),
            };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::CircuitTopAsns { query } => {
            let response = WsResponse::CircuitTopAsnsResult {
                circuit_id: query.circuit.clone(),
                data: circuit_top_asns_result(&query),
            };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::CircuitTrafficFlowsPage { query } => {
            let response = WsResponse::CircuitTrafficFlowsPageResult {
                circuit_id: query.circuit.clone(),
                data: circuit_traffic_flows_result(&query),
            };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::SetCircuitRttExcluded {
            circuit_id,
            excluded,
        } => {
            if *request_state.login != crate::node_manager::auth::LoginResult::Admin {
                let response = WsResponse::SetCircuitRttExcludedResult {
                    ok: false,
                    message: "Unauthorized".to_string(),
                    circuit_id,
                    excluded,
                };
                if send_ws_response(&tx, response).await {
                    return true;
                }
            } else {
                let (ok, message) =
                    match crate::rtt_exclusions::set_excluded_circuit_id(&circuit_id, excluded) {
                        Ok(_) => (true, "Ok".to_string()),
                        Err(e) => (false, format!("{e:?}")),
                    };
                let response = WsResponse::SetCircuitRttExcludedResult {
                    ok,
                    message,
                    circuit_id,
                    excluded,
                };
                if send_ws_response(&tx, response).await {
                    return true;
                }
            }
        }
        WsRequest::SetCircuitAcmOverride {
            circuit_id,
            enabled,
        } => {
            let global_enabled = lqos_config::load_config()
                .map(|c| c.tuning.virtual_lanes_enabled)
                .unwrap_or_else(|_| {
                    crate::bridge_analytics::acm_v2_snapshot()
                        .as_ref()
                        .as_ref()
                        .is_some_and(|s| s.enabled)
                });
            if *request_state.login != crate::node_manager::auth::LoginResult::Admin {
                let current_override = crate::acm_overrides::override_for_circuit(&circuit_id);
                let response = WsResponse::SetCircuitAcmOverrideResult {
                    ok: false,
                    message: "Unauthorized".to_string(),
                    circuit_id,
                    acm_override: current_override,
                    acm_effective_enabled: current_override.unwrap_or(global_enabled),
                };
                if send_ws_response(&tx, response).await {
                    return true;
                }
            } else {
                // Persist explicit Some(false) (Exclude) and Some(true) (Enable)
                // overrides regardless of the current global default so operators
                // can pre-exclude commercial NAT / DIA circuits before turning
                // Virtual Lanes on fleet-wide. Clear only on explicit None
                // ("Reset to Default").
                let persisted = resolve_acm_override_write(enabled);
                let (ok, message) =
                    match crate::acm_overrides::set_circuit_acm_override(&circuit_id, persisted) {
                        Ok(_) => (true, "Ok".to_string()),
                        Err(e) => (false, format!("{e:?}")),
                    };
                let current_override = crate::acm_overrides::override_for_circuit(&circuit_id);
                let response = WsResponse::SetCircuitAcmOverrideResult {
                    ok,
                    message,
                    circuit_id,
                    acm_override: current_override,
                    acm_effective_enabled: current_override.unwrap_or(global_enabled),
                };
                if send_ws_response(&tx, response).await {
                    return true;
                }
            }
        }
        WsRequest::VirtualLanesHistory { window_mins } => {
            let points = crate::bridge_analytics::virtual_lanes_history(window_mins);
            let response = WsResponse::VirtualLanesHistory {
                data: messages::VirtualLanesHistoryData {
                    window_mins: window_mins.clamp(1, 1_440),
                    points,
                },
            };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::VirtualLanesOverrides => {
            let global_default_enabled = lqos_config::load_config()
                .map(|c| c.tuning.virtual_lanes_enabled)
                .unwrap_or(false);
            let load_failed = crate::acm_overrides::is_load_failed();
            let raw_overrides = crate::acm_overrides::all_overrides();

            let mut circuit_meta: std::collections::HashMap<String, (String, String)> =
                std::collections::HashMap::new();
            for dev in lqos_network_devices::shaped_devices_catalog().iter_devices() {
                circuit_meta
                    .entry(dev.circuit_id.clone())
                    .or_insert_with(|| (dev.circuit_name.clone(), dev.parent_node.clone()));
            }
            for dyn_c in lqos_network_devices::dynamic_circuits_snapshot().iter() {
                circuit_meta
                    .entry(dyn_c.shaped.circuit_id.clone())
                    .or_insert_with(|| {
                        (
                            dyn_c.shaped.circuit_name.clone(),
                            dyn_c.shaped.parent_node.clone(),
                        )
                    });
            }

            let overrides = raw_overrides
                .iter()
                .map(|(circuit_id, &enabled)| {
                    let (circuit_name, parent_node) = circuit_meta
                        .get(circuit_id)
                        .cloned()
                        .unwrap_or_else(|| (circuit_id.clone(), String::new()));
                    messages::VirtualLaneOverrideRow {
                        circuit_id: circuit_id.clone(),
                        circuit_name,
                        parent_node,
                        enabled,
                    }
                })
                .collect();

            let response = WsResponse::VirtualLanesOverrides {
                data: messages::VirtualLanesOverridesData {
                    global_default_enabled,
                    load_failed,
                    overrides,
                },
            };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::SetVirtualLanesDefault { enabled } => {
            let result = config::set_virtual_lanes_default(*request_state.login, enabled).await;
            let (ok, message, effective_enabled) = match result {
                Ok(v) => (true, "Ok".to_string(), v),
                Err(message) => {
                    let current = lqos_config::load_config()
                        .map(|c| c.tuning.virtual_lanes_enabled)
                        .unwrap_or(false);
                    (false, message, current)
                }
            };
            let response = WsResponse::SetVirtualLanesDefaultResult {
                ok,
                message,
                enabled: effective_enabled,
            };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::ImpactHistory { window_mins } => {
            let points = crate::bridge_analytics::impact_history(window_mins);
            let response = WsResponse::ImpactHistory {
                data: messages::ImpactHistoryData {
                    window_mins: window_mins.clamp(1, 1_440),
                    points,
                },
            };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::RequestAnalysis { ip } => {
            let response = WsResponse::RequestAnalysisResult {
                data: packet_analysis::request_analysis_data(&ip, *request_state.login),
            };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::AsnList => {
            let response = WsResponse::AsnList {
                data: flow_explorer::asn_list_data(),
            };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::CountryList => {
            let response = WsResponse::CountryList {
                data: flow_explorer::country_list_data(),
            };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::ProtocolList => {
            let response = WsResponse::ProtocolList {
                data: flow_explorer::protocol_list_data(),
            };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::AsnFlowTimeline { asn } => {
            let response = flow_explorer::flow_timeline_data(asn).map(|data| {
                WsResponse::AsnFlowTimeline {
                    asn,
                    data,
                    buckets: flow_explorer::asn_timeline_buckets(asn),
                }
            });
            if send_flow_timeline_response(&tx, "ASN", response).await {
                return true;
            }
        }
        WsRequest::CountryFlowTimeline { iso_code } => {
            let response = flow_explorer::country_timeline_data(&iso_code).map(|data| {
                WsResponse::CountryFlowTimeline {
                    iso_code: iso_code.clone(),
                    data,
                    buckets: flow_explorer::country_timeline_buckets(&iso_code),
                }
            });
            if send_flow_timeline_response(&tx, "country", response).await {
                return true;
            }
        }
        WsRequest::ProtocolFlowTimeline { protocol } => {
            let response = flow_explorer::protocol_timeline_data(&protocol).map(|data| {
                WsResponse::ProtocolFlowTimeline {
                    protocol: protocol.clone(),
                    data,
                    buckets: flow_explorer::protocol_timeline_buckets(
                        &protocol.replace("_", "/"),
                    ),
                }
            });
            if send_flow_timeline_response(&tx, "protocol", response).await {
                return true;
            }
        }
        WsRequest::GlobalWarnings => {
            let data = warnings::global_warnings_data().await;
            let response = WsResponse::GlobalWarnings { data };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::UrgentStatus { request_id } => {
            let response = WsResponse::UrgentStatus {
                data: urgent::urgent_status_data(),
                request_id,
            };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::UrgentList { request_id } => {
            let response = WsResponse::UrgentList {
                data: urgent::urgent_list_data(),
                request_id,
            };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::UrgentClear { id, request_id } => {
            let ok = urgent::urgent_clear_id(id);
            let response = WsResponse::UrgentClearResult { ok, request_id };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::UrgentClearAll { request_id } => {
            urgent::urgent_clear_all_data();
            let response = WsResponse::UrgentClearAllResult {
                ok: true,
                request_id,
            };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::UnknownIps => {
            let response = WsResponse::UnknownIps {
                data: unknown_ips::get_unknown_ips(),
            };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::UnknownIpsClear => {
            let response = WsResponse::UnknownIpsCleared {
                data: unknown_ips::clear_unknown_ips_data(),
            };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::UnknownIpsCsv => {
            let response = WsResponse::UnknownIpsCsv {
                csv: unknown_ips::unknown_ips_csv_data(),
            };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::SupportTicketList => match lts::support_ticket_gate().await {
            Err(StatusCode::FORBIDDEN) => {
                if send_ws_response(
                    &tx,
                    WsResponse::Error {
                        message: "Support tickets require an entitled license.".to_string(),
                    },
                )
                .await
                {
                    return true;
                }
            }
            Err(StatusCode::SERVICE_UNAVAILABLE) => {
                if send_ws_response(
                    &tx,
                    WsResponse::Error {
                        message: "license valid, control service unavailable".to_string(),
                    },
                )
                .await
                {
                    return true;
                }
            }
            _ => {
                let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                let control_tx = request_state.private_state.control_tx();
                if !send_control_command(
                    &control_tx,
                    ControlChannelCommand::SupportTicketList {
                        responder: reply_tx,
                    },
                )
                .await
                {
                    if send_ws_response(
                        &tx,
                        WsResponse::Error {
                            message: "license valid, control service unavailable".to_string(),
                        },
                    )
                    .await
                    {
                        return true;
                    }
                } else {
                    let result =
                        tokio::time::timeout(std::time::Duration::from_secs(30), reply_rx).await;
                    match result {
                        Ok(Ok(Ok(tickets))) => {
                            if send_ws_response(
                                &tx,
                                WsResponse::SupportTicketListResult { tickets },
                            )
                            .await
                            {
                                return true;
                            }
                        }
                        _ => {
                            if send_ws_response(
                                &tx,
                                WsResponse::Error {
                                    message: "Support ticket list request failed".to_string(),
                                },
                            )
                            .await
                            {
                                return true;
                            }
                        }
                    }
                }
            }
        },
        WsRequest::SupportTicketGet { ticket_id } => match lts::support_ticket_gate().await {
            Err(StatusCode::FORBIDDEN) => {
                if send_ws_response(
                    &tx,
                    WsResponse::Error {
                        message: "Support tickets require an entitled license.".to_string(),
                    },
                )
                .await
                {
                    return true;
                }
            }
            Err(StatusCode::SERVICE_UNAVAILABLE) => {
                if send_ws_response(
                    &tx,
                    WsResponse::Error {
                        message: "license valid, control service unavailable".to_string(),
                    },
                )
                .await
                {
                    return true;
                }
            }
            _ => {
                let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                let control_tx = request_state.private_state.control_tx();
                if !send_control_command(
                    &control_tx,
                    ControlChannelCommand::SupportTicketGet {
                        ticket_id,
                        responder: reply_tx,
                    },
                )
                .await
                {
                    if send_ws_response(
                        &tx,
                        WsResponse::Error {
                            message: "license valid, control service unavailable".to_string(),
                        },
                    )
                    .await
                    {
                        return true;
                    }
                } else {
                    let result =
                        tokio::time::timeout(std::time::Duration::from_secs(30), reply_rx).await;
                    match result {
                        Ok(Ok(Ok(ticket))) => {
                            if send_ws_response(&tx, WsResponse::SupportTicketGetResult { ticket })
                                .await
                            {
                                return true;
                            }
                        }
                        _ => {
                            if send_ws_response(
                                &tx,
                                WsResponse::Error {
                                    message: "Support ticket request failed".to_string(),
                                },
                            )
                            .await
                            {
                                return true;
                            }
                        }
                    }
                }
            }
        },
        WsRequest::SupportTicketCreate {
            subject,
            priority,
            body,
            commentor,
        } => {
            if *request_state.login != LoginResult::Admin {
                if send_ws_response(
                    &tx,
                    WsResponse::Error {
                        message: "Unauthorized".to_string(),
                    },
                )
                .await
                {
                    return true;
                }
            } else if let Err(status) = lts::support_ticket_gate().await {
                let message = match status {
                    StatusCode::FORBIDDEN => "Support tickets require an entitled license.",
                    StatusCode::SERVICE_UNAVAILABLE => "license valid, control service unavailable",
                    _ => "Support tickets unavailable",
                };
                if send_ws_response(
                    &tx,
                    WsResponse::Error {
                        message: message.to_string(),
                    },
                )
                .await
                {
                    return true;
                }
            } else {
                let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                let control_tx = request_state.private_state.control_tx();
                if !send_control_command(
                    &control_tx,
                    ControlChannelCommand::SupportTicketCreate {
                        subject,
                        priority,
                        body,
                        commentor,
                        responder: reply_tx,
                    },
                )
                .await
                {
                    if send_ws_response(
                        &tx,
                        WsResponse::Error {
                            message: "license valid, control service unavailable".to_string(),
                        },
                    )
                    .await
                    {
                        return true;
                    }
                } else {
                    let result =
                        tokio::time::timeout(std::time::Duration::from_secs(30), reply_rx).await;
                    match result {
                        Ok(Ok(Ok(ticket))) => {
                            if send_ws_response(
                                &tx,
                                WsResponse::SupportTicketCreateResult { ticket },
                            )
                            .await
                            {
                                return true;
                            }
                        }
                        _ => {
                            if send_ws_response(
                                &tx,
                                WsResponse::Error {
                                    message: "Support ticket creation failed".to_string(),
                                },
                            )
                            .await
                            {
                                return true;
                            }
                        }
                    }
                }
            }
        }
        WsRequest::SupportTicketAddComment {
            ticket_id,
            commentor,
            body,
        } => {
            if *request_state.login != LoginResult::Admin {
                if send_ws_response(
                    &tx,
                    WsResponse::Error {
                        message: "Unauthorized".to_string(),
                    },
                )
                .await
                {
                    return true;
                }
            } else if let Err(status) = lts::support_ticket_gate().await {
                let message = match status {
                    StatusCode::FORBIDDEN => "Support tickets require an entitled license.",
                    StatusCode::SERVICE_UNAVAILABLE => "license valid, control service unavailable",
                    _ => "Support tickets unavailable",
                };
                if send_ws_response(
                    &tx,
                    WsResponse::Error {
                        message: message.to_string(),
                    },
                )
                .await
                {
                    return true;
                }
            } else {
                let date = lqos_utils::unix_time::unix_now()
                    .ok()
                    .map(|t| t as i64)
                    .unwrap_or(0);
                let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                let control_tx = request_state.private_state.control_tx();
                if !send_control_command(
                    &control_tx,
                    ControlChannelCommand::SupportTicketAddComment {
                        ticket_id,
                        commentor,
                        body,
                        date,
                        responder: reply_tx,
                    },
                )
                .await
                {
                    if send_ws_response(
                        &tx,
                        WsResponse::Error {
                            message: "license valid, control service unavailable".to_string(),
                        },
                    )
                    .await
                    {
                        return true;
                    }
                } else {
                    let result =
                        tokio::time::timeout(std::time::Duration::from_secs(30), reply_rx).await;
                    match result {
                        Ok(Ok(Ok(()))) => {
                            if send_ws_response(
                                &tx,
                                WsResponse::SupportTicketAddCommentResult { ok: true },
                            )
                            .await
                            {
                                return true;
                            }
                        }
                        _ => {
                            if send_ws_response(
                                &tx,
                                WsResponse::SupportTicketAddCommentResult { ok: false },
                            )
                            .await
                            {
                                return true;
                            }
                        }
                    }
                }
            }
        }
        WsRequest::Search { term } => {
            let results = search::search_results(search::SearchRequest { term: term.clone() });
            let response = WsResponse::SearchResults { term, results };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::ReloadLibreQoS => {
            let message = reload_libreqos::reload_libreqos_with_login(*request_state.login).await;
            let response = WsResponse::ReloadResult { message };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::LtsTrialConfig => match lts::lts_trial_config_data(*request_state.login) {
            Ok(data) => {
                let response = WsResponse::LtsTrialConfigResult { data };
                if send_ws_response(&tx, response).await {
                    return true;
                }
            }
            Err(StatusCode::FORBIDDEN) => {
                let response = WsResponse::Error {
                    message: "Unauthorized".to_string(),
                };
                if send_ws_response(&tx, response).await {
                    return true;
                }
            }
            Err(_) => {
                let response = WsResponse::Error {
                    message: "Unable to load LTS config".to_string(),
                };
                if send_ws_response(&tx, response).await {
                    return true;
                }
            }
        },
        WsRequest::CircuitCount => {
            let response = WsResponse::CircuitCountResult {
                data: circuit_count::circuit_count_data(),
            };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::LtsCapabilities => match lts::lts_capabilities_data(*request_state.login) {
            Ok(data) => {
                let response = WsResponse::LtsCapabilitiesResult { data };
                if send_ws_response(&tx, response).await {
                    return true;
                }
            }
            Err(StatusCode::FORBIDDEN) => {
                let response = WsResponse::Error {
                    message: "Unauthorized".to_string(),
                };
                if send_ws_response(&tx, response).await {
                    return true;
                }
            }
            Err(_) => {
                let response = WsResponse::Error {
                    message: "Unable to load license status".to_string(),
                };
                if send_ws_response(&tx, response).await {
                    return true;
                }
            }
        },
        WsRequest::LtsRetryLicenseCheck => {
            match lts::retry_license_check_data(*request_state.login) {
                Ok(data) => {
                    let response = WsResponse::LtsCapabilitiesResult { data };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(StatusCode::FORBIDDEN) => {
                    let response = WsResponse::Error {
                        message: "Unauthorized".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(_) => {
                    let response = WsResponse::Error {
                        message: "Unable to retry license check".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
            }
        }
        WsRequest::LtsStartSignup => {
            let result = lts::lts_trial_start_signup_data().await;
            match result {
                Ok(claim_id) => {
                    lts::spawn_signup_poll_loop(claim_id.clone());
                    let response = WsResponse::LtsStartSignupResult { claim_id };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(StatusCode::FORBIDDEN) => {
                    let response = WsResponse::Error {
                        message: "Unauthorized".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(_) => {
                    let response = WsResponse::Error {
                        message: "Unable to start the Insight signup session.".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
            }
        }
        WsRequest::LtsSignUp { license_key } => {
            let result = lts::lts_trial_signup_data(license_key).await;
            let (ok, message) = match result {
                Ok(()) => (true, "Ok".to_string()),
                Err(StatusCode::INTERNAL_SERVER_ERROR) => {
                    (false, "Invalid license key".to_string())
                }
                Err(StatusCode::FORBIDDEN) => (false, "Unauthorized".to_string()),
                Err(_) => (false, "Error".to_string()),
            };
            let response = WsResponse::LtsSignUpResult { ok, message };
            let close_connection = send_ws_response(&tx, response).await;
            maybe_schedule_lts_signup_shutdown(ok, close_connection, || {
                tokio::spawn(async {
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    if let Err(err) = crate::program_control::request_graceful_shutdown(
                        "Insight signup completed",
                    ) {
                        tracing::error!("Unable to request graceful lqosd restart: {err}");
                    }
                });
            });
            if close_connection {
                return true;
            }
        }
        WsRequest::LtsShaperStatus => match lts::shaper_status_data().await {
            Ok(data) => {
                let response = WsResponse::LtsShaperStatus { data };
                if send_ws_response(&tx, response).await {
                    return true;
                }
            }
            Err(StatusCode::FORBIDDEN) => {
                let response = WsResponse::Error {
                    message: "This page requires an entitled license.".to_string(),
                };
                if send_ws_response(&tx, response).await {
                    return true;
                }
            }
            Err(_) => {
                let response = WsResponse::Error {
                    message: "Unable to load shaper status".to_string(),
                };
                if send_ws_response(&tx, response).await {
                    return true;
                }
            }
        },
        WsRequest::LtsThroughput { seconds } => {
            match lts::throughput_period_data(request_state.shaper_query.clone(), seconds).await {
                Ok(data) => {
                    let response = WsResponse::LtsThroughput { seconds, data };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(StatusCode::FORBIDDEN) => {
                    let response = WsResponse::Error {
                        message: "This page requires an entitled license.".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(_) => {
                    let response = WsResponse::Error {
                        message: "Unable to load throughput".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
            }
        }
        WsRequest::LtsPackets { seconds } => {
            match lts::packets_period_data(request_state.shaper_query.clone(), seconds).await {
                Ok(data) => {
                    let response = WsResponse::LtsPackets { seconds, data };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(StatusCode::FORBIDDEN) => {
                    let response = WsResponse::Error {
                        message: "This page requires an entitled license.".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(_) => {
                    let response = WsResponse::Error {
                        message: "Unable to load packets".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
            }
        }
        WsRequest::LtsPercentShaped { seconds } => {
            match lts::percent_shaped_period_data(request_state.shaper_query.clone(), seconds).await
            {
                Ok(data) => {
                    let response = WsResponse::LtsPercentShaped { seconds, data };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(StatusCode::FORBIDDEN) => {
                    let response = WsResponse::Error {
                        message: "This page requires an entitled license.".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(_) => {
                    let response = WsResponse::Error {
                        message: "Unable to load percent shaped".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
            }
        }
        WsRequest::LtsFlows { seconds } => {
            match lts::percent_flows_period_data(request_state.shaper_query.clone(), seconds).await
            {
                Ok(data) => {
                    let response = WsResponse::LtsFlows { seconds, data };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(StatusCode::FORBIDDEN) => {
                    let response = WsResponse::Error {
                        message: "This page requires an entitled license.".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(_) => {
                    let response = WsResponse::Error {
                        message: "Unable to load flows".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
            }
        }
        WsRequest::LtsCake { seconds } => {
            match lts::cake_period_data(request_state.shaper_query.clone(), seconds).await {
                Ok(data) => {
                    let response = WsResponse::LtsCake { seconds, data };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(StatusCode::FORBIDDEN) => {
                    let response = WsResponse::Error {
                        message: "This page requires an entitled license.".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(_) => {
                    let response = WsResponse::Error {
                        message: "Unable to load cake stats".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
            }
        }
        WsRequest::LtsRttHisto { seconds } => {
            match lts::rtt_histo_period_data(request_state.shaper_query.clone(), seconds).await {
                Ok(data) => {
                    let response = WsResponse::LtsRttHisto { seconds, data };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(StatusCode::FORBIDDEN) => {
                    let response = WsResponse::Error {
                        message: "This page requires an entitled license.".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(_) => {
                    let response = WsResponse::Error {
                        message: "Unable to load RTT histogram".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
            }
        }
        WsRequest::LtsTop10Downloaders { seconds } => {
            match lts::top10_downloaders_period_data(request_state.shaper_query.clone(), seconds)
                .await
            {
                Ok(data) => {
                    let response = WsResponse::LtsTop10Downloaders { seconds, data };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(StatusCode::FORBIDDEN) => {
                    let response = WsResponse::Error {
                        message: "This page requires an entitled license.".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(_) => {
                    let response = WsResponse::Error {
                        message: "Unable to load top downloaders".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
            }
        }
        WsRequest::LtsWorst10Rtt { seconds } => {
            match lts::worst10_rtt_period_data(request_state.shaper_query.clone(), seconds).await {
                Ok(data) => {
                    let response = WsResponse::LtsWorst10Rtt { seconds, data };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(StatusCode::FORBIDDEN) => {
                    let response = WsResponse::Error {
                        message: "This page requires an entitled license.".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(_) => {
                    let response = WsResponse::Error {
                        message: "Unable to load worst RTT".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
            }
        }
        WsRequest::LtsWorst10Rxmit { seconds } => {
            match lts::worst10_rxmit_period_data(request_state.shaper_query.clone(), seconds).await
            {
                Ok(data) => {
                    let response = WsResponse::LtsWorst10Rxmit { seconds, data };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(StatusCode::FORBIDDEN) => {
                    let response = WsResponse::Error {
                        message: "This page requires an entitled license.".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(_) => {
                    let response = WsResponse::Error {
                        message: "Unable to load worst retransmits".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
            }
        }
        WsRequest::LtsTopFlows { seconds } => {
            match lts::top10_flows_period_data(request_state.shaper_query.clone(), seconds).await {
                Ok(data) => {
                    let response = WsResponse::LtsTopFlows { seconds, data };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(StatusCode::FORBIDDEN) => {
                    let response = WsResponse::Error {
                        message: "This page requires an entitled license.".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(_) => {
                    let response = WsResponse::Error {
                        message: "Unable to load top flows".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
            }
        }
        WsRequest::LtsRecentMedian => {
            match lts::recent_medians_data(request_state.shaper_query.clone()).await {
                Ok(data) => {
                    let response = WsResponse::LtsRecentMedian { data };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(StatusCode::FORBIDDEN) => {
                    let response = WsResponse::Error {
                        message: "This page requires an entitled license.".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(_) => {
                    let response = WsResponse::Error {
                        message: "Unable to load medians".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
            }
        }
        WsRequest::AdminCheck => {
            let response = WsResponse::AdminCheck {
                ok: config::admin_check_data(*request_state.login),
            };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::GetConfig => match config::get_config_data(*request_state.login) {
            Ok(data) => {
                let response = WsResponse::GetConfig { data };
                if send_ws_response(&tx, response).await {
                    return true;
                }
            }
            Err(StatusCode::FORBIDDEN) => {
                let response = WsResponse::Error {
                    message: "Unauthorized".to_string(),
                };
                if send_ws_response(&tx, response).await {
                    return true;
                }
            }
            Err(_) => {
                let response = WsResponse::Error {
                    message: "Unable to load config".to_string(),
                };
                if send_ws_response(&tx, response).await {
                    return true;
                }
            }
        },
        WsRequest::QooProfiles => {
            if *request_state.login != crate::node_manager::auth::LoginResult::Admin {
                let response = WsResponse::Error {
                    message: "Unauthorized".to_string(),
                };
                if send_ws_response(&tx, response).await {
                    return true;
                }
            } else {
                match lqos_config::load_qoo_profiles_file() {
                    Ok(file) => {
                        let response = WsResponse::QooProfiles {
                            data: crate::node_manager::ws::messages::QooProfilesSummary {
                                default_profile_id: file.default_profile_id.clone(),
                                profiles: file
                                    .profiles
                                    .iter()
                                    .map(|p| lqos_config::QooProfileInfo {
                                        id: p.id.clone(),
                                        name: p.name.clone(),
                                        description: p.description.clone(),
                                    })
                                    .collect(),
                            },
                        };
                        if send_ws_response(&tx, response).await {
                            return true;
                        }
                    }
                    Err(_) => {
                        let response = WsResponse::Error {
                            message: "Unable to load QoO profiles".to_string(),
                        };
                        if send_ws_response(&tx, response).await {
                            return true;
                        }
                    }
                }
            }
        }
        WsRequest::UpdateConfig {
            config: cfg,
            clear_secrets,
        } => {
            let result =
                config::update_lqosd_config_data(*request_state.login, cfg, clear_secrets).await;
            let (ok, message) = match result {
                Ok(()) => (true, "Ok".to_string()),
                Err(message) => (false, message),
            };
            let response = WsResponse::UpdateConfigResult { ok, message };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::CreateLocalApiKey { name } => {
            let response = match local_api_keys::create(*request_state.login, name).await {
                Ok(key) => WsResponse::CreateLocalApiKeyResult {
                    ok: true,
                    message: "API key created".to_string(),
                    key: Some(key),
                },
                Err(message) => WsResponse::CreateLocalApiKeyResult {
                    ok: false,
                    message,
                    key: None,
                },
            };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::RevokeLocalApiKey { id } => {
            let result = local_api_keys::revoke(*request_state.login, id).await;
            let (ok, message) = match result {
                Ok(()) => (true, "API key revoked".to_string()),
                Err(message) => (false, message),
            };
            if send_ws_response(&tx, WsResponse::RevokeLocalApiKeyResult { ok, message }).await {
                return true;
            }
        }
        WsRequest::RemoveLegacyLocalApiKey => {
            let result = local_api_keys::remove_legacy(*request_state.login).await;
            let (ok, message) = match result {
                Ok(()) => (true, "Legacy local API key removed".to_string()),
                Err(message) => (false, message),
            };
            if send_ws_response(
                &tx,
                WsResponse::RemoveLegacyLocalApiKeyResult { ok, message },
            )
            .await
            {
                return true;
            }
        }
        WsRequest::UpdateNetworkJsonOnly { network_json } => {
            let result = config::update_network_json_only_data(*request_state.login, network_json);
            let (ok, message) = match result {
                Ok(()) => (true, "Ok".to_string()),
                Err(message) => (false, message),
            };
            let response = WsResponse::UpdateNetworkJsonOnlyResult { ok, message };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::UpdateNetworkAndDevices {
            network_json,
            shaped_devices,
        } => {
            let result = config::update_network_and_devices_data(
                *request_state.login,
                network_json,
                shaped_devices,
            );
            let (ok, message) = match result {
                Ok(()) => (true, "Ok".to_string()),
                Err(message) => (false, message),
            };
            let response = WsResponse::UpdateNetworkAndDevicesResult { ok, message };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::GetNodeRateOverride { query } => {
            match node_rate_overrides::get_node_rate_override_data(*request_state.login, query) {
                Ok(data) => {
                    let response = WsResponse::GetNodeRateOverride { data };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(StatusCode::FORBIDDEN) => {
                    let response = WsResponse::Error {
                        message: "Unauthorized".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(StatusCode::BAD_REQUEST) => {
                    let response = WsResponse::Error {
                        message: "Invalid tree node override request".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(_) => {
                    let response = WsResponse::Error {
                        message: "Unable to load tree node override state".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
            }
        }
        WsRequest::SetNodeRateOverride { update } => {
            let result =
                node_rate_overrides::set_node_rate_override_data(*request_state.login, update);
            match result {
                Ok(data) => {
                    let response = WsResponse::SetNodeRateOverrideResult {
                        ok: true,
                        message: "Override saved".to_string(),
                        data,
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(StatusCode::FORBIDDEN) => {
                    let response = WsResponse::SetNodeRateOverrideResult {
                        ok: false,
                        message: "Unauthorized".to_string(),
                        data: node_rate_overrides::NodeRateOverrideData {
                            writable: false,
                            can_edit: false,
                            disabled_reason: Some(
                                "Only administrators can edit node rate overrides.".to_string(),
                            ),
                            has_override: false,
                            override_node_id: None,
                            override_download_bandwidth_mbps: None,
                            override_upload_bandwidth_mbps: None,
                            legacy_warnings: Vec::new(),
                        },
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(StatusCode::BAD_REQUEST) => {
                    let response = WsResponse::Error {
                        message: "Invalid tree node override payload".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(_) => {
                    let response = WsResponse::SetNodeRateOverrideResult {
                        ok: false,
                        message: "Error saving override".to_string(),
                        data: node_rate_overrides::NodeRateOverrideData {
                            writable: true,
                            can_edit: false,
                            disabled_reason: Some(
                                "Unable to reload tree node override state.".to_string(),
                            ),
                            has_override: false,
                            override_node_id: None,
                            override_download_bandwidth_mbps: None,
                            override_upload_bandwidth_mbps: None,
                            legacy_warnings: Vec::new(),
                        },
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
            }
        }
        WsRequest::ClearNodeRateOverride { query } => {
            let result =
                node_rate_overrides::clear_node_rate_override_data(*request_state.login, query);
            match result {
                Ok(data) => {
                    let response = WsResponse::ClearNodeRateOverrideResult {
                        ok: true,
                        message: "Override cleared".to_string(),
                        data,
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(StatusCode::FORBIDDEN) => {
                    let response = WsResponse::Error {
                        message: "Unauthorized".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(StatusCode::BAD_REQUEST) => {
                    let response = WsResponse::Error {
                        message: "Invalid tree node override payload".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(_) => {
                    let response = WsResponse::Error {
                        message: "Unable to clear tree node override".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
            }
        }
        WsRequest::GetNodeTopologyOverride { query } => {
            match node_topology_overrides::get_node_topology_override_data(
                *request_state.login,
                query,
            ) {
                Ok(data) => {
                    let response = WsResponse::GetNodeTopologyOverride { data };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(StatusCode::FORBIDDEN) => {
                    let response = WsResponse::Error {
                        message: "Unauthorized".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(StatusCode::BAD_REQUEST) => {
                    let response = WsResponse::Error {
                        message: "Invalid topology override request".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(_) => {
                    let response = WsResponse::Error {
                        message: "Unable to load topology override state".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
            }
        }
        WsRequest::GetTopologyManagerState => {
            let login = *request_state.login;
            match run_topology_manager_blocking("get_topology_manager_state", move || {
                topology_manager::get_topology_manager_state(login)
            })
            .await
            {
                Ok(data) => {
                    let response = WsResponse::GetTopologyManagerState { data };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(StatusCode::FORBIDDEN) => {
                    let response = WsResponse::Error {
                        message: "Unauthorized".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(_) => {
                    let response = WsResponse::Error {
                        message: "Unable to load topology manager state".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
            }
        }
        WsRequest::GetTopologyProbesState => {
            match topology_probes::get_topology_probes_state(*request_state.login) {
                Ok(data) => {
                    let response = WsResponse::GetTopologyProbesState { data };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(StatusCode::FORBIDDEN) => {
                    let response = WsResponse::Error {
                        message: "Unauthorized".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(_) => {
                    let response = WsResponse::Error {
                        message: "Unable to load topology probe state".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
            }
        }
        WsRequest::SetTopologyManagerOverride { update } => {
            let login = *request_state.login;
            let result = run_topology_manager_mutation_blocking(
                "set_topology_manager_override",
                move || topology_manager::set_topology_manager_override(login, update),
            )
            .await;
            match result {
                Ok(data) => {
                    let response = WsResponse::SetTopologyManagerOverrideResult {
                        ok: true,
                        message: "Topology move saved".to_string(),
                        data,
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(StatusCode::FORBIDDEN) => {
                    let response = WsResponse::Error {
                        message: "Unauthorized".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(StatusCode::BAD_REQUEST) => {
                    let response = WsResponse::Error {
                        message: "Invalid topology manager update".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(_) => {
                    let response = WsResponse::Error {
                        message: "Unable to save topology move".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
            }
        }
        WsRequest::ClearTopologyManagerOverride { clear } => {
            let login = *request_state.login;
            let result = run_topology_manager_mutation_blocking(
                "clear_topology_manager_override",
                move || topology_manager::clear_topology_manager_override(login, clear),
            )
            .await;
            match result {
                Ok(data) => {
                    let response = WsResponse::ClearTopologyManagerOverrideResult {
                        ok: true,
                        message: "Topology move cleared".to_string(),
                        data,
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(StatusCode::FORBIDDEN) => {
                    let response = WsResponse::Error {
                        message: "Unauthorized".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(StatusCode::BAD_REQUEST) => {
                    let response = WsResponse::Error {
                        message: "Invalid topology manager clear request".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(_) => {
                    let response = WsResponse::Error {
                        message: "Unable to clear topology move".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
            }
        }
        WsRequest::SetTopologyManagerProbePolicy { update } => {
            let login = *request_state.login;
            let result = run_topology_manager_mutation_blocking(
                "set_topology_manager_probe_policy",
                move || topology_manager::set_topology_manager_probe_policy(login, update),
            )
            .await;
            match result {
                Ok(data) => {
                    let response = WsResponse::SetTopologyManagerProbePolicyResult {
                        ok: true,
                        message: "Probe policy updated".to_string(),
                        data,
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(StatusCode::FORBIDDEN) => {
                    let response = WsResponse::Error {
                        message: "Unauthorized".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(StatusCode::BAD_REQUEST) => {
                    let response = WsResponse::Error {
                        message: "Invalid topology manager probe policy update".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(_) => {
                    let response = WsResponse::Error {
                        message: "Unable to update topology manager probe policy".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
            }
        }
        WsRequest::SetTopologyManagerAttachmentRateOverride { update } => {
            let login = *request_state.login;
            let result = run_topology_manager_mutation_blocking(
                "set_topology_manager_attachment_rate_override",
                move || {
                    topology_manager::set_topology_manager_attachment_rate_override(login, update)
                },
            )
            .await;
            match result {
                Ok(data) => {
                    let response = WsResponse::SetTopologyManagerAttachmentRateOverrideResult {
                        ok: true,
                        message: "Attachment rate override saved".to_string(),
                        data,
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(StatusCode::FORBIDDEN) => {
                    let response = WsResponse::Error {
                        message: "Unauthorized".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(StatusCode::BAD_REQUEST) => {
                    let response = WsResponse::Error {
                        message: "Invalid attachment rate override update".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(_) => {
                    let response = WsResponse::Error {
                        message: "Unable to save attachment rate override".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
            }
        }
        WsRequest::ClearTopologyManagerAttachmentRateOverride { clear } => {
            let login = *request_state.login;
            let result = run_topology_manager_mutation_blocking(
                "clear_topology_manager_attachment_rate_override",
                move || {
                    topology_manager::clear_topology_manager_attachment_rate_override(login, clear)
                },
            )
            .await;
            match result {
                Ok(data) => {
                    let response = WsResponse::ClearTopologyManagerAttachmentRateOverrideResult {
                        ok: true,
                        message: "Attachment rate override cleared".to_string(),
                        data,
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(StatusCode::FORBIDDEN) => {
                    let response = WsResponse::Error {
                        message: "Unauthorized".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(StatusCode::BAD_REQUEST) => {
                    let response = WsResponse::Error {
                        message: "Invalid attachment rate override clear request".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(_) => {
                    let response = WsResponse::Error {
                        message: "Unable to clear attachment rate override".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
            }
        }
        WsRequest::SetTopologyManagerManualAttachmentGroup { update } => {
            let login = *request_state.login;
            let result = run_topology_manager_mutation_blocking(
                "set_topology_manager_manual_attachment_group",
                move || {
                    topology_manager::set_topology_manager_manual_attachment_group(login, update)
                },
            )
            .await;
            match result {
                Ok(data) => {
                    let response = WsResponse::SetTopologyManagerManualAttachmentGroupResult {
                        ok: true,
                        message: "Manual attachment group saved".to_string(),
                        data,
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(StatusCode::FORBIDDEN) => {
                    let response = WsResponse::Error {
                        message: "Unauthorized".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(StatusCode::BAD_REQUEST) => {
                    let response = WsResponse::Error {
                        message: "Invalid manual attachment group update".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(_) => {
                    let response = WsResponse::Error {
                        message: "Unable to save manual attachment group".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
            }
        }
        WsRequest::ClearTopologyManagerManualAttachmentGroup { clear } => {
            let login = *request_state.login;
            let result = run_topology_manager_mutation_blocking(
                "clear_topology_manager_manual_attachment_group",
                move || {
                    topology_manager::clear_topology_manager_manual_attachment_group(login, clear)
                },
            )
            .await;
            match result {
                Ok(data) => {
                    let response = WsResponse::ClearTopologyManagerManualAttachmentGroupResult {
                        ok: true,
                        message: "Manual attachment group cleared".to_string(),
                        data,
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(StatusCode::FORBIDDEN) => {
                    let response = WsResponse::Error {
                        message: "Unauthorized".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(StatusCode::BAD_REQUEST) => {
                    let response = WsResponse::Error {
                        message: "Invalid manual attachment group clear request".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(_) => {
                    let response = WsResponse::Error {
                        message: "Unable to clear manual attachment group".to_string(),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
            }
        }
        WsRequest::ListNics => match config::list_nics_data(*request_state.login) {
            Ok(data) => {
                let response = WsResponse::ListNics { data };
                if send_ws_response(&tx, response).await {
                    return true;
                }
            }
            Err(StatusCode::FORBIDDEN) => {
                let response = WsResponse::Error {
                    message: "Unauthorized".to_string(),
                };
                if send_ws_response(&tx, response).await {
                    return true;
                }
            }
            Err(_) => {
                let response = WsResponse::Error {
                    message: "Unable to list NICs".to_string(),
                };
                if send_ws_response(&tx, response).await {
                    return true;
                }
            }
        },
        WsRequest::NetworkJson => {
            let response = WsResponse::NetworkJson {
                data: config::network_json_data(),
            };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::AllShapedDevices => {
            let response = WsResponse::AllShapedDevices {
                data: config::all_shaped_devices_data(),
            };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::GetShapedDevice { device_id } => {
            match config::get_shaped_device_data(*request_state.login, device_id) {
                Ok(device) => {
                    let response = WsResponse::GetShapedDeviceResult {
                        ok: device.is_some(),
                        message: if device.is_some() {
                            "Ok".to_string()
                        } else {
                            "Not found".to_string()
                        },
                        device,
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(StatusCode::FORBIDDEN) => {
                    let response = WsResponse::GetShapedDeviceResult {
                        ok: false,
                        message: "Unauthorized".to_string(),
                        device: None,
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(_) => {
                    let response = WsResponse::GetShapedDeviceResult {
                        ok: false,
                        message: "Error".to_string(),
                        device: None,
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
            }
        }
        WsRequest::CreateShapedDevice { device } => {
            match config::create_shaped_device_data(*request_state.login, device) {
                Ok(device) => {
                    let response = WsResponse::CreateShapedDeviceResult {
                        ok: true,
                        message: "Ok".to_string(),
                        device: Some(device),
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(message) => {
                    let response = WsResponse::CreateShapedDeviceResult {
                        ok: false,
                        message,
                        device: None,
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
            }
        }
        WsRequest::UpdateShapedDevice {
            original_device_id,
            device,
        } => match config::update_shaped_device_data(
            *request_state.login,
            original_device_id,
            device,
        ) {
            Ok(device) => {
                let response = WsResponse::UpdateShapedDeviceResult {
                    ok: true,
                    message: "Ok".to_string(),
                    device: Some(device),
                };
                if send_ws_response(&tx, response).await {
                    return true;
                }
            }
            Err(message) => {
                let response = WsResponse::UpdateShapedDeviceResult {
                    ok: false,
                    message,
                    device: None,
                };
                if send_ws_response(&tx, response).await {
                    return true;
                }
            }
        },
        WsRequest::DeleteShapedDevice { device_id } => {
            let device_id_clone = device_id.clone();
            match config::delete_shaped_device_data(*request_state.login, device_id) {
                Ok(()) => {
                    let response = WsResponse::DeleteShapedDeviceResult {
                        ok: true,
                        message: "Ok".to_string(),
                        device_id: device_id_clone,
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
                Err(message) => {
                    let response = WsResponse::DeleteShapedDeviceResult {
                        ok: false,
                        message,
                        device_id: device_id_clone,
                    };
                    if send_ws_response(&tx, response).await {
                        return true;
                    }
                }
            }
        }
        WsRequest::CircuitDirectoryPage { query } => {
            let response = WsResponse::CircuitDirectoryPage {
                data: directories::circuit_directory_page(query),
            };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::NodeDirectory => {
            let response = WsResponse::NodeDirectory {
                data: directories::node_directory_data(),
            };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::GetUsers => match config::get_users_data(*request_state.login) {
            Ok(data) => {
                let response = WsResponse::GetUsers { data };
                if send_ws_response(&tx, response).await {
                    return true;
                }
            }
            Err(StatusCode::FORBIDDEN) => {
                let response = WsResponse::Error {
                    message: "Unauthorized".to_string(),
                };
                if send_ws_response(&tx, response).await {
                    return true;
                }
            }
            Err(_) => {
                let response = WsResponse::Error {
                    message: "Unable to load users".to_string(),
                };
                if send_ws_response(&tx, response).await {
                    return true;
                }
            }
        },
        WsRequest::AddUser {
            username,
            password,
            role,
        } => {
            let result = config::add_user_data(
                *request_state.login,
                config::UserRequest {
                    username,
                    password,
                    role,
                },
            );
            let (ok, message) = match result {
                Ok(message) => (true, message),
                Err(StatusCode::FORBIDDEN) => (false, "Unauthorized".to_string()),
                Err(StatusCode::BAD_REQUEST) => (false, "Invalid user data".to_string()),
                Err(_) => (false, "Error".to_string()),
            };
            if ok {
                crate::node_manager::auth::refresh_cached_users().await;
            }
            let response = WsResponse::AddUserResult { ok, message };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::UpdateUser {
            username,
            password,
            role,
        } => {
            let result = config::update_user_data(
                *request_state.login,
                config::UserRequest {
                    username,
                    password,
                    role,
                },
            );
            let (ok, message) = match result {
                Ok(message) => (true, message),
                Err(StatusCode::FORBIDDEN) => (false, "Unauthorized".to_string()),
                Err(StatusCode::BAD_REQUEST) => (false, "Invalid user data".to_string()),
                Err(_) => (false, "Error".to_string()),
            };
            if ok {
                crate::node_manager::auth::refresh_cached_users().await;
            }
            let response = WsResponse::UpdateUserResult { ok, message };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::DeleteUser { username } => {
            let result = config::delete_user_data(*request_state.login, username);
            let (ok, message) = match result {
                Ok(message) => (true, message),
                Err(StatusCode::FORBIDDEN) => (false, "Unauthorized".to_string()),
                Err(StatusCode::BAD_REQUEST) => (false, "Invalid user data".to_string()),
                Err(_) => (false, "Error".to_string()),
            };
            if ok {
                crate::node_manager::auth::refresh_cached_users().await;
            }
            let response = WsResponse::DeleteUserResult { ok, message };
            if send_ws_response(&tx, response).await {
                return true;
            }
        }
        WsRequest::HelloReply(_) => {}
    }
    false
}

fn is_benign_close_frame(frame: Option<&axum::extract::ws::CloseFrame>) -> bool {
    frame.is_some_and(|frame| matches!(frame.code, 1000 | 1001))
}

async fn send_ws_response(tx: &Sender<Arc<Vec<u8>>>, response: WsResponse) -> bool {
    let payload = match encode_ws_message(&response) {
        Ok(payload) => payload,
        Err(_) => return true,
    };
    match tx.try_send(payload) {
        Ok(()) => false,
        Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
            warn!("Websocket outbound queue full; closing connection");
            true
        }
        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => true,
    }
}

fn maybe_schedule_lts_signup_shutdown(
    signup_ok: bool,
    close_connection: bool,
    schedule_shutdown: impl FnOnce(),
) {
    if signup_ok && !close_connection {
        schedule_shutdown();
    }
}

async fn send_flow_timeline_response(
    tx: &Sender<Arc<Vec<u8>>>,
    label: &str,
    response: Result<WsResponse, lqos_utils::unix_time::TimeError>,
) -> bool {
    match response {
        Ok(response) => send_ws_response(tx, response).await,
        Err(err) => {
            warn!("Unable to build {label} flow timeline: {err}");
            send_ws_response(
                tx,
                WsResponse::Error {
                    message: format!("Unable to build {label} flow timeline"),
                },
            )
            .await
        }
    }
}

fn decode_ws_request(payload: &[u8]) -> Result<WsRequest, String> {
    let prefix = payload_prefix_hex(payload, 24);
    let hint = payload_hint(payload);
    match serde_cbor::from_slice::<WsRequest>(payload) {
        Ok(request) => Ok(request),
        Err(err) => {
            if let Ok(CborValue::Map(map)) = serde_cbor::from_slice::<CborValue>(payload)
                && map.len() == 1
                && let Some((key, value)) = map.into_iter().next()
                && matches!(value, CborValue::Map(ref inner) if inner.is_empty())
            {
                let mut normalized_map = BTreeMap::new();
                normalized_map.insert(key, CborValue::Null);
                let normalized = CborValue::Map(normalized_map);
                if let Ok(request) = serde_cbor::value::from_value::<WsRequest>(normalized) {
                    return Ok(request);
                }
            }
            Err(format!(
                "{err} (len {}, prefix {prefix}, hint {hint})",
                payload.len()
            ))
        }
    }
}

fn payload_prefix_hex(payload: &[u8], max_len: usize) -> String {
    let mut out = String::new();
    let len = payload.len().min(max_len);
    for (idx, byte) in payload.iter().take(len).enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        out.push_str(&format!("{:02x}", byte));
    }
    out
}

fn payload_hint(payload: &[u8]) -> &'static str {
    let mut idx = 0;
    while idx < payload.len() && payload[idx].is_ascii_whitespace() {
        idx += 1;
    }
    if idx >= payload.len() {
        return "empty";
    }
    match payload[idx] {
        b'{' | b'[' => "looks like JSON",
        b'"' => "looks like quoted text",
        _ => "binary",
    }
}

#[cfg(test)]
mod tests {
    use super::{
        can_write_dashboard_themes, decode_ws_request, maybe_schedule_lts_signup_shutdown,
        run_topology_manager_blocking_with_timeout, run_topology_manager_mutation_blocking,
        websocket_origin_allowed,
    };
    use crate::node_manager::auth::LoginResult;
    use crate::node_manager::local_api::urgent::{UrgentList, UrgentStatus};
    use crate::node_manager::ws::messages::WsRequest;
    use crate::node_manager::ws::messages::{WsResponse, encode_ws_message};
    use crate::node_manager::ws::published_channels::PublishedChannels;
    use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
    use serde_cbor::Value as CborValue;
    use std::collections::BTreeMap;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };
    use std::time::Duration;
    use tokio::sync::Semaphore;

    fn text(value: &str) -> CborValue {
        CborValue::Text(value.to_string())
    }

    fn integer(value: i128) -> CborValue {
        CborValue::Integer(value)
    }

    fn float(value: f64) -> CborValue {
        CborValue::Float(value)
    }

    fn array(items: Vec<CborValue>) -> CborValue {
        CborValue::Array(items)
    }

    fn map(entries: Vec<(&str, CborValue)>) -> CborValue {
        let mut out = BTreeMap::new();
        for (key, value) in entries {
            out.insert(text(key), value);
        }
        CborValue::Map(out)
    }

    fn device_value(ipv4: CborValue, ipv6: CborValue) -> CborValue {
        map(vec![
            ("circuit_id", text("circuit-1")),
            ("circuit_name", text("Circuit 1")),
            ("device_id", text("device-1")),
            ("device_name", text("Device 1")),
            ("parent_node", text("tower-a")),
            ("mac", text("")),
            ("ipv4", ipv4),
            ("ipv6", ipv6),
            ("download_min_mbps", float(100.0)),
            ("upload_min_mbps", float(100.0)),
            ("download_max_mbps", float(200.0)),
            ("upload_max_mbps", float(200.0)),
            ("comment", text("")),
        ])
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn topology_manager_blocking_propagates_status_errors() {
        let result = run_topology_manager_blocking_with_timeout(
            "test_status_error",
            Duration::from_millis(50),
            Arc::new(Semaphore::new(1)),
            || Err(StatusCode::BAD_REQUEST),
        )
        .await;

        assert_eq!(result.unwrap_err(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn topology_manager_blocking_returns_success_data() {
        let result =
            run_topology_manager_blocking_with_timeout(
                "test_success",
                Duration::from_millis(50),
                Arc::new(Semaphore::new(1)),
                || {
                    Ok(crate::node_manager::local_api::topology_manager::TopologyManagerStateData {
                    writable: true,
                    source: "test".to_string(),
                    schema_version: 1,
                    nodes: Vec::new(),
                    global_warnings: Vec::new(),
                })
                },
            )
            .await
            .expect("topology manager state should be returned");

        assert!(result.writable);
        assert_eq!(result.source, "test");
        assert_eq!(result.schema_version, 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn topology_manager_blocking_maps_panics_to_internal_server_error() {
        let result = run_topology_manager_blocking_with_timeout(
            "test_panic",
            Duration::from_millis(50),
            Arc::new(Semaphore::new(1)),
            || panic!("topology manager test panic"),
        )
        .await;

        assert_eq!(result.unwrap_err(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn topology_manager_blocking_times_out_waiting_for_slot() {
        let permits = Arc::new(Semaphore::new(1));
        let held_permit = permits
            .clone()
            .acquire_owned()
            .await
            .expect("test semaphore is open");

        let result = run_topology_manager_blocking_with_timeout(
            "test_timeout",
            Duration::from_millis(5),
            permits,
            || panic!("work should not start without a topology manager slot"),
        )
        .await;

        drop(held_permit);
        assert_eq!(result.unwrap_err(), StatusCode::GATEWAY_TIMEOUT);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn topology_manager_mutations_are_serialized() {
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));

        let first_active = active.clone();
        let first_max = max_active.clone();
        let first = tokio::spawn(async move {
            run_topology_manager_mutation_blocking("test_mutation_one", move || {
                let now_active = first_active.fetch_add(1, Ordering::SeqCst) + 1;
                first_max.fetch_max(now_active, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(20));
                first_active.fetch_sub(1, Ordering::SeqCst);
                Err(StatusCode::BAD_REQUEST)
            })
            .await
        });

        let second_active = active.clone();
        let second_max = max_active.clone();
        let second = tokio::spawn(async move {
            run_topology_manager_mutation_blocking("test_mutation_two", move || {
                let now_active = second_active.fetch_add(1, Ordering::SeqCst) + 1;
                second_max.fetch_max(now_active, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(20));
                second_active.fetch_sub(1, Ordering::SeqCst);
                Err(StatusCode::BAD_REQUEST)
            })
            .await
        });

        assert_eq!(first.await.unwrap().unwrap_err(), StatusCode::BAD_REQUEST);
        assert_eq!(second.await.unwrap().unwrap_err(), StatusCode::BAD_REQUEST);
        assert_eq!(max_active.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn topology_manager_mutation_maps_panics_to_internal_server_error() {
        let result = run_topology_manager_mutation_blocking("test_mutation_panic", || {
            panic!("topology manager mutation test panic");
        })
        .await;

        assert_eq!(result.unwrap_err(), StatusCode::INTERNAL_SERVER_ERROR);

        let recovered = run_topology_manager_mutation_blocking("test_mutation_after_panic", || {
            Err(StatusCode::BAD_REQUEST)
        })
        .await;
        assert_eq!(recovered.unwrap_err(), StatusCode::BAD_REQUEST);
    }

    fn create_shaped_device_payload(device: CborValue) -> Vec<u8> {
        serde_cbor::to_vec(&map(vec![(
            "CreateShapedDevice",
            map(vec![("device", device)]),
        )]))
        .expect("valid create payload")
    }

    #[test]
    fn lts_signup_shutdown_is_scheduled_after_successful_response() {
        let called = Arc::new(AtomicBool::new(false));
        let called_by_scheduler = called.clone();

        maybe_schedule_lts_signup_shutdown(true, false, || {
            called_by_scheduler.store(true, Ordering::SeqCst);
        });

        assert!(called.load(Ordering::SeqCst));
    }

    #[test]
    fn lts_signup_shutdown_is_not_scheduled_when_response_closes_connection() {
        let called = Arc::new(AtomicBool::new(false));
        let called_by_scheduler = called.clone();

        maybe_schedule_lts_signup_shutdown(true, true, || {
            called_by_scheduler.store(true, Ordering::SeqCst);
        });

        assert!(!called.load(Ordering::SeqCst));
    }

    #[test]
    fn lts_signup_shutdown_is_not_scheduled_after_failed_signup() {
        let called = Arc::new(AtomicBool::new(false));
        let called_by_scheduler = called.clone();

        maybe_schedule_lts_signup_shutdown(false, false, || {
            called_by_scheduler.store(true, Ordering::SeqCst);
        });

        assert!(!called.load(Ordering::SeqCst));
    }

    fn update_shaped_device_payload(device: CborValue) -> Vec<u8> {
        serde_cbor::to_vec(&map(vec![(
            "UpdateShapedDevice",
            map(vec![
                ("original_device_id", text("device-1")),
                ("device", device),
            ]),
        )]))
        .expect("valid update payload")
    }

    fn encode_response_value(response: &WsResponse) -> CborValue {
        let payload = encode_ws_message(response).expect("response should encode");
        serde_cbor::from_slice(payload.as_ref()).expect("response should decode as CBOR value")
    }

    fn response_request_id(response: &WsResponse, event_name: &str) -> Option<u64> {
        let CborValue::Map(entries) = encode_response_value(response) else {
            panic!("response should encode as a CBOR map");
        };
        let event_key = text("event");
        let request_id_key = text("request_id");
        assert_eq!(entries.get(&event_key), Some(&text(event_name)));
        match entries.get(&request_id_key) {
            Some(CborValue::Integer(value)) => {
                Some(u64::try_from(*value).expect("request_id is u64"))
            }
            Some(other) => panic!("unexpected request_id value: {other:?}"),
            None => None,
        }
    }

    fn response_has_request_id(response: &WsResponse) -> bool {
        let CborValue::Map(entries) = encode_response_value(response) else {
            panic!("response should encode as a CBOR map");
        };
        entries.contains_key(&text("request_id"))
    }

    fn origin_headers(host: &str, origin: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_str(host).unwrap());
        if let Some(origin) = origin {
            headers.insert(header::ORIGIN, HeaderValue::from_str(origin).unwrap());
        }
        headers
    }

    #[test]
    fn read_only_websocket_users_cannot_write_dashboard_themes() {
        assert!(can_write_dashboard_themes(LoginResult::Admin));
        assert!(!can_write_dashboard_themes(LoginResult::ReadOnly));
        assert!(!can_write_dashboard_themes(LoginResult::Denied));
    }

    #[test]
    fn websocket_origin_allows_same_origin_and_non_browser_clients() {
        assert!(websocket_origin_allowed(&origin_headers(
            "node.example.test:9123",
            Some("https://node.example.test:9123")
        )));
        assert!(websocket_origin_allowed(&origin_headers(
            "node.example.test:9123",
            None
        )));
    }

    #[test]
    fn websocket_origin_rejects_cross_origin_and_invalid_origin() {
        assert!(!websocket_origin_allowed(&origin_headers(
            "node.example.test:9123",
            Some("https://evil.example.test")
        )));
        assert!(!websocket_origin_allowed(&origin_headers(
            "node.example.test:9123",
            Some("null")
        )));

        let mut headers = HeaderMap::new();
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://node.example.test:9123"),
        );
        assert!(!websocket_origin_allowed(&headers));
    }

    #[test]
    fn decodes_urgent_status_with_request_id() {
        let payload = serde_cbor::to_vec(&map(vec![(
            "UrgentStatus",
            map(vec![("request_id", integer(42))]),
        )]))
        .expect("valid urgent status payload");

        let request = decode_ws_request(&payload).expect("urgent status request should decode");
        match request {
            WsRequest::UrgentStatus { request_id } => assert_eq!(request_id, Some(42)),
            other => panic!("unexpected request: {other:?}"),
        }
    }

    #[test]
    fn decodes_urgent_list_without_request_id() {
        let payload = serde_cbor::to_vec(&map(vec![("UrgentList", map(vec![]))]))
            .expect("valid urgent list payload");

        let request = decode_ws_request(&payload).expect("urgent list request should decode");
        match request {
            WsRequest::UrgentList { request_id } => assert_eq!(request_id, None),
            other => panic!("unexpected request: {other:?}"),
        }
    }

    #[test]
    fn decodes_urgent_clear_with_request_id() {
        let payload = serde_cbor::to_vec(&map(vec![(
            "UrgentClear",
            map(vec![("id", integer(7)), ("request_id", integer(42))]),
        )]))
        .expect("valid urgent clear payload");

        let request = decode_ws_request(&payload).expect("urgent clear request should decode");
        match request {
            WsRequest::UrgentClear { id, request_id } => {
                assert_eq!(id, 7);
                assert_eq!(request_id, Some(42));
            }
            other => panic!("unexpected request: {other:?}"),
        }
    }

    #[test]
    fn decodes_urgent_clear_all_without_request_id() {
        let payload = serde_cbor::to_vec(&map(vec![("UrgentClearAll", map(vec![]))]))
            .expect("valid urgent clear all payload");

        let request = decode_ws_request(&payload).expect("urgent clear all request should decode");
        match request {
            WsRequest::UrgentClearAll { request_id } => assert_eq!(request_id, None),
            other => panic!("unexpected request: {other:?}"),
        }
    }

    #[test]
    fn urgent_responses_echo_request_id() {
        assert_eq!(
            response_request_id(
                &WsResponse::UrgentStatus {
                    data: UrgentStatus {
                        has_urgent: true,
                        count: 1,
                    },
                    request_id: Some(42),
                },
                "UrgentStatus",
            ),
            Some(42),
        );
        assert_eq!(
            response_request_id(
                &WsResponse::UrgentList {
                    data: UrgentList { items: Vec::new() },
                    request_id: Some(43),
                },
                "UrgentList",
            ),
            Some(43),
        );
        assert_eq!(
            response_request_id(
                &WsResponse::UrgentClearResult {
                    ok: true,
                    request_id: Some(44),
                },
                "UrgentClearResult",
            ),
            Some(44),
        );
        assert_eq!(
            response_request_id(
                &WsResponse::UrgentClearAllResult {
                    ok: true,
                    request_id: Some(45),
                },
                "UrgentClearAllResult",
            ),
            Some(45),
        );
    }

    #[test]
    fn urgent_responses_omit_missing_request_id() {
        assert!(!response_has_request_id(&WsResponse::UrgentStatus {
            data: UrgentStatus {
                has_urgent: false,
                count: 0,
            },
            request_id: None,
        }));
        assert!(!response_has_request_id(&WsResponse::UrgentList {
            data: UrgentList { items: Vec::new() },
            request_id: None,
        }));
        assert!(!response_has_request_id(&WsResponse::UrgentClearResult {
            ok: true,
            request_id: None,
        }));
        assert!(!response_has_request_id(
            &WsResponse::UrgentClearAllResult {
                ok: true,
                request_id: None,
            }
        ));
    }

    #[test]
    fn decodes_create_shaped_device_with_browser_style_ipv4_bytes() {
        let payload = create_shaped_device_payload(device_value(
            array(vec![array(vec![
                array(vec![integer(192), integer(168), integer(1), integer(2)]),
                integer(32),
            ])]),
            array(vec![]),
        ));

        let request = decode_ws_request(&payload).expect("create request should decode");
        match request {
            WsRequest::CreateShapedDevice { device } => {
                assert_eq!(device.device_id, "device-1");
                assert_eq!(device.ipv4.len(), 1);
                assert_eq!(device.ipv4[0].0.octets(), [192, 168, 1, 2]);
                assert_eq!(device.ipv4[0].1, 32);
            }
            other => panic!("unexpected request: {other:?}"),
        }
    }

    #[test]
    fn decodes_update_shaped_device_with_browser_style_ipv6_bytes() {
        let payload = update_shaped_device_payload(device_value(
            array(vec![]),
            array(vec![array(vec![
                array(vec![
                    integer(0x20),
                    integer(0x01),
                    integer(0x0d),
                    integer(0xb8),
                    integer(0),
                    integer(0),
                    integer(0),
                    integer(0),
                    integer(0),
                    integer(0),
                    integer(0),
                    integer(0),
                    integer(0),
                    integer(0),
                    integer(0),
                    integer(1),
                ]),
                integer(128),
            ])]),
        ));

        let request = decode_ws_request(&payload).expect("update request should decode");
        match request {
            WsRequest::UpdateShapedDevice {
                original_device_id,
                device,
            } => {
                assert_eq!(original_device_id, "device-1");
                assert_eq!(device.ipv6.len(), 1);
                assert_eq!(device.ipv6[0].0.to_string(), "2001:db8::1");
                assert_eq!(device.ipv6[0].1, 128);
            }
            other => panic!("unexpected request: {other:?}"),
        }
    }

    #[test]
    fn rejects_legacy_string_encoded_ipv4_payloads() {
        let payload = create_shaped_device_payload(device_value(
            array(vec![array(vec![text("192.168.1.2"), integer(32)])]),
            array(vec![]),
        ));

        let err = decode_ws_request(&payload).expect_err("legacy payload must fail");
        assert!(err.contains("expected an array of length 4"));
        assert!(err.contains("192.168.1.2"));
    }

    #[test]
    fn unknown_channel_subscribe_decodes_to_skip_sentinel() {
        // A retired channel (the K3 bakery class) must SKIP, not fail the whole
        // request decode — the fix for the `unknown variant 'BakeryStatus'`
        // spam and the resulting reconnect loop.
        let payload = serde_cbor::to_vec(&map(vec![(
            "Subscribe",
            map(vec![("channel", text("BakeryStatus"))]),
        )]))
        .expect("encode subscribe");
        let request =
            decode_ws_request(&payload).expect("an unknown channel must not fail the decode");
        match request {
            WsRequest::Subscribe { channel } => {
                assert_eq!(channel, PublishedChannels::Unknown);
            }
            other => panic!("unexpected request: {other:?}"),
        }
    }

    #[test]
    fn known_channel_subscribe_decodes_exactly() {
        let payload = serde_cbor::to_vec(&map(vec![(
            "Subscribe",
            map(vec![("channel", text("Throughput"))]),
        )]))
        .expect("encode subscribe");
        let request = decode_ws_request(&payload).expect("known channel must decode");
        match request {
            WsRequest::Subscribe { channel } => {
                assert_eq!(channel, PublishedChannels::Throughput);
            }
            other => panic!("unexpected request: {other:?}"),
        }
    }

    #[test]
    fn pre_exclusion_override_persists_across_global_default_flip_and_clears_on_none() {
        // Explicit Exclude (Some(false)) while global default is OFF must persist
        // so flipping global default to ON keeps the commercial circuit excluded.
        let mut of = lqos_overrides::OverrideFile::default();
        let global_off = false;
        let persisted_exclude = super::resolve_acm_override_write(Some(false));
        assert_eq!(persisted_exclude, Some(false));
        assert!(of.set_circuit_acm_override_return_changed("comm-nat-431", persisted_exclude));
        assert_eq!(of.acm_circuit_overrides().get("comm-nat-431"), Some(&false));

        // Flip global default to ON -> explicit Some(false) still evaluates to disabled!
        let global_on = true;
        let effective_before = of
            .acm_circuit_overrides()
            .get("comm-nat-431")
            .copied()
            .unwrap_or(global_off);
        let effective_after_global_on = of
            .acm_circuit_overrides()
            .get("comm-nat-431")
            .copied()
            .unwrap_or(global_on);
        assert!(!effective_before);
        assert!(
            !effective_after_global_on,
            "pre-excluded circuit must stay excluded after global Virtual Lanes is enabled"
        );

        // Explicit None ("Reset to Default") clears the override back to inherit.
        let persisted_clear = super::resolve_acm_override_write(None);
        assert_eq!(persisted_clear, None);
        assert!(of.set_circuit_acm_override_return_changed("comm-nat-431", persisted_clear));
        assert_eq!(of.acm_circuit_overrides().get("comm-nat-431"), None);
    }
}

/// Preserves explicit `Some(false)` / `Some(true)` overrides regardless of the
/// current global default; only `None` clears an override back to inherit.
#[inline]
fn resolve_acm_override_write(enabled: Option<bool>) -> Option<bool> {
    enabled
}
