//! A guard on the crypto surface (checklist E1, docs/cbom/CBOM.md). The engine's own code uses no asymmetric cryptography: the only public-key
//! pieces are inside iroh (Ed25519 for authentication) and the TLS key exchange, which is post-quantum only. If one of these tests fails, the
//! CBOM and the export-compliance notes need a look before the change goes in.

use std::fs;

fn core_manifest() -> String {
    fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml")).unwrap()
}

#[test]
fn the_engine_depends_directly_on_no_asymmetric_crypto_crate() {
    let manifest = core_manifest();
    for banned in ["curve25519-dalek", "ed25519-dalek", "x25519-dalek", "p256", "p384", "rsa", "k256", "ring"] {
        assert!(
            !manifest.lines().any(|l| l.trim_start().starts_with(&format!("{banned} ")) || l.trim_start().starts_with(&format!("{banned}="))),
            "crates/core/Cargo.toml depends directly on {banned}: update docs/cbom/CBOM.md first"
        );
    }
}

#[test]
fn iroh_is_built_for_aws_lc_with_the_post_quantum_provider_not_ring() {
    let manifest = core_manifest();
    let iroh_lines: Vec<_> = manifest.lines().filter(|l| l.trim_start().starts_with("iroh = {")).collect();
    assert!(!iroh_lines.is_empty());
    for l in iroh_lines {
        assert!(l.contains("tls-aws-lc-rs"), "iroh must use aws-lc-rs for the post-quantum key exchange: {l}");
        assert!(!l.contains("tls-ring"), "iroh must not select ring for TLS: {l}");
        assert!(l.contains("default-features = false"), "iroh's default features include tls-ring: {l}");
    }
}

#[test]
fn the_only_key_exchange_group_is_the_hybrid() {
    let names: Vec<String> = memorious_core::pq::provider().kx_groups.iter().map(|g| format!("{:?}", g.name())).collect();
    assert_eq!(names.len(), 1, "{names:?}");
    assert!(names[0].contains("MLKEM"), "{names:?}");
}

#[test]
fn the_engine_carries_no_server_only_code_and_mobile_depends_on_nothing_but_it() {
    let core = core_manifest();
    for banned in ["clap", "rpassword", "axum", "tower-http"] {
        assert!(
            !core.lines().any(|l| l.trim_start().starts_with(&format!("{banned} ")) || l.trim_start().starts_with(&format!("{banned}="))),
            "crates/core/Cargo.toml depends on {banned}: server/CLI code belongs in apps/server or apps/cli"
        );
    }
    assert!(!core.contains("[[bin]]"), "the CLI lives in apps/cli");
    for gone in ["/src/oauth.rs", "/src/bin"] {
        assert!(!std::path::Path::new(&format!("{}{gone}", env!("CARGO_MANIFEST_DIR"))).exists(), "{gone} belongs in apps/server or apps/cli");
    }
    let mobile = fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../mobile/Cargo.toml")).unwrap();
    for banned in ["memorious-server", "memorious-cli"] {
        assert!(!mobile.contains(banned), "the iPhone/iPad crate must not depend on {banned}");
    }
}
