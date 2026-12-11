//! 1 Hz network-wide DNS resolution summary ticker.
//!
//! Reads the bridge analytics snapshot in-process — no bus round-trip and no
//! `lqos_bus` request arm. The network DNS fold rides the same published
//! `BridgeStatsSnapshot` the circuit rows do, so a tick costs nothing while no
//! client subscribes (`is_channel_alive` gates it) and nothing is recomputed
//! here.
//!
//! Side effects: sends one [`WsResponse::DnsSummary`] per tick to the pub/sub
//! hub when the channel is alive.

use crate::bridge_analytics::translate::NetworkDnsSummary;
use crate::node_manager::local_api::circuit_activity::DnsResolverRow;
use crate::node_manager::ws::messages::{DnsSummaryData, WsResponse};
use crate::node_manager::ws::publish_subscribe::PubSub;
use crate::node_manager::ws::published_channels::PublishedChannels;
use std::sync::Arc;

/// Maps the poll's network DNS fold to the websocket payload. PURE.
pub(crate) fn dns_summary_data(summary: &NetworkDnsSummary) -> DnsSummaryData {
    DnsSummaryData {
        histogram: summary.histogram.clone(),
        samples: summary.samples,
        p50_ms: summary.p50_ms,
        p90_ms: summary.p90_ms,
        resolvers: summary
            .resolvers
            .iter()
            .map(|resolver| DnsResolverRow {
                resolver_ip: resolver.resolver_ip.to_string(),
                samples: resolver.samples,
                median_us: resolver.median_us,
            })
            .collect(),
    }
}

