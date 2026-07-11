//! Headless authoritative server. Used only by the `src/bin/server.rs` binary.
//!
//! Keeps the match state in flat resources (no entities — nothing renders),
//! simulates at a fixed tick (60Hz), and broadcasts snapshots every tick. Does not
//! reference `GameState`, render, or assets.

use bevy::math::Vec2;
use bevy::prelude::*;
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};

use crate::net::protocol::{
    ClientTcp, ClientUdp, DEFAULT_TCP_PORT, DEFAULT_UDP_PORT, PlayerId, ServerTcp, ServerUdp,
};
use crate::net::shared::{TICK_DT, apply_input};
use crate::net::{drain_frames, write_frame};

/// Disconnects clients that go this long with no traffic at all (see `timeout_clients`).
const CLIENT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Resource)]
struct ServerSockets {
    tcp: TcpListener,
    udp: UdpSocket,
}

/// TCP connection accepted but that has not yet sent `Hello`.
struct PendingConn {
    tcp: TcpStream,
    recv_buf: Vec<u8>,
}

/// A client already inside the match.
struct ClientConn {
    tcp: TcpStream,
    recv_buf: Vec<u8>,
    token: u64,
    /// UDP address, learned from the first valid packet.
    udp_addr: Option<SocketAddr>,
    /// Pending inputs, indexed by the CLIENT's tick.
    pending_inputs: BTreeMap<u32, Vec2>,
    /// Last consumed input; reused if the buffer runs dry (starvation).
    last_input: Vec2,
    last_processed_client_tick: u32,
    pos: Vec2,
    /// Instant of the last traffic received (TCP or UDP), for timeout.
    last_seen: std::time::Instant,
}

#[derive(Resource, Default)]
struct ServerWorld {
    clients: HashMap<PlayerId, ClientConn>,
    pending: Vec<PendingConn>,
    next_id: u32,
    tick: u32,
}

pub struct NetServerPlugin;

impl Plugin for NetServerPlugin {
    fn build(&self, app: &mut App) {
        let tcp_addr = std::env::var("SERVER_TCP_ADDR")
            .unwrap_or_else(|_| format!("0.0.0.0:{DEFAULT_TCP_PORT}"));
        let udp_addr = std::env::var("SERVER_UDP_ADDR")
            .unwrap_or_else(|_| format!("0.0.0.0:{DEFAULT_UDP_PORT}"));

        let tcp = TcpListener::bind(&tcp_addr).expect("failed to bind TCP");
        tcp.set_nonblocking(true).expect("TCP non-blocking");
        let udp = UdpSocket::bind(&udp_addr).expect("failed to bind UDP");
        udp.set_nonblocking(true).expect("UDP non-blocking");
        info!("server listening — TCP {tcp_addr} / UDP {udp_addr}");

        app.insert_resource(ServerSockets { tcp, udp })
            .init_resource::<ServerWorld>()
            .add_systems(
                FixedUpdate,
                (
                    accept_tcp_connections,
                    read_tcp,
                    read_udp,
                    timeout_clients,
                    tick_simulation,
                    broadcast_snapshot,
                )
                    .chain(),
            );
    }
}

