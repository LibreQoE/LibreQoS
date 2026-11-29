//! Four-fix item 4: `GET /local-api/autobalance-moves` — the Bridge page's
//! same-origin read of the bridge's move-outcome status file.
//!
//! The bridge is the mover; lqosd only relays the aggregate counters and the
//! last attempted batch (never a per-circuit ownership ring, and never the
//! broker outcome ring). Unavailable is explicit, never synthesized.

use axum::Json;
use serde_json::Value;

pub(crate) async fn get_autobalance_moves() -> Json<Value> {
    Json(crate::bridge_broker::autobalance_moves_json())
}
