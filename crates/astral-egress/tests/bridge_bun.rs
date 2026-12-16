use std::path::PathBuf;
use std::time::Duration;

use astral_egress::bridge::{BridgeConfig, BridgeRequest, BridgeSupervisor};

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|path| path.parent())
        .expect("workspace root")
        .to_path_buf()
}

#[tokio::test]
#[ignore = "requires the compiled Bun sidecar and loopback networking"]
async fn bun_sidecar_rejects_non_opencode_and_answers_ping() {
    let root = root();
    let binary = root.join("target/debug/astral-bridge");
    assert!(binary.exists(), "build with bun build --compile first");
    let supervisor = BridgeSupervisor::new(BridgeConfig {
        binary: Some(binary),
        bun: root.join(".bun/bin/bun"),
        script: Some(root.join("sidecar/opencode-bridge.ts")),
        workdir: root,
        ready_timeout: Duration::from_secs(10),
    });
    let client = supervisor.start().await.expect("sidecar starts");
    client.ping(Duration::from_secs(2)).await.expect("ping");

    let error = client
        .request(BridgeRequest::new("GET", "https://example.com/"))
        .await
        .expect_err("non-opencode URL must fail");
    let text = error.to_string();
    assert!(text.contains("forbidden_url"), "{text}");

    client
        .request(BridgeRequest::new("GET", "http://opencode.ai/"))
        .await
        .expect_err("plain HTTP must fail");

    supervisor.shutdown().await;
    assert!(!supervisor.is_up().await);
}
