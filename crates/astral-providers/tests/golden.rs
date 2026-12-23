use std::collections::BTreeMap;
use std::path::PathBuf;

use astral_core::config::Account;
use astral_providers::{opencode, shape};
use http::HeaderMap;
use serde_json::Value;

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/node-baseline")
        .join(name)
}

fn read(name: &str) -> String {
    std::fs::read_to_string(fixture(name)).expect("fixture")
}

fn json_fixture(name: &str) -> Value {
    serde_json::from_str(&read(name)).expect("json fixture")
}

fn anon() -> Account {
    Account {
        id: "opencode".to_string(),
        provider: astral_core::config::ProviderId::OpenCode,
        label: "opencode".to_string(),
        credential: astral_core::config::Secret::new("test-token"),
        base_url: None,
        source: None,
        refresh_token: None,
        expires_at: None,
        org_id: None,
        route: astral_core::config::EgressRoute::Direct,
        warp_id: None,
        enabled: true,
        auto_disabled: None,
        rate_limited_until: None,
        rate_limit_reason: None,
        weight: 1,
        concurrency: 2,
        max_request_bytes: None,
        created_at: 1,
        updated_at: 1,
    }
}

#[test]
fn headers_carry_every_baseline_key() {
    let body = json_fixture("opencode-body.json");
    let headers =
        opencode::build_headers(&anon(), &HeaderMap::new(), &body, opencode::DEFAULT_BASE);
    let map: BTreeMap<String, String> = headers.into_iter().collect();
    for key in [
        "content-type",
        "accept",
        "User-Agent",
        "x-opencode-client",
        "x-opencode-project",
        "x-opencode-session",
        "authorization",
    ] {
        assert!(map.contains_key(key), "missing header: {key}");
    }
    assert_eq!(
        map.get("authorization").map(String::as_str),
        Some("Bearer test-token")
    );
}

#[test]
fn shaped_body_keeps_encoded_key_order() {
    let source = json_fixture("opencode-body.json");
    let shaped = shape::shape_open_code_body(&source);
    let encoded = shape::encode_open_code_body(&shaped.body);
    let expected = read("opencode-body.encoded.txt");
    let expected_model = expected.split("\"model\":").nth(1).unwrap();
    assert!(encoded.starts_with("{\"model\":"));
    assert!(encoded.contains(expected_model.split(',').next().unwrap()));
}

#[test]
fn collected_stream_restores_tool_names() {
    let restored = read("opencode-stream.restored.sse");
    let collected = shape::collect_stream(restored.as_bytes(), &BTreeMap::new());
    let expected = json_fixture("opencode-collected.json");
    assert_eq!(
        collected["choices"][0]["message"]["tool_calls"],
        expected["choices"][0]["message"]["tool_calls"]
    );
    assert_eq!(collected["choices"][0]["finish_reason"], "tool_calls");
}
