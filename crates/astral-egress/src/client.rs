use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use astral_core::config::{EgressRoute, HubConfig, WarpInstance};
use bytes::Bytes;
use http::header::{HOST, USER_AGENT};
use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::client::conn::{http1, http2};
use hyper_util::rt::{TokioExecutor, TokioIo};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{lookup_host, TcpStream};
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;
use url::Url;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

// pin rustls to ring: pure-rust, avoids aws-lc's c toolchain in cross-builds.
#[allow(deprecated)]
fn install_ring_provider() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

#[derive(Debug, Error)]
pub enum EgressError {
    #[error("invalid URL: {0}")]
    InvalidUrl(String),
    #[error("invalid header: {0}")]
    InvalidHeader(String),
    #[error("opencode.ai must use the Bun bridge, not Rust TLS")]
    OpencodeBlocked,
    #[error("route unavailable: {0}")]
    RouteUnavailable(String),
    #[error("proxy CONNECT failed: {0}")]
    Proxy(String),
    #[error("egress I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("TLS setup failed: {0}")]
    Tls(String),
    #[error("HTTP error: {0}")]
    Http(String),
}

#[derive(Debug, Clone)]
pub enum RouteSelection {
    Direct,
    Warp {
        id: String,
        address: std::net::SocketAddr,
    },
}

#[derive(Debug, Clone)]
pub struct EgressRouter {
    enabled: bool,
    fallback_direct: bool,
    default_route: EgressRoute,
    default_warp_id: String,
    instances: HashMap<String, WarpInstance>,
}

impl EgressRouter {
    pub fn from_hub(config: &HubConfig) -> Self {
        let instances = config
            .warp
            .instances
            .iter()
            .map(|instance| (instance.id.clone(), instance.clone()))
            .collect();
        Self {
            enabled: config.warp.enabled,
            fallback_direct: config.warp.fallback_direct,
            default_route: config.gateway.default_route,
            default_warp_id: config.gateway.default_warp_id.clone(),
            instances,
        }
    }

    pub fn new(instances: Vec<WarpInstance>, default_warp_id: String) -> Self {
        Self {
            enabled: true,
            fallback_direct: true,
            default_route: EgressRoute::Auto,
            default_warp_id,
            instances: instances
                .into_iter()
                .map(|instance| (instance.id.clone(), instance))
                .collect(),
        }
    }

    pub fn select(
        &self,
        route: EgressRoute,
        warp_id: Option<&str>,
    ) -> Result<RouteSelection, EgressError> {
        match route {
            EgressRoute::Direct => Ok(RouteSelection::Direct),
            EgressRoute::Warp => {
                let id = warp_id.unwrap_or(&self.default_warp_id);
                self.warp(id)
            }
            EgressRoute::Auto => match self.default_route {
                EgressRoute::Direct => Ok(RouteSelection::Direct),
                EgressRoute::Warp => self.warp(warp_id.unwrap_or(&self.default_warp_id)),
                EgressRoute::Auto => match self.warp(warp_id.unwrap_or(&self.default_warp_id)) {
                    Ok(selection) => Ok(selection),
                    Err(error) if self.fallback_direct => {
                        tracing::debug!(error = %error, "auto route falling back to direct");
                        Ok(RouteSelection::Direct)
                    }
                    Err(error) => Err(error),
                },
            },
        }
    }

    fn warp(&self, id: &str) -> Result<RouteSelection, EgressError> {
        if !self.enabled {
            return Err(EgressError::RouteUnavailable(
                "WARP is disabled".to_string(),
            ));
        }
        let instance = self
            .instances
            .get(id)
            .ok_or_else(|| EgressError::RouteUnavailable(format!("unknown WARP instance {id}")))?;
        if !instance.enabled {
            return Err(EgressError::RouteUnavailable(format!(
                "WARP instance {id} is disabled"
            )));
        }
        let address = format!("{}:{}", instance.host, instance.port)
            .parse()
            .map_err(|error| {
                EgressError::RouteUnavailable(format!("invalid WARP endpoint: {error}"))
            })?;
        Ok(RouteSelection::Warp {
            id: id.to_string(),
            address,
        })
    }
}

