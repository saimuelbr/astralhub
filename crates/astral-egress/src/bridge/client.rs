use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use thiserror::Error;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, Mutex, Notify};
use tokio::time::{timeout, timeout_at, Instant};

use super::protocol::{
    body_frame, end_frame, only_id, read_frame, split_id, Cancel, ErrorPayload, Frame, FrameError,
    Hello, HelloAck, Kind, RequestHead, ResponseHead, BODY_CHUNK, MAX_FRAME, PROTOCOL_VERSION,
};

const OUTBOUND_QUEUE: usize = 256;
const EVENT_QUEUE: usize = 64;

#[derive(Debug, Error)]
pub enum BridgeError {
    #[error("bridge I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("bridge protocol: {0}")]
    Protocol(String),
    #[error("bridge timed out")]
    Timeout,
    #[error("bridge is closed")]
    Closed,
    #[error("bridge remote error ({kind}): {message}")]
    Remote { kind: String, message: String },
}

impl From<FrameError> for BridgeError {
    fn from(value: FrameError) -> Self {
        match value {
            FrameError::Io(error) => Self::Io(error),
            other => Self::Protocol(other.to_string()),
        }
    }
}

#[derive(Debug, Clone)]
pub struct BridgeRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub proxy: Option<String>,
    pub timeout: Duration,
    pub body: Option<Bytes>,
}

impl BridgeRequest {
    pub fn new(method: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            method: method.into(),
            url: url.into(),
            headers: Vec::new(),
            proxy: None,
            timeout: Duration::from_secs(300),
            body: None,
        }
    }

    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    pub fn headers(mut self, headers: Vec<(String, String)>) -> Self {
        self.headers = headers;
        self
    }

    pub fn proxy(mut self, proxy: Option<String>) -> Self {
        self.proxy = proxy;
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn body(mut self, body: impl Into<Bytes>) -> Self {
        self.body = Some(body.into());
        self
    }
}

#[derive(Debug)]
enum Event {
    Head(ResponseHead),
    Body(Bytes),
    End,
    Error(ErrorPayload),
}

pub struct BridgeResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: BridgeBody,
}

impl std::fmt::Debug for BridgeResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BridgeResponse")
            .field("status", &self.status)
            .field("headers", &self.headers)
            .field("body", &self.body)
            .finish()
    }
}

pub struct BridgeBody {
    rx: mpsc::Receiver<Event>,
    deadline: Instant,
    id: u64,
    outbound: mpsc::Sender<Bytes>,
    finished: bool,
}

impl std::fmt::Debug for BridgeBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BridgeBody")
            .field("id", &self.id)
            .field("finished", &self.finished)
            .finish_non_exhaustive()
    }
}

impl BridgeBody {
    pub async fn next_chunk(&mut self) -> Result<Option<Bytes>, BridgeError> {
        if self.finished {
            return Ok(None);
        }
        let event = match timeout_at(self.deadline, self.rx.recv()).await {
            Ok(Some(event)) => event,
            Ok(None) => {
                self.finished = true;
                return Err(BridgeError::Closed);
            }
            Err(_) => {
                self.cancel();
                self.finished = true;
                return Err(BridgeError::Timeout);
            }
        };
        match event {
            Event::Body(bytes) => Ok(Some(bytes)),
            Event::End => {
                self.finished = true;
                Ok(None)
            }
            Event::Error(error) => {
                self.finished = true;
                Err(BridgeError::Remote {
                    kind: error.kind,
                    message: error.message,
                })
            }
            Event::Head(_) => Err(BridgeError::Protocol(
                "unexpected response head while reading body".to_string(),
            )),
        }
    }

    fn cancel(&self) {
        if let Ok(frame) = Frame::json(Kind::Cancel, &Cancel { id: self.id }) {
            if let Ok(encoded) = frame.encode() {
                let _ = self.outbound.try_send(encoded);
            }
        }
    }
}

impl Drop for BridgeBody {
    fn drop(&mut self) {
        if !self.finished {
            self.cancel();
        }
    }
}

#[derive(Clone)]
pub struct BridgeClient {
    outbound: mpsc::Sender<Bytes>,
    pending: Arc<Mutex<HashMap<u64, mpsc::Sender<Event>>>>,
    next_id: Arc<AtomicU64>,
    closed: Arc<AtomicBool>,
    pong: Arc<Notify>,
}

