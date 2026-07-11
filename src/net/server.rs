//! Layer 3 (server) — authoritative simulation.
//!
//! Pure game state in flat resources: no entities, no render, no sockets. It
//! reacts to the session layer's messages ([`PlayerConnected`], [`PlayerInput`],
//! …), steps the shared simulation at a fixed tick, and produces snapshots. The
//! only thing that leaves this layer is a serialized snapshot handed back to the
//! session for broadcast.
//!
//! Used only by the `src/bin/server.rs` binary.

use bevy::math::Vec2;
use bevy::prelude::*;
use std::collections::BTreeMap;

use crate::net::protocol::{
    DEFAULT_TCP_PORT, DEFAULT_UDP_PORT, PlayerId, ServerUdp,
};
use crate::net::session::{
    PlayerConnected, PlayerDisconnected, PlayerInput, Roster, ServerSessions, server_broadcast,
    server_ingest,
};
use crate::net::shared::{TICK_DT, apply_input};
use crate::net::transport::ServerTransport;

/// Per-player authoritative state. Purely domain: no transport, no session fields.
struct SimPlayer {
    pos: Vec2,
    /// Inputs queued by client tick, awaiting simulation.
    pending: BTreeMap<u32, Vec2>,
    /// Last consumed input; reused if the queue runs dry (starvation).
    last_input: Vec2,
    /// Highest client tick consumed; echoed in snapshots as the ack point.
    last_processed: u32,
}

impl SimPlayer {
    fn spawn() -> Self {
        Self {
            pos: Vec2::ZERO,
            pending: BTreeMap::new(),
            last_input: Vec2::ZERO,
            last_processed: 0,
        }
    }
}

#[derive(Resource, Default)]
struct SimState {
    players: std::collections::HashMap<PlayerId, SimPlayer>,
    tick: u32,
}

pub struct NetServerPlugin;

impl Plugin for NetServerPlugin {
    fn build(&self, app: &mut App) {
        let tcp_addr = std::env::var("SERVER_TCP_ADDR")
            .unwrap_or_else(|_| format!("0.0.0.0:{DEFAULT_TCP_PORT}"));
        let udp_addr = std::env::var("SERVER_UDP_ADDR")
            .unwrap_or_else(|_| format!("0.0.0.0:{DEFAULT_UDP_PORT}"));

        let transport =
            ServerTransport::bind(&tcp_addr, &udp_addr).expect("failed to bind server sockets");
        info!("server listening — TCP {tcp_addr} / UDP {udp_addr}");

        app.insert_resource(transport)
            .init_resource::<ServerSessions>()
            .init_resource::<Roster>()
            .init_resource::<SimState>()
            .add_message::<PlayerConnected>()
            .add_message::<PlayerDisconnected>()
            .add_message::<PlayerInput>()
            .add_systems(
                FixedUpdate,
                (server_ingest, apply_session_events, tick_simulation, broadcast).chain(),
            );
    }
}

/// Applies the session layer's messages to the world: add/remove players and
/// enqueue inputs. Old inputs (already processed) are dropped here, which is where
/// the wire redundancy collapses back into a single ordered stream.
fn apply_session_events(
    mut sim: ResMut<SimState>,
    mut connected: MessageReader<PlayerConnected>,
    mut disconnected: MessageReader<PlayerDisconnected>,
    mut inputs: MessageReader<PlayerInput>,
) {
    for e in connected.read() {
        sim.players.entry(e.player).or_insert_with(SimPlayer::spawn);
    }
    for e in disconnected.read() {
        sim.players.remove(&e.player);
    }
    for e in inputs.read() {
        if let Some(p) = sim.players.get_mut(&e.player) {
            if e.tick > p.last_processed {
                p.pending.entry(e.tick).or_insert(e.movement);
            }
        }
    }
}

/// Advances the simulation one tick: each player consumes one queued input (or
/// repeats its last one) and integrates. Refreshes the roster read model.
fn tick_simulation(mut sim: ResMut<SimState>, mut roster: ResMut<Roster>) {
    sim.tick += 1;
    for p in sim.players.values_mut() {
        let mv = if let Some((t, mv)) = p.pending.pop_first() {
            p.last_processed = t;
            p.last_input = mv;
            mv
        } else {
            p.last_input
        };
        p.pos = apply_input(p.pos, mv, TICK_DT);
    }
    roster.0 = sim
        .players
        .iter()
        .map(|(id, p)| (*id, [p.pos.x, p.pos.y]))
        .collect();
}

/// Serializes the current snapshot and hands it to the session layer to send to
/// every connected player.
fn broadcast(sim: Res<SimState>, sessions: Res<ServerSessions>, transport: Res<ServerTransport>) {
    let players: Vec<(PlayerId, [f32; 2], u32)> = sim
        .players
        .iter()
        .map(|(id, p)| (*id, [p.pos.x, p.pos.y], p.last_processed))
        .collect();
    let snap = ServerUdp {
        server_tick: sim.tick,
        players,
    };
    let Ok(bytes) = postcard::to_allocvec(&snap) else {
        return;
    };
    server_broadcast(&sessions, &transport, &bytes);
}