/// Ticks the network-wide DNS summary to subscribed clients.
pub async fn dns_summary(channels: Arc<PubSub>) {
    if !channels
        .is_channel_alive(PublishedChannels::DnsSummary)
        .await
    {
        return;
    }

    // Take the snapshot, build the payload, and drop the ArcSwap guard before
    // the send so no guard is held across an await point.
    let payload = {
        let snapshot = crate::bridge_analytics::snapshot();
        WsResponse::DnsSummary {
            data: dns_summary_data(&snapshot.dns),
        }
    };
    channels.send(PublishedChannels::DnsSummary, payload).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge_analytics::translate::DnsResolverStat;

    #[test]
    fn empty_summary_maps_to_an_honest_empty_payload() {
        let payload = dns_summary_data(&NetworkDnsSummary::default());
        assert!(payload.histogram.is_empty(), "no fabricated zero buckets");
        assert_eq!(payload.samples, 0);
        assert_eq!(payload.p50_ms, None);
        assert_eq!(payload.p90_ms, None);
        assert!(payload.resolvers.is_empty());
    }

    #[test]
    fn summary_maps_buckets_and_resolvers_with_text_ips() {
        let summary = NetworkDnsSummary {
            histogram: vec![1, 0, 2],
            samples: 3,
            p50_ms: Some(21.5),
            p90_ms: Some(20.0),
            resolvers: vec![
                DnsResolverStat {
                    resolver_ip: "8.8.8.8".parse().expect("test invariant"),
                    samples: 2,
                    median_us: 12_000,
                },
                DnsResolverStat {
                    resolver_ip: "1.1.1.1".parse().expect("test invariant"),
                    samples: 1,
                    median_us: 41_000,
                },
            ],
        };
        let payload = dns_summary_data(&summary);
        assert_eq!(payload.histogram, vec![1, 0, 2]);
        assert_eq!(payload.samples, 3);
        assert_eq!(payload.p50_ms, Some(21.5));
        assert_eq!(payload.p90_ms, Some(20.0));
        assert_eq!(payload.resolvers.len(), 2);
        assert_eq!(payload.resolvers[0].resolver_ip, "8.8.8.8");
        assert_eq!(payload.resolvers[0].samples, 2);
        assert_eq!(payload.resolvers[0].median_us, 12_000);
        assert_eq!(payload.resolvers[1].resolver_ip, "1.1.1.1");
    }

    /// The channel payload must encode as one CBOR map tagged `DnsSummary`
    /// (the websocket wire contract), including the `None` latencies.
    #[test]
    fn payload_encodes_as_a_dns_summary_event() {
        let message = WsResponse::DnsSummary {
            data: dns_summary_data(&NetworkDnsSummary::default()),
        };
        let encoded = crate::node_manager::ws::messages::encode_ws_message(&message)
            .expect("payload encodes");
        let value: serde_cbor::Value =
            serde_cbor::from_slice(&encoded).expect("payload is valid CBOR");
        let serde_cbor::Value::Map(map) = value else {
            panic!("WsResponse encodes as a CBOR map");
        };
        assert_eq!(
            map.get(&serde_cbor::Value::Text("event".to_string())),
            Some(&serde_cbor::Value::Text("DnsSummary".to_string()))
        );
        assert!(map.contains_key(&serde_cbor::Value::Text("data".to_string())));
    }

    /// REV-T1: one real tick must read the cached network fold, send it on the
    /// subscribed channel, and send NOTHING once the channel has no
    /// subscribers (the `is_channel_alive` gate).
    ///
    /// The guard is held across the awaits on purpose: it serializes this
    /// test's snapshot against the poll tests in `bridge_analytics`, and the
    /// current-thread tokio runtime never blocks on it.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn tick_sends_the_cached_network_fold_only_while_subscribed() {
        let _cache_guard = crate::bridge_analytics::CACHE_TEST_LOCK
            .lock()
            .expect("cache test lock");
        let mut histogram = vec![0u64; 50];
        histogram[3] = 2;
        crate::bridge_analytics::CACHE.store(Arc::new(
            crate::bridge_analytics::BridgeStatsSnapshot {
                dns: NetworkDnsSummary {
                    histogram,
                    samples: 2,
                    p50_ms: Some(31.0),
                    p90_ms: Some(30.0),
                    resolvers: vec![DnsResolverStat {
                        resolver_ip: "8.8.8.8".parse().expect("test invariant"),
                        samples: 2,
                        median_us: 31_000,
                    }],
                },
                ..Default::default()
            },
        ));

        let channels = PubSub::new();
        let (sender, mut receiver) = tokio::sync::mpsc::channel(8);
        channels
            .subscribe(PublishedChannels::DnsSummary, sender.clone())
            .await;
        channels.update_living_channel_list().await;

        // Subscribing sends the Join welcome first; the tick is the next
        // message and must carry THIS snapshot's fold.
        dns_summary(channels.clone()).await;
        let join = receiver.recv().await.expect("join welcome");
        let join: serde_cbor::Value = serde_cbor::from_slice(&join).expect("CBOR");
        let serde_cbor::Value::Map(join) = join else {
            panic!("join encodes as a CBOR map");
        };
        assert_eq!(
            join.get(&serde_cbor::Value::Text("event".to_string())),
            Some(&serde_cbor::Value::Text("join".to_string()))
        );

        let message = receiver.recv().await.expect("one tick message");
        let value: serde_cbor::Value = serde_cbor::from_slice(&message).expect("CBOR");
        let serde_cbor::Value::Map(map) = value else {
            panic!("tick encodes as a CBOR map");
        };
        assert_eq!(
            map.get(&serde_cbor::Value::Text("event".to_string())),
            Some(&serde_cbor::Value::Text("DnsSummary".to_string()))
        );
        let Some(serde_cbor::Value::Map(data)) =
            map.get(&serde_cbor::Value::Text("data".to_string()))
        else {
            panic!("the tick carries a data map");
        };
        assert_eq!(
            data.get(&serde_cbor::Value::Text("samples".to_string())),
            Some(&serde_cbor::Value::Integer(2)),
            "the tick carries the cached fold, not a default"
        );
        assert_eq!(
            data.get(&serde_cbor::Value::Text("p50_ms".to_string())),
            Some(&serde_cbor::Value::Float(31.0))
        );
        match data.get(&serde_cbor::Value::Text("histogram".to_string())) {
            Some(serde_cbor::Value::Array(bins)) => assert_eq!(bins.len(), 50),
            other => panic!("histogram encodes as an array, got {other:?}"),
        }

        // Keep the receiver connected (a live sender clone) but make the
        // channel dead: a tick that ignored `is_channel_alive` would still
        // deliver to it.
        channels
            .unsubscribe(PublishedChannels::DnsSummary, sender.clone())
            .await;
        channels.update_living_channel_list().await;
        dns_summary(channels.clone()).await;
        assert!(
            matches!(
                receiver.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty)
            ),
            "a channel with no subscribers receives no tick"
        );

        crate::bridge_analytics::CACHE.store(Arc::new(
            crate::bridge_analytics::BridgeStatsSnapshot::default(),
        ));
    }
}
