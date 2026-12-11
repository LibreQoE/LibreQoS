//! 1 Hz Shaping Impact fleet summary ticker.
//!
//! Reads the in-process `bridge_analytics::impact_summary_snapshot()` (cold-path
//! 1 Hz fold) — zero bus round-trip, gated on `is_channel_alive(PublishedChannels::ImpactSummary)`.

use crate::node_manager::ws::messages::WsResponse;
use crate::node_manager::ws::publish_subscribe::PubSub;
use crate::node_manager::ws::published_channels::PublishedChannels;
use std::sync::Arc;

pub async fn impact_summary(channels: Arc<PubSub>) {
    if !channels
        .is_channel_alive(PublishedChannels::ImpactSummary)
        .await
    {
        return;
    }

    let payload = WsResponse::ImpactSummary {
        data: crate::bridge_analytics::impact_summary_snapshot(),
    };
    channels
        .send(PublishedChannels::ImpactSummary, payload)
        .await;
}