#[derive(Debug, Clone)]
pub struct EgressRequest {
    pub method: Method,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Bytes,
    pub route: EgressRoute,
    pub warp_id: Option<String>,
    pub timeout: Duration,
}

impl EgressRequest {
    pub fn new(method: Method, url: impl Into<String>) -> Self {
        Self {
            method,
            url: url.into(),
            headers: Vec::new(),
            body: Bytes::new(),
            route: EgressRoute::Direct,
            warp_id: None,
            timeout: Duration::from_secs(300),
        }
    }

    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    pub fn body(mut self, body: impl Into<Bytes>) -> Self {
        self.body = body.into();
        self
    }

    pub fn route(mut self, route: EgressRoute, warp_id: Option<String>) -> Self {
        self.route = route;
        self.warp_id = warp_id;
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

pub struct EgressResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Incoming,
}

impl std::fmt::Debug for EgressResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EgressResponse")
            .field("status", &self.status)
            .field("headers", &self.headers)
            .finish_non_exhaustive()
    }
}

pub struct EgressClient {
    router: std::sync::RwLock<EgressRouter>,
    tls: TlsConnector,
    user_agent: HeaderValue,
    h2_pool: tokio::sync::Mutex<HashMap<String, http2::SendRequest<Full<Bytes>>>>,
}

