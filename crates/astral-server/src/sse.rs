use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures_util::stream::{self, Stream};
use http_body_util::StreamBody;
use hyper::body::Frame;
use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode};

use crate::state::AppState;
use crate::Body;

pub fn events(state: Arc<AppState>, request: &Request<Incoming>) -> Response<Body> {
    let last_event = request
        .headers()
        .get("last-event-id")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    let receiver = state.logs.subscribe();
    let initial = if last_event.is_some() {
        "resync"
    } else {
        "state"
    };
    let stream = event_stream(state, receiver, initial);
    let body = Body::new(StreamBody::new(stream));
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-cache")
        .header("connection", "keep-alive")
        .header("x-accel-buffering", "no")
        .body(body)
        .expect("valid response")
}

struct EventState {
    state: Arc<AppState>,
    receiver: tokio::sync::broadcast::Receiver<astral_runtime::Event>,
    heartbeat: tokio::time::Interval,
    initial: Option<&'static str>,
}

fn event_stream(
    state: Arc<AppState>,
    receiver: tokio::sync::broadcast::Receiver<astral_runtime::Event>,
    initial: &'static str,
) -> impl Stream<Item = Result<Frame<Bytes>, std::io::Error>> {
    let mut heartbeat = tokio::time::interval(Duration::from_secs(15));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    stream::unfold(
        EventState {
            state,
            receiver,
            heartbeat,
            initial: Some(initial),
        },
        |mut current| async move {
            if let Some(initial) = current.initial.take() {
                let value = crate::admin::state_json(&current.state).await;
                let data = serde_json::to_string(&value).unwrap_or_else(|_| "{}".to_string());
                return Some((
                    Ok(Frame::data(Bytes::from(format!(
                        "event: {initial}\ndata: {data}\n\n"
                    )))),
                    current,
                ));
            }
            tokio::select! {
                _ = current.heartbeat.tick() => {
                    Some((Ok(Frame::data(Bytes::from_static(b": heartbeat\n\n"))), current))
                }
                received = current.receiver.recv() => {
                    match received {
                        Ok(event) => {
                            let data = serde_json::to_string(&event.data).unwrap_or_else(|_| "{}".to_string());
                            let payload = format!(
                                "event: {}\nid: {}\ndata: {}\n\n",
                                event.kind, event.id, data
                            );
                            Some((Ok(Frame::data(Bytes::from(payload))), current))
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                            let value = crate::admin::state_json(&current.state).await;
                            let data = serde_json::to_string(&value).unwrap_or_else(|_| "{}".to_string());
                            Some((Ok(Frame::data(Bytes::from(format!(
                                "event: resync\ndata: {{\"skipped\":{skipped},\"state\":{data}}}\n\n"
                            )))), current))
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => None,
                    }
                }
            }
        },
    )
}
