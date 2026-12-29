//! The configs shipped with the repository load.

use std::path::Path;

use gqlgate::config::Config;

#[test]
fn shipped_configs_are_valid() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for file in
        ["gqlgate.yaml", "example/gqlgate.yaml", "example/gqlgate.docker.yaml", "deploy/kubernetes/gqlgate.yaml"]
    {
        let yaml = std::fs::read_to_string(root.join(file)).unwrap_or_else(|e| panic!("{file}: {e}"));
        let yaml = yaml.replace("${GQLGATE_JWT_SECRET}", "0123456789abcdef0123456789abcdef");
        assert!(!yaml.contains("${"), "{file} needs more than GQLGATE_JWT_SECRET");
        let cfg = Config::parse(&yaml).unwrap_or_else(|e| panic!("{file}: {e}"));
        assert_eq!(cfg.server.port, 8080, "{file}: the port the image exposes");
    }
}

/// docker compose and deploy/kubernetes-demo pass a published placeholder
/// secret: only the configs they use accept it, and they say so.
#[test]
fn only_the_demo_configs_accept_the_demo_secret() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for (file, accepted) in [
        ("gqlgate.yaml", true),
        ("example/gqlgate.demo-seed.yaml", true),
        ("example/gqlgate.yaml", false),
        ("example/gqlgate.docker.yaml", false),
        ("deploy/kubernetes/gqlgate.yaml", false),
    ] {
        let yaml = std::fs::read_to_string(root.join(file)).unwrap_or_else(|e| panic!("{file}: {e}"));
        let yaml = yaml.replace("${GQLGATE_JWT_SECRET}", "dev-secret-change-me-0123456789abcdef");
        match Config::parse(&yaml) {
            Ok(cfg) => assert!(accepted && cfg.jwt.allow_insecure_secret, "{file} accepts the demo secret"),
            Err(e) => assert!(!accepted && e.message().contains("openssl rand"), "{file}: {e}"),
        }
    }
}
