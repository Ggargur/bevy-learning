//! Server-client messaging system.
//!
//! - **TCP**: reliable game state (handshake, join/leave, match state).
//! - **UDP**: per-tick gameplay data (client inputs, server snapshots).
//! - **Rollback**: client-side prediction + reconciliation with the server's
//!   authoritative state.
//!
//! All I/O is non-blocking `std::net`. The server binary (`src/bin/server.rs`)
//! uses only [`server::NetServerPlugin`]; the client uses [`client::NetClientPlugin`].
//!
//! wasm note: `std::net` compiles on `wasm32-unknown-unknown` but fails at runtime,
//! so web builds keep compiling but have no working multiplayer.

pub mod client;
pub mod protocol;
pub mod server;
pub mod session;
pub mod shared;
pub mod transport;

use serde::Serialize;
use std::io::{self, Read, Write};
use std::net::TcpStream;

/// Maximum accepted size of a TCP frame. Guards against corrupted streams.
const MAX_FRAME_LEN: usize = 64 * 1024;

/// Serializes `msg` (postcard) and writes a frame with a `u32` LE length prefix.
///
/// Messages are tiny, so we treat `WouldBlock` on write as a disconnect
/// instead of maintaining a send queue (a deliberate simplification).
pub fn write_frame<T: Serialize>(stream: &mut TcpStream, msg: &T) -> io::Result<()> {
    let payload = postcard::to_allocvec(msg)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    write_payload(stream, &payload)
}

/// Writes an already-serialized payload as a length-prefixed frame.
///
/// The transport layer works with raw bytes; serialization of protocol messages
/// is the caller's (session layer's) concern.
pub fn write_payload(stream: &mut TcpStream, payload: &[u8]) -> io::Result<()> {
    let len = payload.len() as u32;
    stream.write_all(&len.to_le_bytes())?;
    stream.write_all(payload)?;
    Ok(())
}

/// Reads available bytes from a non-blocking socket into `buf` and extracts all
/// complete frames (postcard payloads, without the length prefix).
///
/// Returns `Ok(None)` if the peer closed the connection (EOF). `WouldBlock` is not
/// an error: it just means there is no more data at the moment.
pub fn drain_frames(stream: &mut TcpStream, buf: &mut Vec<u8>) -> io::Result<Option<Vec<Vec<u8>>>> {
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => return Ok(None), // peer closed
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }

    let mut frames = Vec::new();
    loop {
        if buf.len() < 4 {
            break;
        }
        let len = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
        if len > MAX_FRAME_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "frame exceeds maximum size",
            ));
        }
        if buf.len() < 4 + len {
            break; // frame still incomplete
        }
        let payload = buf[4..4 + len].to_vec();
        buf.drain(..4 + len);
        frames.push(payload);
    }
    Ok(Some(frames))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::protocol::{ClientTcp, PROTOCOL_VERSION};

    /// Builds a length-prefixed frame from a message (no socket).
    fn frame_bytes<T: Serialize>(msg: &T) -> Vec<u8> {
        let payload = postcard::to_allocvec(msg).unwrap();
        let mut out = (payload.len() as u32).to_le_bytes().to_vec();
        out.extend_from_slice(&payload);
        out
    }

    /// Frame extraction from a buffer, replicating the logic of `drain_frames`
    /// without depending on a real socket (the I/O part is trivial; what matters is
    /// parsing partial/multiple frames).
    fn extract(buf: &mut Vec<u8>) -> Vec<Vec<u8>> {
        let mut frames = Vec::new();
        loop {
            if buf.len() < 4 {
                break;
            }
            let len = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
            if buf.len() < 4 + len {
                break;
            }
            frames.push(buf[4..4 + len].to_vec());
            buf.drain(..4 + len);
        }
        frames
    }

    #[test]
    fn splits_multiple_frames() {
        let mut buf = frame_bytes(&ClientTcp::Hello {
            protocol: PROTOCOL_VERSION,
        });
        buf.extend(frame_bytes(&ClientTcp::Bye));
        let frames = extract(&mut buf);
        assert_eq!(frames.len(), 2);
        assert!(buf.is_empty());
        let m0: ClientTcp = postcard::from_bytes(&frames[0]).unwrap();
        assert!(matches!(m0, ClientTcp::Hello { .. }));
        let m1: ClientTcp = postcard::from_bytes(&frames[1]).unwrap();
        assert!(matches!(m1, ClientTcp::Bye));
    }

    #[test]
    fn handles_partial_frame() {
        let full = frame_bytes(&ClientTcp::Hello {
            protocol: PROTOCOL_VERSION,
        });
        // Deliver everything but the last byte: no complete frame yet.
        let mut buf = full[..full.len() - 1].to_vec();
        assert_eq!(extract(&mut buf).len(), 0);
        // The final byte arrives: the frame completes.
        buf.push(*full.last().unwrap());
        assert_eq!(extract(&mut buf).len(), 1);
        assert!(buf.is_empty());
    }
}
