use crate::BeaconNodeFallback;
use eth2::types::{EventKind, EventTopic};
use futures::StreamExt;
use slot_clock::SlotClock;
use std::collections::HashMap;
use std::sync::Arc;
use tracing::{debug, info, warn};
use types::{EthSpec, ExecutionBlockHash, Hash256, Slot};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct BidParent {
    slot: Slot,
    parent_block_root: Hash256,
    parent_block_hash: ExecutionBlockHash,
}

/// The best bid value per beacon node index, for each bid parent.
type BestBidValues = HashMap<BidParent, HashMap<usize, u64>>;

fn should_forward_bid(recorded_best: Option<u64>, value: u64) -> bool {
    recorded_best.is_none_or(|best| value > best)
}

/// Forwards each beacon node's new best execution payload bid to the other connected beacon nodes
/// whose best bid for the same parent is lower.
pub async fn relay_best_execution_payload_bids<E: EthSpec, T: SlotClock + 'static>(
    beacon_nodes: Arc<BeaconNodeFallback<T>>,
) -> Result<(), String> {
    let candidates = {
        let candidates_guard = beacon_nodes.candidates.read().await;
        candidates_guard.clone()
    };

    let mut streams = vec![];

    for candidate in &candidates {
        let bid_event_stream = candidate
            .beacon_node
            .get_events::<E>(&[EventTopic::BestExecutionPayloadBid])
            .await;
        let bid_event_stream = match bid_event_stream {
            Ok(stream) => stream,
            Err(e) => {
                warn!(error = ?e, node_index = candidate.index,
                      "Failed to get best execution payload bid stream");
                continue;
            }
        };

        streams.push(bid_event_stream.map(|event| (candidate.index, event)))
    }

    if streams.is_empty() {
        return Err(
            "No beacon nodes available for best_execution_payload_bid streaming".to_string(),
        );
    }

    let mut combined = futures::stream::select_all(streams);
    let mut best_bid_values = BestBidValues::new();

    while let Some((candidate_index, event_result)) = combined.next().await {
        match event_result {
            Ok(EventKind::BestExecutionPayloadBid(event)) => {
                let fork_name = event.version;
                let signed_bid = event.data.signed_bid;
                let bid_parent = BidParent {
                    slot: signed_bid.message().slot(),
                    parent_block_root: signed_bid.message().parent_block_root(),
                    parent_block_hash: signed_bid.message().parent_block_hash(),
                };
                let value = signed_bid.message().value();
                let builder_index = signed_bid.message().builder_index();

                debug!(
                    candidate_index,
                    slot = %bid_parent.slot,
                    value,
                    builder_index,
                    source = ?event.data.source,
                    "New best execution payload bid from beacon node"
                );

                best_bid_values.retain(|parent, _| parent.slot >= bid_parent.slot);
                let values = best_bid_values.entry(bid_parent).or_default();
                let reported_best = values.entry(candidate_index).or_default();
                *reported_best = (*reported_best).max(value);

                for candidate in &candidates {
                    if candidate.index == candidate_index
                        || !should_forward_bid(values.get(&candidate.index).copied(), value)
                    {
                        continue;
                    }

                    match candidate
                        .beacon_node
                        .post_validator_execution_payload_bids::<E>(
                            std::slice::from_ref(&signed_bid),
                            fork_name,
                        )
                        .await
                    {
                        Ok(()) => {
                            values.insert(candidate.index, value);
                            info!(
                                from = candidate_index,
                                to = candidate.index,
                                slot = %bid_parent.slot,
                                value,
                                builder_index,
                                "Relayed execution payload bid"
                            );
                        }
                        Err(e) => {
                            warn!(
                                error = ?e,
                                from = candidate_index,
                                to = candidate.index,
                                slot = %bid_parent.slot,
                                value,
                                builder_index,
                                "Beacon node rejected relayed execution payload bid"
                            );
                        }
                    }
                }
            }
            Ok(event) => {
                warn!(
                    event_kind = event.topic_name(),
                    "Unexpected event in best_execution_payload_bid stream"
                );
                continue;
            }
            Err(e) => {
                return Err(format!(
                    "best_execution_payload_bid stream error, node: {candidate_index}, error: {e:?}"
                ));
            }
        }
    }

    Err("best_execution_payload_bid stream ended unexpectedly".into())
}