fn accept_tcp_connections(sockets: Res<ServerSockets>, mut world: ResMut<ServerWorld>) {
    loop {
        match sockets.tcp.accept() {
            Ok((stream, addr)) => {
                if stream.set_nonblocking(true).is_err() {
                    continue;
                }
                let _ = stream.set_nodelay(true);
                info!("TCP connection from {addr}");
                world.pending.push(PendingConn {
                    tcp: stream,
                    recv_buf: Vec::new(),
                });
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(_) => break,
        }
    }
}

fn read_tcp(sockets: Res<ServerSockets>, mut world: ResMut<ServerWorld>) {
    // 1) Promote pending connections that have already sent Hello.
    let mut promoted = Vec::new();
    let mut i = 0;
    while i < world.pending.len() {
        let (dead, got_hello) = {
            let p = &mut world.pending[i];
            match drain_frames(&mut p.tcp, &mut p.recv_buf) {
                Ok(None) | Err(_) => (true, false),
                Ok(Some(frames)) => {
                    let hello = frames.iter().any(|f| {
                        matches!(
                            postcard::from_bytes::<ClientTcp>(f),
                            Ok(ClientTcp::Hello { .. })
                        )
                    });
                    (false, hello)
                }
            }
        };
        if dead {
            world.pending.swap_remove(i);
        } else if got_hello {
            let conn = world.pending.swap_remove(i);
            promoted.push(conn);
        } else {
            i += 1;
        }
    }

    let udp_port = sockets
        .udp
        .local_addr()
        .map(|a| a.port())
        .unwrap_or(DEFAULT_UDP_PORT);

    for mut conn in promoted {
        let id = PlayerId(world.next_id);
        world.next_id += 1;
        let token = rand::random::<u64>();
        let spawn_pos = Vec2::ZERO;

        let current_players: Vec<(PlayerId, [f32; 2])> = world
            .clients
            .iter()
            .map(|(pid, c)| (*pid, [c.pos.x, c.pos.y]))
            .collect();

        let welcome = ServerTcp::Welcome {
            player_id: id,
            token,
            udp_port,
            current_players,
        };
        if write_frame(&mut conn.tcp, &welcome).is_err() {
            continue;
        }

        // Notify existing clients about the new player.
        let joined = ServerTcp::PlayerJoined {
            player_id: id,
            pos: [spawn_pos.x, spawn_pos.y],
        };
        for c in world.clients.values_mut() {
            let _ = write_frame(&mut c.tcp, &joined);
        }

        info!("player {id:?} joined");
        world.clients.insert(
            id,
            ClientConn {
                tcp: conn.tcp,
                recv_buf: conn.recv_buf,
                token,
                udp_addr: None,
                pending_inputs: BTreeMap::new(),
                last_input: Vec2::ZERO,
                last_processed_client_tick: 0,
                pos: spawn_pos,
                last_seen: std::time::Instant::now(),
            },
        );
    }

    // 2) Process existing clients: Bye/EOF/error drops the client.
    let mut dead_ids = Vec::new();
    for (pid, c) in world.clients.iter_mut() {
        match drain_frames(&mut c.tcp, &mut c.recv_buf) {
            Ok(None) | Err(_) => dead_ids.push(*pid),
            Ok(Some(frames)) => {
                if !frames.is_empty() {
                    c.last_seen = std::time::Instant::now();
                }
                if frames
                    .iter()
                    .any(|f| matches!(postcard::from_bytes::<ClientTcp>(f), Ok(ClientTcp::Bye)))
                {
                    dead_ids.push(*pid);
                }
            }
        }
    }
    for id in dead_ids {
        drop_client(&mut world, id);
    }
}

fn read_udp(sockets: Res<ServerSockets>, mut world: ResMut<ServerWorld>) {
    let mut buf = [0u8; 1500];
    loop {
        match sockets.udp.recv_from(&mut buf) {
            Ok((n, addr)) => {
                let Ok(msg) = postcard::from_bytes::<ClientUdp>(&buf[..n]) else {
                    continue;
                };
                let Some(c) = world.clients.get_mut(&msg.player_id) else {
                    continue;
                };
                if c.token != msg.token {
                    continue;
                }
                c.udp_addr = Some(addr);
                c.last_seen = std::time::Instant::now();
                for (i, mv) in msg.inputs.iter().enumerate() {
                    let tick = msg.first_tick + i as u32;
                    if tick > c.last_processed_client_tick {
                        c.pending_inputs
                            .entry(tick)
                            .or_insert_with(|| Vec2::new(mv[0], mv[1]));
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(_) => break,
        }
    }
}

fn timeout_clients(mut world: ResMut<ServerWorld>) {
    let now = std::time::Instant::now();
    let dead: Vec<PlayerId> = world
        .clients
        .iter()
        .filter(|(_, c)| now.duration_since(c.last_seen) > CLIENT_TIMEOUT)
        .map(|(id, _)| *id)
        .collect();
    for id in dead {
        info!("player {id:?} timed out (no traffic)");
        drop_client(&mut world, id);
    }
}

fn tick_simulation(mut world: ResMut<ServerWorld>) {
    world.tick += 1;
    for c in world.clients.values_mut() {
        let mv = if let Some((t, mv)) = c.pending_inputs.pop_first() {
            c.last_processed_client_tick = t;
            c.last_input = mv;
            mv
        } else {
            c.last_input
        };
        c.pos = apply_input(c.pos, mv, TICK_DT);
    }
}

fn broadcast_snapshot(sockets: Res<ServerSockets>, world: Res<ServerWorld>) {
    let players: Vec<(PlayerId, [f32; 2], u32)> = world
        .clients
        .iter()
        .map(|(id, c)| (*id, [c.pos.x, c.pos.y], c.last_processed_client_tick))
        .collect();
    let snap = ServerUdp {
        server_tick: world.tick,
        players,
    };
    let Ok(bytes) = postcard::to_allocvec(&snap) else {
        return;
    };
    for c in world.clients.values() {
        if let Some(addr) = c.udp_addr {
            let _ = sockets.udp.send_to(&bytes, addr);
        }
    }
}

/// Removes a client and notifies the others.
fn drop_client(world: &mut ServerWorld, id: PlayerId) {
    if world.clients.remove(&id).is_none() {
        return;
    }
    info!("player {id:?} left");
    let left = ServerTcp::PlayerLeft { player_id: id };
    for c in world.clients.values_mut() {
        let _ = write_frame(&mut c.tcp, &left);
    }
}