impl EgressClient {
    pub fn new(router: EgressRouter) -> Result<Self, EgressError> {
        // both ring and aws-lc-rs are in the tree; pin ring so the default is deterministic.
        install_ring_provider();
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let provider = {
            #[allow(deprecated)]
            Arc::new(rustls::crypto::ring::default_provider())
        };
        let mut config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|error| EgressError::Tls(error.to_string()))?
            .with_root_certificates(roots)
            .with_no_client_auth();
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        Ok(Self {
            router: std::sync::RwLock::new(router),
            tls: TlsConnector::from(Arc::new(config)),
            user_agent: HeaderValue::from_static("astral-hub/0.1"),
            h2_pool: tokio::sync::Mutex::new(HashMap::new()),
        })
    }

    pub fn from_hub(config: &HubConfig) -> Result<Self, EgressError> {
        Self::new(EgressRouter::from_hub(config))
    }

    /// update routing in place without tearing down the connection pool.
    pub fn update_from_hub(&self, config: &HubConfig) {
        let next = EgressRouter::from_hub(config);
        match self.router.write() {
            Ok(mut guard) => *guard = next,
            Err(poisoned) => *poisoned.into_inner() = next,
        }
    }

    pub fn router(&self) -> EgressRouter {
        match self.router.read() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    pub async fn send(&self, request: EgressRequest) -> Result<EgressResponse, EgressError> {
        let url =
            Url::parse(&request.url).map_err(|error| EgressError::InvalidUrl(error.to_string()))?;
        let host = url
            .host_str()
            .ok_or_else(|| EgressError::InvalidUrl("URL has no host".to_string()))?;
        // https everywhere except http loopback: local servers run http without a cert.
        let loopback = host.eq_ignore_ascii_case("localhost")
            || host == "::1"
            || url
                .host()
                .map(|h| match h {
                    url::Host::Ipv4(ip) => ip.is_loopback(),
                    url::Host::Ipv6(ip) => ip.is_loopback(),
                    url::Host::Domain(_) => false,
                })
                .unwrap_or(false);
        if url.scheme() != "https" && !(url.scheme() == "http" && loopback) {
            return Err(EgressError::InvalidUrl(
                "only https is supported (http allowed only for loopback)".to_string(),
            ));
        }
        if is_opencode(host) {
            return Err(EgressError::OpencodeBlocked);
        }
        let port = url.port_or_known_default().unwrap_or(443);
        let selection = {
            let router = match self.router.read() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            router.select(request.route, request.warp_id.as_deref())?
        };
        let target = format!("{host}:{port}");
        let host_header = if port == 443 {
            host.to_string()
        } else {
            target.clone()
        };
        let origin = url.to_string();
        let path = match url.query() {
            Some(query) => format!("{}?{query}", url.path()),
            None => url.path().to_string(),
        };
        let mut headers = HeaderMap::new();
        for (name, value) in &request.headers {
            let name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|error| EgressError::InvalidHeader(error.to_string()))?;
            let value = HeaderValue::from_str(value)
                .map_err(|error| EgressError::InvalidHeader(error.to_string()))?;
            headers.append(name, value);
        }
        if !headers.contains_key(HOST) {
            headers.insert(
                HOST,
                HeaderValue::from_str(&host_header)
                    .map_err(|error| EgressError::InvalidHeader(error.to_string()))?,
            );
        }
        if !headers.contains_key(USER_AGENT) {
            headers.insert(USER_AGENT, self.user_agent.clone());
        }
        let body = request.body;
        let pool_key = format!(
            "{}|{}|{}",
            target,
            match &selection {
                RouteSelection::Direct => "direct",
                RouteSelection::Warp { id, .. } => id.as_str(),
            },
            request.method.as_str()
        );

        // keep h2 warm; a cold tls+connect per chat dominates first-token latency.
        let pooled = { self.h2_pool.lock().await.remove(&pool_key) };
        if let Some(mut sender) = pooled {
            let upstream = h2_request(&origin, &request.method, &headers, body.clone())?;
            match tokio::time::timeout(request.timeout, sender.send_request(upstream)).await {
                Ok(Ok(response)) => {
                    self.h2_pool.lock().await.insert(pool_key.clone(), sender);
                    return Ok(split_response(response));
                }
                _ => {
                    tracing::debug!("h2 pooled connection closed; reconnecting");
                }
            }
        }

        let tcp: TcpStream = tokio::time::timeout(CONNECT_TIMEOUT, async {
            match selection {
                RouteSelection::Direct => {
                    Ok::<TcpStream, EgressError>(connect_host(host, port).await?)
                }
                RouteSelection::Warp { address, .. } => {
                    let tcp = TcpStream::connect(address).await?;
                    Ok::<TcpStream, EgressError>(connect_tunnel(tcp, &target).await?)
                }
            }
        })
        .await
        .map_err(|_| {
            EgressError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "connect timed out",
            ))
        })??;
        tcp.set_nodelay(true)?;
        // plain http (loopback only, validated above): no tls, http/1.1 direct.
        if url.scheme() == "http" {
            let io = TokioIo::new(tcp);
            let (mut sender, connection) =
                tokio::time::timeout(CONNECT_TIMEOUT, http1::handshake(io))
                    .await
                    .map_err(|_| EgressError::Http("HTTP/1.1 handshake timed out".to_string()))?
                    .map_err(|error| EgressError::Http(error.to_string()))?;
            tokio::spawn(async move {
                if let Err(error) = connection.await {
                    tracing::debug!(error = %error, "egress loopback connection closed");
                }
            });
            let upstream = h1_request(&path, &request.method, &headers, body)?;
            let response = tokio::time::timeout(request.timeout, sender.send_request(upstream))
                .await
                .map_err(|_| EgressError::Http("request timed out".to_string()))?
                .map_err(|error| EgressError::Http(error.to_string()))?;
            return Ok(split_response(response));
        }
        let server_name = ServerName::try_from(host.to_string())
            .map_err(|error| EgressError::Tls(format!("invalid server name: {error}")))?;
        let tls: TlsStream<TcpStream> =
            tokio::time::timeout(CONNECT_TIMEOUT, self.tls.connect(server_name, tcp))
                .await
                .map_err(|_| EgressError::Tls("TLS handshake timed out".to_string()))?
                .map_err(|error| EgressError::Tls(error.to_string()))?;
        let is_h2 = tls.get_ref().1.alpn_protocol() == Some(b"h2");
        let io = TokioIo::new(tls);

        if is_h2 {
            let (mut sender, connection) =
                tokio::time::timeout(CONNECT_TIMEOUT, http2::handshake(TokioExecutor::new(), io))
                    .await
                    .map_err(|_| EgressError::Http("HTTP/2 handshake timed out".to_string()))?
                    .map_err(|error| EgressError::Http(error.to_string()))?;
            tokio::spawn(async move {
                if let Err(error) = connection.await {
                    tracing::debug!(error = %error, "egress h2 connection closed");
                }
            });
            let upstream = h2_request(&origin, &request.method, &headers, body)?;
            let response = tokio::time::timeout(request.timeout, sender.send_request(upstream))
                .await
                .map_err(|_| EgressError::Http("request timed out".to_string()))?
                .map_err(|error| EgressError::Http(error.to_string()))?;
            self.h2_pool.lock().await.insert(pool_key, sender);
            return Ok(split_response(response));
        }

        let (mut sender, connection) = tokio::time::timeout(CONNECT_TIMEOUT, http1::handshake(io))
            .await
            .map_err(|_| EgressError::Http("HTTP/1.1 handshake timed out".to_string()))?
            .map_err(|error| EgressError::Http(error.to_string()))?;
        tokio::spawn(async move {
            if let Err(error) = connection.await {
                tracing::debug!(error = %error, "egress connection closed");
            }
        });
        let upstream = h1_request(&path, &request.method, &headers, body)?;
        let response = tokio::time::timeout(request.timeout, sender.send_request(upstream))
            .await
            .map_err(|_| EgressError::Http("request timed out".to_string()))?
            .map_err(|error| EgressError::Http(error.to_string()))?;
        Ok(split_response(response))
    }
}

