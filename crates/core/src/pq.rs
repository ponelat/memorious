//! The transport's key-exchange policy: **post-quantum only**.
//!
//! Every iroh endpoint this engine binds (sync, blobs, MCP) uses [`provider`]: aws-lc-rs with `X25519MLKEM768` as the *only* key-exchange
//! group. A peer that cannot negotiate it is refused; there is no classical fallback to downgrade to. All peers are Memorious builds,
//! so none is needed. The group is a hybrid (X25519 + ML-KEM-768), the only PQ group rustls offers.
//!
//! iroh cannot report which group a connection negotiated (n0-computer/iroh#4195), so "the handshake succeeded" is the proof, and the
//! test below checks that a classical-only peer is refused.
//!
//! Relays use the same provider, so a relay must offer the hybrid group too: `relay.memorious.app` terminates TLS in Caddy, which does.
//! (The relay's own QUIC address-discovery listener is classical and will not be used by these endpoints.)

use std::sync::Arc;

use rustls::crypto::aws_lc_rs::{self, kx_group};
use rustls::crypto::CryptoProvider;

/// The crypto provider every endpoint is built with.
pub fn provider() -> Arc<CryptoProvider> {
    let mut p = aws_lc_rs::default_provider();
    p.kx_groups = vec![kx_group::X25519MLKEM768];
    Arc::new(p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::endpoint::{presets, Endpoint};

    const ALPN: &[u8] = b"memorious-test/pq/0";

    async fn bind(provider: Arc<CryptoProvider>) -> Endpoint {
        Endpoint::builder(presets::Minimal)
            .crypto_provider(provider)
            .relay_mode(iroh::RelayMode::Disabled)
            .alpns(vec![ALPN.to_vec()])
            .bind()
            .await
            .unwrap()
    }

    fn classical() -> Arc<CryptoProvider> {
        let mut p = aws_lc_rs::default_provider();
        p.kx_groups = vec![kx_group::X25519];
        Arc::new(p)
    }

    /// Wait until the endpoint has a direct address to dial.
    async fn addr(ep: &Endpoint) -> iroh::EndpointAddr {
        for _ in 0..100 {
            let a = ep.addr();
            if a.ip_addrs().next().is_some() {
                return a;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("endpoint never got an address");
    }

    #[test]
    fn the_only_group_is_the_hybrid() {
        let names: Vec<_> = provider().kx_groups.iter().map(|g| format!("{:?}", g.name())).collect();
        assert_eq!(names.len(), 1, "{names:?}");
        assert!(names[0].contains("MLKEM"), "{names:?}");
    }

    #[tokio::test]
    async fn pq_peers_connect_and_a_classical_peer_is_refused() {
        let server = bind(provider()).await;
        let target = addr(&server).await;
        let accept = tokio::spawn({
            let server = server.clone();
            async move {
                while let Some(incoming) = server.accept().await {
                    if let Ok(accepting) = incoming.accept() {
                        let _ = accepting.await;
                    }
                }
            }
        });

        let pq_client = bind(provider()).await;
        let ok = tokio::time::timeout(std::time::Duration::from_secs(10), pq_client.connect(target.clone(), ALPN)).await;
        assert!(matches!(ok, Ok(Ok(_))), "two PQ peers must connect: {ok:?}");

        let old_client = bind(classical()).await;
        let refused = tokio::time::timeout(std::time::Duration::from_secs(10), old_client.connect(target, ALPN)).await;
        assert!(!matches!(refused, Ok(Ok(_))), "a classical-only peer must not connect: {refused:?}");

        accept.abort();

        // Control: the refusal is about the key exchange, not the harness. Two classical peers do connect.
        let old_server = bind(classical()).await;
        let old_target = addr(&old_server).await;
        let old_accept = tokio::spawn({
            let s = old_server.clone();
            async move {
                while let Some(incoming) = s.accept().await {
                    if let Ok(accepting) = incoming.accept() {
                        let _ = accepting.await;
                    }
                }
            }
        });
        let both_old = tokio::time::timeout(std::time::Duration::from_secs(10), old_client.connect(old_target, ALPN)).await;
        assert!(matches!(both_old, Ok(Ok(_))), "control: classical-to-classical connects: {both_old:?}");
        old_accept.abort();
    }
}
