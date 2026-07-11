//! Layer 1 — transport (byte pipe).
//!
//! Owns the sockets, TCP framing, and the artificial-latency queue. It deals only
//! in raw bytes and connection identifiers; it knows nothing about players, the
//! protocol messages, or the simulation. Serialization is the session layer's job.
//!
//! The server and client have asymmetric needs (one listener multiplexing many
//! connections vs. a single connection), so each gets its own type.

use bevy::prelude::*;
use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::time::{Duration, Instant};

use crate::net::{drain_frames, write_payload};

/// Transport-level identifier of a TCP connection. Distinct from `PlayerId`:
/// a connection exists before it has a player (pre-handshake) and the session
/// layer owns the mapping between the two.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct ConnId(pub u32);

/// Something the transport observed since the last poll. Raw bytes only.
pub enum TransportEvent {
    /// A new TCP connection was accepted.
    Connected(ConnId),
    /// A complete TCP frame payload arrived on a connection.
    Message(ConnId, Vec<u8>),
    /// A TCP connection closed (EOF or error).
    Disconnected(ConnId),
    /// A UDP datagram arrived from `addr`.
    Datagram(SocketAddr, Vec<u8>),
}

// ============================ Server ============================

struct TcpConn {
    stream: TcpStream,
    recv_buf: Vec<u8>,
}

/// Server-side transport: one TCP listener plus one UDP socket, multiplexing many
/// connections behind [`ConnId`]s.
#[derive(Resource)]
pub struct ServerTransport {
    listener: TcpListener,
    udp: UdpSocket,
    conns: HashMap<ConnId, TcpConn>,
    next_conn: u32,
}

impl ServerTransport {
    pub fn bind(tcp_addr: &str, udp_addr: &str) -> io::Result<Self> {
        let listener = TcpListener::bind(tcp_addr)?;
        listener.set_nonblocking(true)?;
        let udp = UdpSocket::bind(udp_addr)?;
        udp.set_nonblocking(true)?;
        Ok(Self {
            listener,
            udp,
            conns: HashMap::new(),
            next_conn: 0,
        })
    }

    /// The bound UDP port, reported to clients in the handshake.
    pub fn udp_port(&self) -> u16 {
        self.udp.local_addr().map(|a| a.port()).unwrap_or(0)
    }

