//! Layer 2 — session.
//!
//! Sits between the raw byte transport and the pure simulation. It owns the
//! protocol: the handshake state machine, the `ConnId ↔ PlayerId` mapping,
//! authentication tokens, input redundancy, and idle timeouts. It serializes and
//! deserializes protocol messages.
//!
//! It talks to the simulation exclusively through Bevy **messages** (the
//! decoupling seam): inbound network traffic becomes domain messages, and domain
//! intent becomes outbound traffic. No system in this module touches the
//! simulation state, and no simulation system touches a socket.

use bevy::math::{Vec2, Vec3};
use bevy::prelude::*;
use std::collections::HashMap;
use std::io::{self, Read};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::time::{Duration, Instant};

use crate::net::protocol::{
    ClientTcp, ClientUdp, DEFAULT_TCP_PORT, INPUT_REDUNDANCY, InputCmd, PROTOCOL_VERSION, PlayerId,
    ServerTcp, ServerUdp,
};
use crate::net::transport::{ClientTransport, ConnId, ServerTransport, TransportEvent};
use crate::net::write_frame;

/// Where players spawn. A domain constant, kept here because the session announces
/// it in `PlayerJoined` before the simulation has produced a first snapshot.
const SPAWN_POS: [f32; 3] = [0.0, 0.0, 0.0];
/// Spawn yaw, announced alongside `SPAWN_POS`.
const SPAWN_YAW: f32 = 0.0;

/// Drops clients that go this long without any TCP or UDP traffic.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(5);

// ==================== Messages: server (session → simulation) ====================

/// A player finished the handshake and joined the match.
#[derive(Message)]
pub struct PlayerConnected {
    pub player: PlayerId,
}

/// A player disconnected (Bye, EOF, or timeout).
#[derive(Message)]
pub struct PlayerDisconnected {
    pub player: PlayerId,
}

/// An authenticated input arrived for `player` at its own `tick`. The redundant
/// wire window is unrolled here into one message per tick; the simulation dedups.
#[derive(Message)]
pub struct PlayerInput {
    pub player: PlayerId,
    pub tick: u32,
    pub movement: Vec2,
    pub yaw: f32,
    pub jump: bool,
}

// ==================== Messages: client ====================

/// A remote player appeared (from the initial roster or a later join).
#[derive(Message)]
pub struct RemoteJoined {
    pub player: PlayerId,
    pub pos: Vec3,
    pub yaw: f32,
}

/// A remote player left.
#[derive(Message)]
pub struct RemoteLeft {
    pub player: PlayerId,
}

/// An authoritative snapshot arrived. Carries every player, including ourself.
/// An authoritative snapshot arrived. Carries every player, including ourself:
/// `(id, position, vertical velocity, yaw, acked client tick)`.
#[derive(Message)]
pub struct SnapshotReceived {
    pub server_tick: u32,
    pub players: Vec<(PlayerId, Vec3, f32, f32, u32)>,
}

/// The connection to the server was lost.
#[derive(Message)]
pub struct ServerConnectionLost;

/// Local input produced by the prediction system for a given tick, handed to the
/// session for transmission. Redundancy is added on the way out (a reliability
/// concern owned by this layer, not by gameplay).
#[derive(Message)]
pub struct LocalInput {
    pub tick: u32,
    pub movement: Vec2,
    pub yaw: f32,
    pub jump: bool,
}

// ==================== Server state ====================

struct PlayerSession {
    conn: ConnId,
    token: u64,
    /// Learned from the first valid UDP packet.
    udp_addr: Option<SocketAddr>,
    /// Instant of the last traffic (TCP or UDP), for timeout.
    last_seen: Instant,
}

#[derive(Resource, Default)]
pub struct ServerSessions {
    players: HashMap<PlayerId, PlayerSession>,
    conn_to_player: HashMap<ConnId, PlayerId>,
    next_id: u32,
}

/// Read model of the current roster, kept up to date by the simulation and read
/// here to fill the `Welcome`/`current_players` field. Decouples the session from
/// the simulation's internal state: it depends on this contract, not on `SimState`.
#[derive(Resource, Default)]
pub struct Roster(pub Vec<(PlayerId, [f32; 3], f32)>);

// ==================== Server systems ====================