async fn connect_host(host: &str, port: u16) -> std::io::Result<TcpStream> {
    let addresses: Vec<std::net::SocketAddr> = lookup_host((host, port)).await?.collect();
    let mut ordered = Vec::with_capacity(addresses.len());
    ordered.extend(addresses.iter().copied().filter(|addr| addr.is_ipv4()));
    ordered.extend(addresses.iter().copied().filter(|addr| addr.is_ipv6()));
    let mut last = None;
    for address in ordered {
        match TcpStream::connect(address).await {
            Ok(stream) => return Ok(stream),
            Err(error) => last = Some(error),
        }
    }
    Err(last.unwrap_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::NotFound, "host has no addresses")
    }))
}

fn h1_request(
    uri: &str,
    method: &Method,
    headers: &HeaderMap,
    body: Bytes,
) -> Result<hyper::Request<Full<Bytes>>, EgressError> {
    let mut builder = hyper::Request::builder()
        .method(method.clone())
        .uri(uri)
        .version(hyper::Version::HTTP_11);
    for (name, value) in headers {
        builder = builder.header(name, value);
    }
    builder
        .body(Full::new(body))
        .map_err(|error| EgressError::Http(error.to_string()))
}

fn h2_request(
    uri: &str,
    method: &Method,
    headers: &HeaderMap,
    body: Bytes,
) -> Result<hyper::Request<Full<Bytes>>, EgressError> {
    let mut builder = hyper::Request::builder()
        .method(method.clone())
        .uri(uri)
        .version(hyper::Version::HTTP_2);
    for (name, value) in headers {
        if name == HOST {
            continue;
        }
        builder = builder.header(name, value);
    }
    builder
        .body(Full::new(body))
        .map_err(|error| EgressError::Http(error.to_string()))
}

fn split_response(response: hyper::Response<Incoming>) -> EgressResponse {
    let (parts, body) = response.into_parts();
    EgressResponse {
        status: parts.status,
        headers: parts.headers,
        body,
    }
}

