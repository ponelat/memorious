//! An invite carries the device's UDP port, so the port must survive a restart: an invite made before the app was reopened (or
//! before a sync switch restarted the engine) still points at the device. And if the old port is taken, the device still starts.

use memorious_core::node::Node;
use memorious_core::Journal;
use tempfile::tempdir;

async fn port_of(node: &Node) -> u16 {
    node.dialable_addr().await.unwrap();
    node.lan_advertisement().expect("a bound port").port
}

#[tokio::test]
async fn an_endpoint_keeps_its_port_across_restarts() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("j");
    let node = Node::spawn(Journal::init(&path, "pw").unwrap()).await.unwrap();
    let first = port_of(&node).await;
    node.shutdown().await;

    let node = Node::spawn(Journal::open(&path, "pw").unwrap()).await.unwrap();
    assert_eq!(port_of(&node).await, first, "the same port after a restart");
    node.shutdown().await;
}

#[tokio::test]
async fn a_taken_port_means_a_fresh_one_not_a_failed_start() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("j");
    let node = Node::spawn(Journal::init(&path, "pw").unwrap()).await.unwrap();
    let first = port_of(&node).await;
    node.shutdown().await;

    // something else is on the port now
    let squatter = std::net::UdpSocket::bind(("0.0.0.0", first)).expect("the port is free once the node is down");

    let node = Node::spawn(Journal::open(&path, "pw").unwrap()).await.unwrap();
    let second = port_of(&node).await;
    assert_ne!(second, first, "it moved to a free port");
    node.shutdown().await;
    drop(squatter);

    // and the new port is the one remembered from here on
    let node = Node::spawn(Journal::open(&path, "pw").unwrap()).await.unwrap();
    assert_eq!(port_of(&node).await, second);
    node.shutdown().await;
}