/// Translates raw transport traffic into domain messages and drives the handshake.
///
/// Runs first in the server's fixed-tick chain: everything downstream reacts to the
/// [`PlayerConnected`] / [`PlayerDisconnected`] / [`PlayerInput`] messages it emits.
pub fn server_ingest(
    mut transport: ResMut<ServerTransport>,
    mut sessions: ResMut<ServerSessions>,
    mut roster: ResMut<Roster>,
    mut connected: MessageWriter<PlayerConnected>,
    mut disconnected: MessageWriter<PlayerDisconnected>,
    mut inputs: MessageWriter<PlayerInput>,
) {
    let now = Instant::now();
    for ev in transport.poll() {
        match ev {
            TransportEvent::Connected(_) => {
                // Nothing to do until the connection sends `Hello`; unknown conns
                // are treated as pending implicitly.
            }
            TransportEvent::Disconnected(conn) => {
                if let Some(&pid) = sessions.conn_to_player.get(&conn) {
                    drop_player(&mut transport, &mut sessions, &mut disconnected, pid);
                }
            }
            TransportEvent::Message(conn, bytes) => {
                let msg = postcard::from_bytes::<ClientTcp>(&bytes);
                if let Some(&pid) = sessions.conn_to_player.get(&conn) {
                    if let Some(s) = sessions.players.get_mut(&pid) {
                        s.last_seen = now;
                    }
                    if matches!(msg, Ok(ClientTcp::Bye)) {
                        drop_player(&mut transport, &mut sessions, &mut disconnected, pid);
                    }
                } else if matches!(msg, Ok(ClientTcp::Hello { .. })) {
                    promote(
                        &mut transport,
                        &mut sessions,
                        &mut roster,
                        &mut connected,
                        conn,
                        now,
                    );
                }
                // Other messages before a `Hello` are ignored.
            }
            TransportEvent::Datagram(addr, bytes) => {
                let Ok(msg) = postcard::from_bytes::<ClientUdp>(&bytes) else {
                    continue;
                };
                let Some(s) = sessions.players.get_mut(&msg.player_id) else {
                    continue;
                };
                if s.token != msg.token {
                    continue;
                }
                s.udp_addr = Some(addr);
                s.last_seen = now;
                for (i, (mv, yaw, jump)) in msg.inputs.iter().enumerate() {
                    inputs.write(PlayerInput {
                        player: msg.player_id,
                        tick: msg.first_tick + i as u32,
                        movement: Vec2::new(mv[0], mv[1]),
                        yaw: *yaw,
                        jump: *jump,
                    });
                }
            }
        }
    }

    // Idle timeouts.
    let stale: Vec<PlayerId> = sessions
        .players
        .iter()
        .filter(|(_, s)| now.duration_since(s.last_seen) > CLIENT_TIMEOUT)
        .map(|(id, _)| *id)
        .collect();
    for pid in stale {
        info!("player {pid:?} timed out (no traffic)");
        drop_player(&mut transport, &mut sessions, &mut disconnected, pid);
    }
}

fn promote(
    transport: &mut ServerTransport,
    sessions: &mut ServerSessions,
    roster: &mut Roster,
    connected: &mut MessageWriter<PlayerConnected>,
    conn: ConnId,
    now: Instant,
) {
    let id = PlayerId(sessions.next_id);
    sessions.next_id += 1;
    let token = rand::random::<u64>();

    let current_players: Vec<(PlayerId, [f32; 3], f32)> = roster.0.clone();
    let welcome = ServerTcp::Welcome {
        player_id: id,
        token,
        udp_port: transport.udp_port(),
        current_players,
    };
    if !send(transport, conn, &welcome) {
        return;
    }

    let joined = ServerTcp::PlayerJoined {
        player_id: id,
        pos: SPAWN_POS,
        yaw: SPAWN_YAW,
    };
    let others: Vec<ConnId> = sessions.players.values().map(|s| s.conn).collect();
    for c in others {
        send(transport, c, &joined);
    }

    info!("player {id:?} joined");
    sessions.players.insert(
        id,
        PlayerSession {
            conn,
            token,
            udp_addr: None,
            last_seen: now,
        },
    );
    sessions.conn_to_player.insert(conn, id);
    // Make the newcomer visible to same-tick joiners; the simulation overwrites
    // the roster with real positions each tick.
    roster.0.push((id, SPAWN_POS, SPAWN_YAW));
    connected.write(PlayerConnected { player: id });
}