impl std::fmt::Debug for BridgeClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BridgeClient")
            .field("closed", &self.closed.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl BridgeClient {
    pub async fn connect(addr: std::net::SocketAddr, token: String) -> Result<Self, BridgeError> {
        Self::connect_with_timeout(addr, token, Duration::from_secs(10)).await
    }

    pub async fn connect_with_timeout(
        addr: std::net::SocketAddr,
        token: String,
        handshake_timeout: Duration,
    ) -> Result<Self, BridgeError> {
        let stream = TcpStream::connect(addr).await?;
        stream.set_nodelay(true)?;
        let (read_half, write_half) = stream.into_split();
        let (outbound, outbound_rx) = mpsc::channel::<Bytes>(OUTBOUND_QUEUE);
        tokio::spawn(writer_loop(write_half, outbound_rx));

        let hello = Frame::json(
            Kind::Hello,
            &Hello {
                v: PROTOCOL_VERSION,
                token,
                max_frame: MAX_FRAME,
                max_concurrency: 512,
            },
        )?;
        outbound
            .send(hello.encode()?)
            .await
            .map_err(|_| BridgeError::Closed)?;

        let mut reader = BufReader::new(read_half);
        let ack = timeout(handshake_timeout, read_frame(&mut reader))
            .await
            .map_err(|_| BridgeError::Timeout)??
            .ok_or(BridgeError::Closed)?;
        if ack.kind != Kind::Hello {
            return Err(BridgeError::Protocol(format!(
                "expected HELLO ack, got {}",
                ack.kind
            )));
        }
        let ack: HelloAck = serde_json::from_slice(&ack.payload)
            .map_err(|error| BridgeError::Protocol(format!("invalid HELLO ack: {error}")))?;
        if !ack.ok || ack.v != PROTOCOL_VERSION {
            return Err(BridgeError::Protocol("bridge rejected HELLO".to_string()));
        }

        let pending: Arc<Mutex<HashMap<u64, mpsc::Sender<Event>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let pong = Arc::new(Notify::new());
        tokio::spawn(reader_loop(
            reader,
            pending.clone(),
            outbound.clone(),
            closed.clone(),
            pong.clone(),
        ));
        Ok(Self {
            outbound,
            pending,
            next_id: Arc::new(AtomicU64::new(1)),
            closed,
            pong,
        })
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    pub async fn ping(&self, wait: Duration) -> Result<(), BridgeError> {
        if self.is_closed() {
            return Err(BridgeError::Closed);
        }
        let notified = self.pong.notified();
        self.send(Frame::new(Kind::Ping, Bytes::new())?).await?;
        timeout(wait, notified)
            .await
            .map_err(|_| BridgeError::Timeout)?;
        Ok(())
    }

    pub async fn request(&self, request: BridgeRequest) -> Result<BridgeResponse, BridgeError> {
        if self.is_closed() {
            return Err(BridgeError::Closed);
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (event_tx, mut event_rx) = mpsc::channel(EVENT_QUEUE);
        self.pending.lock().await.insert(id, event_tx);
        let deadline = Instant::now() + request.timeout;

        let head = RequestHead {
            id,
            method: request.method.clone(),
            url: request.url.clone(),
            headers: request.headers.clone(),
            proxy: request.proxy.clone(),
            timeout_ms: Some(request.timeout.as_millis() as u64),
            body_len: request.body.as_ref().map(|body| body.len() as u64),
        };
        if let Err(error) = self.send(Frame::json(Kind::ReqHead, &head)?).await {
            self.pending.lock().await.remove(&id);
            return Err(error);
        }
        if let Some(body) = request.body {
            for chunk in body.chunks(BODY_CHUNK) {
                if let Err(error) = self.send(body_frame(Kind::ReqBody, id, chunk)?).await {
                    self.pending.lock().await.remove(&id);
                    self.cancel(id).await;
                    return Err(error);
                }
            }
        }
        if let Err(error) = self.send(end_frame(Kind::ReqEnd, id)?).await {
            self.pending.lock().await.remove(&id);
            return Err(error);
        }

        let first = match timeout_at(deadline, event_rx.recv()).await {
            Ok(Some(event)) => event,
            Ok(None) => {
                self.pending.lock().await.remove(&id);
                return Err(BridgeError::Closed);
            }
            Err(_) => {
                self.pending.lock().await.remove(&id);
                self.cancel(id).await;
                return Err(BridgeError::Timeout);
            }
        };
        match first {
            Event::Head(head) => Ok(BridgeResponse {
                status: head.status,
                headers: head.headers,
                body: BridgeBody {
                    rx: event_rx,
                    deadline,
                    id,
                    outbound: self.outbound.clone(),
                    finished: !head.has_body,
                },
            }),
            Event::Error(error) => {
                self.pending.lock().await.remove(&id);
                Err(BridgeError::Remote {
                    kind: error.kind,
                    message: error.message,
                })
            }
            _ => {
                self.pending.lock().await.remove(&id);
                self.cancel(id).await;
                Err(BridgeError::Protocol(
                    "bridge sent a body before a response head".to_string(),
                ))
            }
        }
    }

    pub async fn cancel(&self, id: u64) {
        if let Ok(frame) = Frame::json(Kind::Cancel, &Cancel { id }) {
            let _ = self.send(frame).await;
        }
    }

    async fn send(&self, frame: Frame) -> Result<(), BridgeError> {
        let encoded = frame.encode()?;
        self.outbound
            .send(encoded)
            .await
            .map_err(|_| BridgeError::Closed)
    }
}

async fn writer_loop(mut writer: tokio::net::tcp::OwnedWriteHalf, mut rx: mpsc::Receiver<Bytes>) {
    while let Some(frame) = rx.recv().await {
        if writer.write_all(&frame).await.is_err() {
            break;
        }
    }
    let _ = writer.shutdown().await;
}

async fn reader_loop(
    mut reader: BufReader<tokio::net::tcp::OwnedReadHalf>,
    pending: Arc<Mutex<HashMap<u64, mpsc::Sender<Event>>>>,
    outbound: mpsc::Sender<Bytes>,
    closed: Arc<AtomicBool>,
    pong: Arc<Notify>,
) {
    loop {
        let frame = match read_frame(&mut reader).await {
            Ok(Some(frame)) => frame,
            Ok(None) => break,
            Err(error) => {
                tracing::warn!(error = %error, "bridge reader stopped");
                break;
            }
        };
        match frame.kind {
            Kind::ResHead => {
                let head: ResponseHead = match serde_json::from_slice(&frame.payload) {
                    Ok(head) => head,
                    Err(error) => {
                        tracing::warn!(error = %error, "invalid RES_HEAD");
                        break;
                    }
                };
                let tx = pending.lock().await.get(&head.id).cloned();
                if let Some(tx) = tx {
                    let _ = tx.send(Event::Head(head)).await;
                }
            }
            Kind::ResBody => {
                let (id, chunk) = match split_id(&frame.payload) {
                    Ok(parts) => parts,
                    Err(error) => {
                        tracing::warn!(error = %error, "invalid RES_BODY");
                        break;
                    }
                };
                let tx = pending.lock().await.get(&id).cloned();
                if let Some(tx) = tx {
                    if tx
                        .send(Event::Body(Bytes::copy_from_slice(chunk)))
                        .await
                        .is_err()
                    {
                        pending.lock().await.remove(&id);
                        send_cancel(&outbound, id).await;
                    }
                }
            }
            Kind::ResEnd => match only_id(&frame.payload) {
                Ok(id) => {
                    let tx = pending.lock().await.remove(&id);
                    if let Some(tx) = tx {
                        let _ = tx.send(Event::End).await;
                    }
                }
                Err(error) => {
                    tracing::warn!(error = %error, "invalid RES_END");
                    break;
                }
            },
            Kind::Error => {
                if let Ok(error) = serde_json::from_slice::<ErrorPayload>(&frame.payload) {
                    let tx = pending.lock().await.remove(&error.id);
                    if let Some(tx) = tx {
                        let _ = tx.send(Event::Error(error)).await;
                    }
                }
            }
            Kind::Pong => pong.notify_one(),
            Kind::Hello => {}
            other => {
                tracing::warn!(kind = %other, "unexpected frame from bridge");
            }
        }
    }
    closed.store(true, Ordering::Relaxed);
    let mut all = pending.lock().await;
    for (_, tx) in all.drain() {
        let _ = tx
            .send(Event::Error(ErrorPayload {
                id: 0,
                message: "bridge connection closed".to_string(),
                kind: "bridge_closed".to_string(),
            }))
            .await;
    }
}

async fn send_cancel(outbound: &mpsc::Sender<Bytes>, id: u64) {
    if let Ok(frame) = Frame::json(Kind::Cancel, &Cancel { id }) {
        if let Ok(encoded) = frame.encode() {
            let _ = outbound.try_send(encoded);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::protocol::write_frame;
    use tokio::net::TcpListener;

    async fn fake_bridge(
        response_status: u16,
        body: &'static [u8],
        delay: Duration,
    ) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read_half, write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let mut writer = write_half;
            let hello = read_frame(&mut reader).await.unwrap().unwrap();
            assert_eq!(hello.kind, Kind::Hello);
            write_frame(
                &mut writer,
                &Frame::json(
                    Kind::Hello,
                    &HelloAck {
                        v: PROTOCOL_VERSION,
                        ok: true,
                        max_concurrency: 512,
                    },
                )
                .unwrap(),
            )
            .await
            .unwrap();
            let head = read_frame(&mut reader).await.unwrap().unwrap();
            assert_eq!(head.kind, Kind::ReqHead);
            let head: RequestHead = serde_json::from_slice(&head.payload).unwrap();
            loop {
                let frame = read_frame(&mut reader).await.unwrap().unwrap();
                if frame.kind == Kind::ReqEnd {
                    break;
                }
            }
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            write_frame(
                &mut writer,
                &Frame::json(
                    Kind::ResHead,
                    &ResponseHead {
                        id: head.id,
                        status: response_status,
                        headers: vec![
                            ("content-type".to_string(), "text/plain".to_string()),
                            ("retry-after".to_string(), "17".to_string()),
                        ],
                        has_body: true,
                    },
                )
                .unwrap(),
            )
            .await
            .unwrap();
            write_frame(
                &mut writer,
                &body_frame(Kind::ResBody, head.id, body).unwrap(),
            )
            .await
            .unwrap();
            write_frame(&mut writer, &end_frame(Kind::ResEnd, head.id).unwrap())
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
        });
        addr
    }

    #[tokio::test]
    async fn request_preserves_status_headers_and_streams_body() {
        let addr = fake_bridge(429, b"rate limited", Duration::ZERO).await;
        let client = BridgeClient::connect(addr, "token".to_string())
            .await
            .unwrap();
        let mut response = client
            .request(
                BridgeRequest::new("POST", "https://opencode.ai/inference/v1/chat/completions")
                    .header("content-type", "application/json")
                    .body(Bytes::from_static(b"{}")),
            )
            .await
            .unwrap();
        assert_eq!(response.status, 429);
        assert!(response
            .headers
            .iter()
            .any(|(name, value)| name == "retry-after" && value == "17"));
        assert_eq!(
            response.body.next_chunk().await.unwrap().unwrap(),
            Bytes::from_static(b"rate limited")
        );
        assert!(response.body.next_chunk().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn timeout_fails_without_closing_the_client() {
        let addr = fake_bridge(200, b"late", Duration::from_millis(300)).await;
        let client = BridgeClient::connect(addr, "token".to_string())
            .await
            .unwrap();
        let error = client
            .request(
                BridgeRequest::new("GET", "https://opencode.ai/")
                    .timeout(Duration::from_millis(40)),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, BridgeError::Timeout));
        assert!(!client.is_closed());
    }

    #[tokio::test]
    async fn handles_one_hundred_concurrent_requests_without_leaks() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read_half, write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let mut writer = write_half;
            let hello = read_frame(&mut reader).await.unwrap().unwrap();
            assert_eq!(hello.kind, Kind::Hello);
            write_frame(
                &mut writer,
                &Frame::json(
                    Kind::Hello,
                    &HelloAck {
                        v: PROTOCOL_VERSION,
                        ok: true,
                        max_concurrency: 512,
                    },
                )
                .unwrap(),
            )
            .await
            .unwrap();
            for _ in 0..100 {
                let head = loop {
                    let frame = read_frame(&mut reader).await.unwrap().unwrap();
                    if frame.kind == Kind::ReqHead {
                        break serde_json::from_slice::<RequestHead>(&frame.payload).unwrap();
                    }
                };
                write_frame(
                    &mut writer,
                    &Frame::json(
                        Kind::ResHead,
                        &ResponseHead {
                            id: head.id,
                            status: 200,
                            headers: Vec::new(),
                            has_body: true,
                        },
                    )
                    .unwrap(),
                )
                .await
                .unwrap();
                write_frame(
                    &mut writer,
                    &body_frame(Kind::ResBody, head.id, b"ok").unwrap(),
                )
                .await
                .unwrap();
                write_frame(&mut writer, &end_frame(Kind::ResEnd, head.id).unwrap())
                    .await
                    .unwrap();
            }
        });
        let client = BridgeClient::connect(addr, "token".to_string())
            .await
            .unwrap();
        let mut tasks = Vec::new();
        for _ in 0..100 {
            let client = client.clone();
            tasks.push(tokio::spawn(async move {
                let mut response = client
                    .request(BridgeRequest::new("GET", "https://opencode.ai/"))
                    .await
                    .unwrap();
                assert_eq!(response.status, 200);
                assert_eq!(
                    response.body.next_chunk().await.unwrap().unwrap(),
                    Bytes::from_static(b"ok")
                );
                assert!(response.body.next_chunk().await.unwrap().is_none());
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
    }
}
