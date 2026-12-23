//! hyper gateway: openai-compatible routes, admin api, sse and metrics.

pub mod admin;
pub mod donate;
pub mod gateway;
pub mod login;
pub mod payload;
pub mod router;
pub mod sse;
pub mod state;
pub mod token;

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

pub use state::AppState;

pub type Body = BoxBody<Bytes, std::io::Error>;

pub fn full_response(status: StatusCode, body: impl Into<Bytes>) -> Response<Body> {
    Response::builder()
        .status(status)
        .body(
            Full::new(body.into())
                .map_err(|never: Infallible| match never {})
                .boxed(),
        )
        .expect("valid response")
}

pub struct GatewayServer {
    listener: TcpListener,
    state: Arc<AppState>,
}

impl GatewayServer {
    pub async fn bind(addr: SocketAddr, state: Arc<AppState>) -> std::io::Result<Self> {
        let listener = TcpListener::bind(addr).await?;
        Ok(Self { listener, state })
    }

    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    pub async fn serve(self, mut shutdown: oneshot::Receiver<()>) -> std::io::Result<()> {
        loop {
            tokio::select! {
                _ = &mut shutdown => break,
                accepted = self.listener.accept() => {
                    let (stream, peer) = accepted?;
                    let state = self.state.clone();
                    tokio::spawn(async move {
                        let io = TokioIo::new(stream);
                        let service = service_fn(move |request: Request<Incoming>| {
                            let state = state.clone();
                            async move { router::handle(state, request, peer).await }
                        });
                        if let Err(error) = http1::Builder::new()
                            .keep_alive(true)
                            .timer(TokioTimer::new())
                            .header_read_timeout(Duration::from_secs(15))
                            .serve_connection(io, service)
                            .await
                        {
                            tracing::debug!(error = %error, "gateway connection closed");
                        }
                    });
                }
            }
        }
        Ok(())
    }
}