fn drop_player(
    transport: &mut ServerTransport,
    sessions: &mut ServerSessions,
    disconnected: &mut MessageWriter<PlayerDisconnected>,
    id: PlayerId,
) {
    let Some(s) = sessions.players.remove(&id) else {
        return;
    };
    sessions.conn_to_player.remove(&s.conn);
    transport.disconnect(s.conn);
    info!("player {id:?} left");
    let left = ServerTcp::PlayerLeft { player_id: id };
    let others: Vec<ConnId> = sessions.players.values().map(|s| s.conn).collect();
    for c in others {
        send(transport, c, &left);
    }
    disconnected.write(PlayerDisconnected { player: id });
}

/// Serializes a protocol message and hands the bytes to the transport.
fn send(transport: &mut ServerTransport, conn: ConnId, msg: &ServerTcp) -> bool {
    match postcard::to_allocvec(msg) {
        Ok(bytes) => transport.send(conn, &bytes),
        Err(_) => false,
    }
}

/// Broadcasts a snapshot to every player with a known UDP address. The snapshot
/// bytes are produced by the simulation and passed in ready to send.
pub fn server_broadcast(sessions: &ServerSessions, transport: &ServerTransport, snapshot: &[u8]) {
    for s in sessions.players.values() {
        if let Some(addr) = s.udp_addr {
            transport.send_datagram(addr, snapshot);
        }
    }
}

// ==================== Client state & handshake ====================

/// The client's own identity within the match, established by the handshake.
#[derive(Resource)]
pub struct ClientSession {
    pub my_id: PlayerId,
    pub token: u64,
}

/// Result of a successful connect: the transport, our identity, and the roster of
/// players already in the match.
pub struct Connection {
    pub transport: ClientTransport,
    pub session: ClientSession,
    pub roster: Vec<(PlayerId, Vec3, f32)>,
}

/// Connects to the server and performs the blocking `Hello`/`Welcome` handshake,
/// then returns a non-blocking transport ready for the game loop.
pub fn connect() -> io::Result<Connection> {
    let host = std::env::var("BEVY_GAME_SERVER").unwrap_or_else(|_| "127.0.0.1".into());
    let tcp_target = format!("{host}:{DEFAULT_TCP_PORT}");
    let addr: SocketAddr = tcp_target
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "invalid address"))?;

    let mut tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
    tcp.set_nodelay(true).ok();
    write_frame(
        &mut tcp,
        &ClientTcp::Hello {
            protocol: PROTOCOL_VERSION,
        },
    )?;

    let payload = read_frame_blocking(&mut tcp, Duration::from_secs(2))?;
    let welcome: ServerTcp = postcard::from_bytes(&payload)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let (my_id, token, udp_port, current) = match welcome {
        ServerTcp::Welcome {
            player_id,
            token,
            udp_port,
            current_players,
        } => (player_id, token, udp_port, current_players),
        ServerTcp::Reject { reason } => {
            return Err(io::Error::new(io::ErrorKind::ConnectionRefused, reason));
        }
        _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "expected Welcome")),
    };

    tcp.set_nonblocking(true)?;

    let udp = UdpSocket::bind("0.0.0.0:0")?;
    udp.connect(format!("{host}:{udp_port}"))?;
    udp.set_nonblocking(true)?;

    let lag_ms = std::env::var("NET_FAKE_LAG_MS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if lag_ms > 0 {
        info!("artificial latency active: {lag_ms}ms");
    }

    let roster = current
        .into_iter()
        .map(|(id, p, yaw)| (id, Vec3::new(p[0], p[1], p[2]), yaw))
        .collect();

    Ok(Connection {
        transport: ClientTransport::new(tcp, udp, lag_ms),
        session: ClientSession { my_id, token },
        roster,
    })
}

/// Sends a graceful `Bye` so the server drops us immediately instead of waiting
/// for the idle timeout. Best-effort; failures are irrelevant during teardown.
pub fn client_disconnect(transport: &mut ClientTransport) {
    if let Ok(bytes) = postcard::to_allocvec(&ClientTcp::Bye) {
        transport.send_tcp(&bytes);
    }
}

/// Reads a length-prefixed frame in blocking mode (used only in the handshake).
fn read_frame_blocking(stream: &mut TcpStream, timeout: Duration) -> io::Result<Vec<u8>> {
    stream.set_read_timeout(Some(timeout))?;
    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf)?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > 64 * 1024 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too large"));
    }
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload)?;
    Ok(payload)
}