    /// Drains everything pending: accepts new connections, reads framed TCP
    /// messages, and reads UDP datagrams. `Connected` events precede any
    /// `Message` from the same connection within a single poll.
    pub fn poll(&mut self) -> Vec<TransportEvent> {
        let mut events = Vec::new();

        loop {
            match self.listener.accept() {
                Ok((stream, addr)) => {
                    if stream.set_nonblocking(true).is_err() {
                        continue;
                    }
                    let _ = stream.set_nodelay(true);
                    let id = ConnId(self.next_conn);
                    self.next_conn += 1;
                    self.conns.insert(
                        id,
                        TcpConn {
                            stream,
                            recv_buf: Vec::new(),
                        },
                    );
                    debug!("transport: accepted {addr} as {id:?}");
                    events.push(TransportEvent::Connected(id));
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }

        let mut dead = Vec::new();
        for (id, conn) in self.conns.iter_mut() {
            match drain_frames(&mut conn.stream, &mut conn.recv_buf) {
                Ok(Some(frames)) => {
                    for f in frames {
                        events.push(TransportEvent::Message(*id, f));
                    }
                }
                Ok(None) | Err(_) => dead.push(*id),
            }
        }
        for id in dead {
            self.conns.remove(&id);
            events.push(TransportEvent::Disconnected(id));
        }

        let mut buf = [0u8; 1500];
        loop {
            match self.udp.recv_from(&mut buf) {
                Ok((n, addr)) => events.push(TransportEvent::Datagram(addr, buf[..n].to_vec())),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }

        events
    }

    /// Frames and sends a payload on a connection. Returns `false` if the write
    /// failed or the connection is unknown (the next poll will surface the drop).
    pub fn send(&mut self, id: ConnId, payload: &[u8]) -> bool {
        match self.conns.get_mut(&id) {
            Some(conn) => write_payload(&mut conn.stream, payload).is_ok(),
            None => false,
        }
    }

    /// Sends a UDP datagram to a learned address.
    pub fn send_datagram(&self, addr: SocketAddr, bytes: &[u8]) {
        let _ = self.udp.send_to(bytes, addr);
    }

    /// Forgets a connection (used when the session layer decides to drop it).
    pub fn disconnect(&mut self, id: ConnId) {
        self.conns.remove(&id);
    }
}

// ============================ Client ============================

/// Client-side transport: a single TCP connection plus a connected UDP socket.
///
/// Optionally injects artificial latency on the UDP path (env `NET_FAKE_LAG_MS`),
/// which is a transport concern and lives entirely here.
#[derive(Resource)]
pub struct ClientTransport {
    tcp: TcpStream,
    tcp_buf: Vec<u8>,
    udp: UdpSocket,
    lag_ms: u64,
    send_queue: VecDeque<(Instant, Vec<u8>)>,
    recv_queue: VecDeque<(Instant, Vec<u8>)>,
}

impl ClientTransport {
    /// Wraps already-connected, non-blocking sockets. The handshake is driven by
    /// the session layer before this is built.
    pub fn new(tcp: TcpStream, udp: UdpSocket, lag_ms: u64) -> Self {
        Self {
            tcp,
            tcp_buf: Vec::new(),
            udp,
            lag_ms,
            send_queue: VecDeque::new(),
            recv_queue: VecDeque::new(),
        }
    }

    /// Reads complete TCP frame payloads. Returns `None` if the connection closed.
    pub fn poll_tcp(&mut self) -> Option<Vec<Vec<u8>>> {
        match drain_frames(&mut self.tcp, &mut self.tcp_buf) {
            Ok(Some(frames)) => Some(frames),
            Ok(None) | Err(_) => None,
        }
    }

    /// Sends a framed payload over TCP.
    pub fn send_tcp(&mut self, payload: &[u8]) {
        let _ = write_payload(&mut self.tcp, payload);
    }

    /// Sends a UDP datagram, honoring the artificial latency.
    pub fn send_datagram(&mut self, bytes: Vec<u8>) {
        if self.lag_ms == 0 {
            let _ = self.udp.send(&bytes);
        } else {
            let at = Instant::now() + Duration::from_millis(self.lag_ms);
            self.send_queue.push_back((at, bytes));
        }
        self.flush_send();
    }

    /// Releases any queued outbound datagrams whose delay has elapsed. Safe to
    /// call every tick even with nothing to send.
    pub fn flush(&mut self) {
        self.flush_send();
    }

    fn flush_send(&mut self) {
        let now = Instant::now();
        while let Some((at, _)) = self.send_queue.front() {
            if *at <= now {
                let (_, bytes) = self.send_queue.pop_front().unwrap();
                let _ = self.udp.send(&bytes);
            } else {
                break;
            }
        }
    }

    /// Drains the UDP socket and returns the datagrams already released by the
    /// latency queue.
    pub fn poll_datagrams(&mut self) -> Vec<Vec<u8>> {
        let mut buf = [0u8; 1500];
        loop {
            match self.udp.recv(&mut buf) {
                Ok(n) => {
                    let at = if self.lag_ms == 0 {
                        Instant::now()
                    } else {
                        Instant::now() + Duration::from_millis(self.lag_ms)
                    };
                    self.recv_queue.push_back((at, buf[..n].to_vec()));
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
        let now = Instant::now();
        let mut ready = Vec::new();
        while let Some((at, _)) = self.recv_queue.front() {
            if *at <= now {
                ready.push(self.recv_queue.pop_front().unwrap().1);
            } else {
                break;
            }
        }
        ready
    }
}