fn is_opencode(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    host == "opencode.ai" || host.ends_with(".opencode.ai")
}

async fn connect_tunnel(mut stream: TcpStream, target: &str) -> Result<TcpStream, EgressError> {
    let request = format!(
        "CONNECT {target} HTTP/1.1\r\nHost: {target}\r\nProxy-Connection: keep-alive\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await?;
    let mut buffer = Vec::with_capacity(512);
    let mut chunk = [0u8; 512];
    loop {
        if buffer.len() > 16 * 1024 {
            return Err(EgressError::Proxy("CONNECT reply too large".to_string()));
        }
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Err(EgressError::Proxy(
                "proxy closed before CONNECT reply".to_string(),
            ));
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(end) = find_headers_end(&buffer) {
            let head = String::from_utf8_lossy(&buffer[..end]);
            let status = head.lines().next().unwrap_or_default();
            let code = status.split_whitespace().nth(1).unwrap_or_default();
            if code != "200" {
                return Err(EgressError::Proxy(format!("proxy returned {status}")));
            }
            if end != buffer.len() {
                return Err(EgressError::Proxy(
                    "proxy sent unexpected bytes after CONNECT".to_string(),
                ));
            }
            return Ok(stream);
        }
    }
}

fn find_headers_end(buffer: &[u8]) -> Option<usize> {
    buffer
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|index| index + 4)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    fn warp(id: &str, port: u16) -> WarpInstance {
        WarpInstance {
            id: id.to_string(),
            label: id.to_string(),
            enabled: true,
            host: "127.0.0.1".to_string(),
            port,
            manage: false,
            auto_start: false,
        }
    }

    #[test]
    fn strict_warp_route_never_falls_back_and_auto_can() {
        let router = EgressRouter::new(vec![warp("warp-1", 40000)], "warp-1".to_string());
        let direct = router
            .select(EgressRoute::Warp, Some("missing"))
            .expect_err("strict");
        assert!(direct.to_string().contains("unknown WARP"));
        assert!(matches!(
            router.select(EgressRoute::Auto, Some("warp-1")).unwrap(),
            RouteSelection::Warp { .. }
        ));
        assert!(matches!(
            router.select(EgressRoute::Auto, Some("missing")).unwrap(),
            RouteSelection::Direct
        ));
    }

    #[test]
    fn auto_respects_gateway_default_route() {
        let mut config = HubConfig::default();
        config.gateway.default_route = EgressRoute::Warp;
        config.gateway.default_warp_id = "warp-1".to_string();
        let router = EgressRouter::from_hub(&config);
        assert!(matches!(
            router.select(EgressRoute::Auto, None).unwrap(),
            RouteSelection::Warp { .. }
        ));

        config.warp.enabled = false;
        let router = EgressRouter::from_hub(&config);
        assert!(router.select(EgressRoute::Auto, None).is_err());

        config.gateway.default_route = EgressRoute::Direct;
        let router = EgressRouter::from_hub(&config);
        assert!(matches!(
            router.select(EgressRoute::Auto, None).unwrap(),
            RouteSelection::Direct
        ));
    }

    #[test]
    fn opencode_hosts_are_blocked_before_tls() {
        assert!(is_opencode("opencode.ai"));
        assert!(is_opencode("api.opencode.ai"));
        assert!(!is_opencode("notopencode.ai"));
    }

    #[tokio::test]
    async fn proxy_connect_errors_are_reported() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = [0u8; 1024];
            let _ = stream.read(&mut buffer).await;
            stream
                .write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n")
                .await
                .unwrap();
        });
        let stream = TcpStream::connect(addr).await.unwrap();
        let error = connect_tunnel(stream, "example.com:443")
            .await
            .expect_err("proxy rejection");
        assert!(error.to_string().contains("502"));
    }
}
