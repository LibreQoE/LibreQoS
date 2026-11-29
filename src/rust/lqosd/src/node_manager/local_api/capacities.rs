//! `GET /local-api/capacities` — read-only capacity projection for the
//! Capacities page.
//!
//! The projection is built on the request (operator scale is small) and never
//! mutates topology, polling, or shaping state. An unavailable projection is
//! explicit (`available: false` + reason), never an empty-but-healthy list.

use axum::Json;
use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Response};
use serde_json::json;

use crate::capacity_projection::build_capacity_projection;

/// `GET /local-api/capacities`: build and serialize one projection.
pub async fn get_capacities() -> Response {
    let body = match lqos_config::load_config() {
        Ok(config) => serde_json::to_value(build_capacity_projection(config.as_ref()))
            .unwrap_or_else(|_| json!({"available": false, "unavailable_reason": "serialize_failed"})),
        Err(_) => json!({"available": false, "unavailable_reason": "config_unavailable"}),
    };
    let mut response = Json(body).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}
