use std::fmt;

use bytes::{Bytes, BytesMut};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const PROTOCOL_VERSION: u8 = 1;
pub const MAX_FRAME: usize = 1024 * 1024;
pub const BODY_CHUNK: usize = 64 * 1024;
pub const DEFAULT_BRIDGE_CONCURRENCY: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    Hello = 0x01,
    ReqHead = 0x02,
    ReqBody = 0x03,
    ReqEnd = 0x04,
    Cancel = 0x05,
    Ping = 0x06,
    ResHead = 0x10,
    ResBody = 0x11,
    ResEnd = 0x12,
    Error = 0x13,
    Pong = 0x14,
}

impl Kind {
    pub fn from_byte(value: u8) -> Option<Self> {
        Some(match value {
            0x01 => Self::Hello,
            0x02 => Self::ReqHead,
            0x03 => Self::ReqBody,
            0x04 => Self::ReqEnd,
            0x05 => Self::Cancel,
            0x06 => Self::Ping,
            0x10 => Self::ResHead,
            0x11 => Self::ResBody,
            0x12 => Self::ResEnd,
            0x13 => Self::Error,
            0x14 => Self::Pong,
            _ => return None,
        })
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::Hello => "HELLO",
            Self::ReqHead => "REQ_HEAD",
            Self::ReqBody => "REQ_BODY",
            Self::ReqEnd => "REQ_END",
            Self::Cancel => "CANCEL",
            Self::Ping => "PING",
            Self::ResHead => "RES_HEAD",
            Self::ResBody => "RES_BODY",
            Self::ResEnd => "RES_END",
            Self::Error => "ERROR",
            Self::Pong => "PONG",
        };
        f.write_str(name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub kind: Kind,
    pub payload: Bytes,
}

#[derive(Debug, Error)]
pub enum FrameError {
    #[error("bridge I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("protocol: {0}")]
    Protocol(String),
    #[error("frame kind is unknown: {0:#04x}")]
    UnknownKind(u8),
}

impl Frame {
    pub fn new(kind: Kind, payload: impl Into<Bytes>) -> Result<Self, FrameError> {
        let payload = payload.into();
        if 1 + payload.len() > MAX_FRAME {
            return Err(FrameError::Protocol(format!(
                "{} payload exceeds {} bytes",
                kind,
                MAX_FRAME - 1
            )));
        }
        Ok(Self { kind, payload })
    }

    pub fn json<T: Serialize>(kind: Kind, value: &T) -> Result<Self, FrameError> {
        let payload = serde_json::to_vec(value)
            .map_err(|error| FrameError::Protocol(format!("json encode: {error}")))?;
        Self::new(kind, payload)
    }

    pub fn encode(&self) -> Result<Bytes, FrameError> {
        if self.payload.len() + 1 > MAX_FRAME {
            return Err(FrameError::Protocol("frame too large".to_string()));
        }
        let mut out = BytesMut::with_capacity(5 + self.payload.len());
        out.extend_from_slice(&((self.payload.len() + 1) as u32).to_be_bytes());
        out.extend_from_slice(&[self.kind as u8]);
        out.extend_from_slice(&self.payload);
        Ok(out.freeze())
    }

    pub fn decode(payload: &[u8]) -> Result<Self, FrameError> {
        let (kind, body) = payload
            .split_first()
            .ok_or_else(|| FrameError::Protocol("empty frame payload".to_string()))?;
        let kind = Kind::from_byte(*kind).ok_or(FrameError::UnknownKind(*kind))?;
        Ok(Self {
            kind,
            payload: Bytes::copy_from_slice(body),
        })
    }
}

/// read one frame; `None` means a clean eof before a new frame.
pub async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Option<Frame>, FrameError> {
    let mut length = [0u8; 4];
    let first = reader.read(&mut length[..1]).await?;
    if first == 0 {
        return Ok(None);
    }
    reader.read_exact(&mut length[1..]).await?;
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 {
        return Err(FrameError::Protocol("frame_len=0".to_string()));
    }
    if length > MAX_FRAME {
        return Err(FrameError::Protocol(format!(
            "frame_len={length} exceeds {MAX_FRAME}"
        )));
    }
    let mut data = vec![0u8; length];
    reader.read_exact(&mut data).await?;
    Ok(Some(Frame::decode(&data)?))
}

pub async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    frame: &Frame,
) -> Result<(), FrameError> {
    writer.write_all(&frame.encode()?).await?;
    writer.flush().await?;
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hello {
    pub v: u8,
    pub token: String,
    pub max_frame: usize,
    #[serde(default)]
    pub max_concurrency: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HelloAck {
    pub v: u8,
    pub ok: bool,
    #[serde(default)]
    pub max_concurrency: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestHead {
    pub id: u64,
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_len: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponseHead {
    pub id: u64,
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub has_body: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorPayload {
    pub id: u64,
    pub message: String,
    pub kind: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Cancel {
    pub id: u64,
}

/// body frames carry an explicit request id so one socket can multiplex.
pub fn body_frame(kind: Kind, id: u64, chunk: &[u8]) -> Result<Frame, FrameError> {
    if chunk.len() > BODY_CHUNK {
        return Err(FrameError::Protocol(format!(
            "body chunk exceeds {BODY_CHUNK} bytes"
        )));
    }
    let mut payload = Vec::with_capacity(8 + chunk.len());
    payload.extend_from_slice(&id.to_be_bytes());
    payload.extend_from_slice(chunk);
    Frame::new(kind, payload)
}

pub fn end_frame(kind: Kind, id: u64) -> Result<Frame, FrameError> {
    Frame::new(kind, id.to_be_bytes().to_vec())
}

pub fn split_id(payload: &[u8]) -> Result<(u64, &[u8]), FrameError> {
    if payload.len() < 8 {
        return Err(FrameError::Protocol(
            "body frame is missing its request id".to_string(),
        ));
    }
    let id = u64::from_be_bytes(payload[..8].try_into().expect("checked length"));
    Ok((id, &payload[8..]))
}

pub fn only_id(payload: &[u8]) -> Result<u64, FrameError> {
    if payload.len() != 8 {
        return Err(FrameError::Protocol(
            "end frame must contain exactly one request id".to_string(),
        ));
    }
    Ok(u64::from_be_bytes(
        payload.try_into().expect("checked length"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::duplex;

    #[tokio::test]
    async fn frames_round_trip_and_partial_reads_wait() {
        let (mut left, mut right) = duplex(1024);
        let frame = Frame::new(Kind::ResBody, Bytes::from_static(b"hello")).unwrap();
        let encoded = frame.encode().unwrap();
        let writer = tokio::spawn(async move {
            left.write_all(&encoded[..3]).await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            left.write_all(&encoded[3..]).await.unwrap();
        });
        let got = read_frame(&mut right).await.unwrap().unwrap();
        writer.await.unwrap();
        assert_eq!(got.kind, Kind::ResBody);
        assert_eq!(&got.payload[..], b"hello");
    }

    #[tokio::test]
    async fn zero_and_oversized_frames_are_rejected() {
        let (mut left, mut right) = duplex(64);
        left.write_all(&0u32.to_be_bytes()).await.unwrap();
        assert!(read_frame(&mut right).await.is_err());

        let (mut left, mut right) = duplex(64);
        left.write_all(&((MAX_FRAME as u32) + 1).to_be_bytes())
            .await
            .unwrap();
        assert!(read_frame(&mut right).await.is_err());
    }
}
