//! The frames of the Hub–agent connection (§4 "Messages"): a 4-byte
//! big-endian length and one JSON object, at most 1 MiB. Bytes inside the
//! JSON are base64. Every control message has `type` and `id`; an answer
//! carries `re`.

use serde_json::{Map, Value, json};
use std::io;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// The version of the messages; a peer that sends another is refused.
pub const VERSION: u64 = 1;

/// The most a frame holds.
pub const MAX_FRAME: usize = 1024 * 1024;

/// The most an `env` message holds: the environment's raw values are at
/// most 1 MiB, which base64 and JSON bring to under 2 MiB. After `hello`
/// the connection reads frames up to this size, and refuses any other
/// message above [`MAX_FRAME`].
pub const MAX_ENV_FRAME: usize = 2 * 1024 * 1024;

pub const ERR_EPOCH_LOWER: &str = "agent.epoch_lower";
pub const ERR_WRONG_INSTANCE: &str = "agent.wrong_instance";
pub const ERR_BAD_MESSAGE: &str = "agent.bad_message";
pub const ERR_VERSION: &str = "agent.version";
pub const ERR_LAUNCHER_MISSING: &str = "agent.launcher_missing";
pub const ERR_NOT_READY: &str = "agent.not_ready";
pub const ERR_FINISH_FAILED: &str = "agent.finish_failed";
/// In the answer to a `relay` stream opened with `ack`: the application's
/// socket could not be opened (it is not there, is no socket, or is a
/// link, which is never followed).
pub const ERR_APP_UNREACHABLE: &str = "agent.app_unreachable";

#[derive(Debug)]
pub enum ProtoError {
    /// The stream ended between frames.
    Eof,
    Io(io::Error),
    /// A frame claims more than [`MAX_FRAME`].
    TooLarge(usize),
    /// Not one JSON object.
    Bad(String),
}

impl std::fmt::Display for ProtoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProtoError::Eof => f.write_str("end of stream"),
            ProtoError::Io(e) => write!(f, "{e}"),
            ProtoError::TooLarge(n) => {
                write!(f, "a frame of {n} bytes is above the limit of {MAX_FRAME}")
            }
            ProtoError::Bad(m) => f.write_str(m),
        }
    }
}

impl From<io::Error> for ProtoError {
    fn from(e: io::Error) -> Self {
        ProtoError::Io(e)
    }
}

/// Reads one frame's raw bytes. The length is judged before anything is
/// allocated for it.
pub async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> Result<Vec<u8>, ProtoError> {
    read_frame_max(r, MAX_FRAME).await
}

/// As [`read_frame`], with another limit.
pub async fn read_frame_max<R: AsyncRead + Unpin>(
    r: &mut R,
    max: usize,
) -> Result<Vec<u8>, ProtoError> {
    let mut h = [0u8; 4];
    let mut got = 0;
    while got < 4 {
        let n = r.read(&mut h[got..]).await?;
        if n == 0 {
            return Err(if got == 0 {
                ProtoError::Eof
            } else {
                ProtoError::Io(io::ErrorKind::UnexpectedEof.into())
            });
        }
        got += n;
    }
    let len = u32::from_be_bytes(h) as usize;
    if len > max {
        return Err(ProtoError::TooLarge(len));
    }
    let mut buf = Vec::new();
    let n = r.take(len as u64).read_to_end(&mut buf).await?;
    if n != len {
        return Err(ProtoError::Io(io::ErrorKind::UnexpectedEof.into()));
    }
    Ok(buf)
}

/// Reads one message: a frame that is one JSON object.
pub async fn read_msg<R: AsyncRead + Unpin>(r: &mut R) -> Result<Map<String, Value>, ProtoError> {
    read_msg_max(r, MAX_FRAME).await.map(|(m, _)| m)
}

/// As [`read_msg`], with another limit; also returns the frame's size.
/// The bytes read are cleared once parsed: an environment passes here.
pub async fn read_msg_max<R: AsyncRead + Unpin>(
    r: &mut R,
    max: usize,
) -> Result<(Map<String, Value>, usize), ProtoError> {
    let mut buf = read_frame_max(r, max).await?;
    let n = buf.len();
    let parsed = serde_json::from_slice::<Value>(&buf);
    zeroize::Zeroize::zeroize(&mut buf);
    match parsed {
        Ok(Value::Object(m)) => Ok((m, n)),
        Ok(_) => Err(ProtoError::Bad("a frame is one JSON object".into())),
        Err(e) => Err(ProtoError::Bad(format!("not JSON: {e}"))),
    }
}

pub async fn write_msg<W: AsyncWrite + Unpin>(w: &mut W, v: &Value) -> Result<(), ProtoError> {
    let body = serde_json::to_vec(v).map_err(|e| ProtoError::Bad(e.to_string()))?;
    if body.len() > MAX_FRAME {
        return Err(ProtoError::TooLarge(body.len()));
    }
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(&body);
    w.write_all(&out).await?;
    w.flush().await?;
    Ok(())
}

/// An `error` message.
pub fn error_msg(code: &str, message: &str, re: Option<u64>) -> Value {
    let mut v = json!({"type": "error", "code": code, "message": message});
    if let Some(re) = re {
        v["re"] = json!(re);
    }
    v
}

/// An `ok` answer.
pub fn ok_msg(re: u64) -> Value {
    json!({"type": "ok", "re": re})
}
