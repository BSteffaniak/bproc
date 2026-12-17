//! Frames on the wire: a 4-byte big-endian length, then one JSON [`Frame`].

use crate::Fault;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Largest accepted frame (a full process snapshot is well below this).
pub const MAX_FRAME: usize = 64 * 1024 * 1024;

/// Sent by the client before anything else. The broker skips input until it
/// sees it, so bytes a launcher leaves on the stream (`sudo -S` reads a
/// password line from it) can never be mistaken for a frame.
pub const PREAMBLE: &[u8] = b"\0BPROC-BROKER\0";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Frame {
    /// First frame each way. `build` identifies the binary; both sides must
    /// match exactly, so a stale broker never serves a newer UI.
    Hello {
        protocol: u32,
        build: String,
    },
    Call {
        id: u64,
        name: String,
        args: Value,
    },
    Reply {
        id: u64,
        result: Result<Value, Fault>,
    },
    Open {
        id: u64,
        name: String,
        args: Value,
    },
    Control {
        id: u64,
        message: Value,
    },
    Item {
        id: u64,
        item: Value,
    },
    /// A feed ended, on its own or with an error.
    Closed {
        id: u64,
        fault: Option<Fault>,
    },
    /// The subscriber is no longer interested in a feed.
    Cancel {
        id: u64,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum WireError {
    #[error("connection closed")]
    Closed,
    #[error("frame of {0} bytes exceeds the limit")]
    TooLarge(usize),
    #[error("i/o: {0}")]
    Io(#[from] std::io::Error),
    #[error("malformed frame: {0}")]
    Malformed(#[from] serde_json::Error),
}

pub async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    frame: &Frame,
) -> Result<(), WireError> {
    let bytes = serde_json::to_vec(frame)?;
    if bytes.len() > MAX_FRAME {
        return Err(WireError::TooLarge(bytes.len()));
    }
    writer
        .write_all(&(bytes.len() as u32).to_be_bytes())
        .await?;
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}

pub async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Frame, WireError> {
    let mut length = [0u8; 4];
    match reader.read_exact(&mut length).await {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => {
            return Err(WireError::Closed);
        }
        Err(error) => return Err(error.into()),
    }
    let length = u32::from_be_bytes(length) as usize;
    if length > MAX_FRAME {
        return Err(WireError::TooLarge(length));
    }
    let mut bytes = vec![0u8; length];
    reader.read_exact(&mut bytes).await.map_err(|error| {
        if error.kind() == std::io::ErrorKind::UnexpectedEof {
            WireError::Closed
        } else {
            error.into()
        }
    })?;
    Ok(serde_json::from_slice(&bytes)?)
}

/// Discard input up to and including [`PREAMBLE`].
pub async fn skip_to_preamble<R: AsyncRead + Unpin>(reader: &mut R) -> Result<(), WireError> {
    let mut matched = 0;
    let mut byte = [0u8; 1];
    // Bounded: a launcher never leaves more than a password line behind.
    for _ in 0..64 * 1024 {
        if reader.read(&mut byte).await? == 0 {
            return Err(WireError::Closed);
        }
        if byte[0] == PREAMBLE[matched] {
            matched += 1;
            if matched == PREAMBLE.len() {
                return Ok(());
            }
        } else {
            matched = usize::from(byte[0] == PREAMBLE[0]);
        }
    }
    Err(WireError::Io(std::io::Error::other(
        "no broker preamble in the first 64 KiB",
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn frames_round_trip_and_preamble_skips_noise() {
        let (mut a, mut b) = tokio::io::duplex(1024);
        a.write_all(b"secret password\n\0BPROC").await.unwrap();
        a.write_all(PREAMBLE).await.unwrap();
        write_frame(
            &mut a,
            &Frame::Hello {
                protocol: 1,
                build: "x".into(),
            },
        )
        .await
        .unwrap();
        skip_to_preamble(&mut b).await.unwrap();
        assert!(matches!(
            read_frame(&mut b).await.unwrap(),
            Frame::Hello { protocol: 1, .. }
        ));
        drop(a);
        assert!(matches!(read_frame(&mut b).await, Err(WireError::Closed)));
    }
}