// ==================== Client systems ====================

/// Reads reliable game-state traffic and turns it into domain messages. Runs in
/// `Update`; gameplay reacts to [`RemoteJoined`] / [`RemoteLeft`] /
/// [`ServerConnectionLost`] without ever touching a socket.
pub fn client_recv_tcp(
    mut transport: ResMut<ClientTransport>,
    mut joined: MessageWriter<RemoteJoined>,
    mut left: MessageWriter<RemoteLeft>,
    mut lost: MessageWriter<ServerConnectionLost>,
) {
    let Some(frames) = transport.poll_tcp() else {
        warn!("connection to server lost");
        lost.write(ServerConnectionLost);
        return;
    };
    for f in frames {
        let Ok(msg) = postcard::from_bytes::<ServerTcp>(&f) else {
            continue;
        };
        match msg {
            ServerTcp::PlayerJoined { player_id, pos, yaw } => {
                info!("{player_id:?} joined");
                joined.write(RemoteJoined {
                    player: player_id,
                    pos: Vec3::new(pos[0], pos[1], pos[2]),
                    yaw,
                });
            }
            ServerTcp::PlayerLeft { player_id } => {
                info!("{player_id:?} left");
                left.write(RemoteLeft { player: player_id });
            }
            ServerTcp::MatchState { .. } | ServerTcp::Welcome { .. } | ServerTcp::Reject { .. } => {}
        }
    }
}

/// Reads per-tick snapshots and emits [`SnapshotReceived`]. Runs in `FixedUpdate`
/// before reconciliation.
pub fn client_recv_udp(
    mut transport: ResMut<ClientTransport>,
    mut snapshots: MessageWriter<SnapshotReceived>,
) {
    for p in transport.poll_datagrams() {
        let Ok(snap) = postcard::from_bytes::<ServerUdp>(&p) else {
            continue;
        };
        let players = snap
            .players
            .iter()
            .map(|(id, pos, vel_y, yaw, ack)| {
                (*id, Vec3::new(pos[0], pos[1], pos[2]), *vel_y, *yaw, *ack)
            })
            .collect();
        snapshots.write(SnapshotReceived {
            server_tick: snap.server_tick,
            players,
        });
    }
}

/// Collects the prediction system's [`LocalInput`] messages, adds the redundant
/// window, and sends the UDP input packet. Runs last in the fixed-tick chain.
pub fn client_send_input(
    mut transport: ResMut<ClientTransport>,
    session: Res<ClientSession>,
    mut history: Local<InputHistory>,
    mut local: MessageReader<LocalInput>,
) {
    for ev in local.read() {
        history.push(ev.tick, ev.movement, ev.yaw, ev.jump);
    }

    if let Some(tick) = history.latest {
        let start = tick.saturating_sub(INPUT_REDUNDANCY as u32 - 1);
        let inputs: Vec<InputCmd> = (start..=tick)
            .map(|t| {
                let (mv, yaw, jump) = history.get(t);
                ([mv.x, mv.y], yaw, jump)
            })
            .collect();
        let msg = ClientUdp {
            player_id: session.my_id,
            token: session.token,
            first_tick: start,
            inputs,
        };
        if let Ok(bytes) = postcard::to_allocvec(&msg) {
            transport.send_datagram(bytes);
            return;
        }
    }
    // Nothing new to send, but still release any delayed datagrams.
    transport.flush();
}

/// Small ring buffer of recent local inputs, owned by the send system so gameplay
/// doesn't have to know about the wire-level redundancy window.
pub struct InputHistory {
    inputs: [(Vec2, f32, bool); INPUT_REDUNDANCY],
    latest: Option<u32>,
}

impl Default for InputHistory {
    fn default() -> Self {
        Self {
            inputs: [(Vec2::ZERO, 0.0, false); INPUT_REDUNDANCY],
            latest: None,
        }
    }
}

impl InputHistory {
    fn push(&mut self, tick: u32, movement: Vec2, yaw: f32, jump: bool) {
        self.inputs[tick as usize % INPUT_REDUNDANCY] = (movement, yaw, jump);
        self.latest = Some(tick);
    }

    fn get(&self, tick: u32) -> (Vec2, f32, bool) {
        self.inputs[tick as usize % INPUT_REDUNDANCY]
    }
}
