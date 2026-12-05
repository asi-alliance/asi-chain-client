//! Waiting on chain state. Nothing in the suite sleeps for a fixed duration:
//! every wait names the condition it is waiting for and fails with it.

use std::time::{Duration, Instant};

use super::cli::Output;
use super::node::Node;

/// Poll `condition` until it holds, failing after `budget` with `what`.
pub fn until(what: &str, budget: Duration, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + budget;
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// Block until the node finalizes `blocks` further blocks.
pub fn advance(node: Node, blocks: i64, budget: Duration) {
    let start = finalized_height(node);
    until(
        &format!("{} to finalize {blocks} more blocks", node.container()),
        budget,
        || finalized_height(node) >= start + blocks,
    );
}

/// Block until the node passes the next epoch boundary, which is when the PoS
/// contract applies bonds, withdrawals and payouts.
pub fn next_epoch_boundary(node: Node, epoch_length: i64, budget: Duration) {
    let height = finalized_height(node);
    let boundary = epoch_length * (1 + height / epoch_length);
    until(
        &format!("{} to finalize past block {boundary}", node.container()),
        budget,
        || finalized_height(node) > boundary,
    );
}

/// Block until `node` itself gives the deploy a terminal state, and return it.
///
/// A client's verdict comes from whichever node answers first.
pub fn settled_on(node: Node, deploy_id: &str, budget: Duration) -> String {
    let url = node.http_url(&format!("/api/deploy-finalization-status/{deploy_id}"));
    let mut state = String::new();
    until(
        &format!("{} to settle deploy {deploy_id}", node.container()),
        budget,
        || {
            state = super::node::get_json(&url)
                .and_then(|status| Some(status.get("state")?.as_str()?.to_owned()))
                .unwrap_or_default();
            matches!(state.as_str(), "Finalized" | "Failed" | "Expired")
        },
    );
    state
}

/// Block until the read-only node, which the suite's assertions read, has
/// finalized the deploy a command reported.
pub fn finalized_on_read_only(output: &Output) {
    let id = output.value_after("Deploy ID:");
    let state = settled_on(Node::ReadOnly, id, Duration::from_secs(60));
    assert_eq!(state, "Finalized", "the read-only node's verdict");
    let api = node_cli::F1r3flyApi::new(
        Node::ReadOnly
            .grpc_endpoint()
            .parse()
            .expect("gRPC endpoint"),
    )
    .expect("read-only client");
    until(
        "the observer's finalized state to contain the deployment result",
        Duration::from_secs(60),
        || {
            let Some(block) =
                super::node::get_json(&Node::ReadOnly.http_url("/api/last-finalized-block"))
            else {
                return false;
            };
            let Some(hash) = block["blockInfo"]["blockHash"].as_str() else {
                return false;
            };
            super::rt()
                .block_on(api.get_data_at_deploy_id(id, hash))
                .is_ok_and(|data| !data.is_empty())
        },
    );
}

pub fn finalized_height(node: Node) -> i64 {
    node.finalized_height().unwrap_or(-1)
}
