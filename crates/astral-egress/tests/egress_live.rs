use astral_core::config::{EgressRoute, HubConfig};
use astral_egress::client::{EgressClient, EgressRequest};
use http::Method;
use http_body_util::BodyExt;

#[tokio::test]
#[ignore = "requires the live warp-1 proxy on 127.0.0.1:40000"]
async fn warp_egress_reaches_cloudflare_with_full_https() {
    let client = EgressClient::from_hub(&HubConfig::default()).expect("client");
    let request = EgressRequest::new(Method::GET, "https://www.cloudflare.com/cdn-cgi/trace")
        .route(EgressRoute::Warp, Some("warp-1".to_string()));
    let response = client.send(request).await.expect("warp request");
    assert_eq!(response.status, 200);
    let body = response.body.collect().await.expect("body").to_bytes();
    let text = String::from_utf8_lossy(&body);
    assert!(text.contains("warp=on"), "{text}");
    assert!(text.contains("loc=BR"), "{text}");
}

#[tokio::test]
#[ignore = "requires outbound HTTPS"]
async fn direct_egress_uses_rustls_without_warp() {
    let client = EgressClient::from_hub(&HubConfig::default()).expect("client");
    let request =
        EgressRequest::new(Method::GET, "https://api.ipify.org").route(EgressRoute::Direct, None);
    let response = client.send(request).await.expect("direct request");
    assert_eq!(response.status, 200);
    let body = response.body.collect().await.expect("body").to_bytes();
    assert!(!body.is_empty());
}
