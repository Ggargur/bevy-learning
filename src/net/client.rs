//! Layer 3 (client) — prediction, reconciliation, interpolation.
//!
//! This is the client's half of the simulation. It never touches a socket: the
//! session layer's systems ([`client_recv_tcp`], [`client_recv_udp`],
//! [`client_send_input`]) turn the network into messages, and the systems here
//! consume those messages to predict the local player, reconcile against the
//! authoritative snapshots, interpolate remotes, and manage entities.
//!
//! It writes **only** [`PlayerState`] — never a `Transform`, camera or model.
//! Turning logical state into something on screen is the presentation layer's job
//! (`player`'s sync system and the `view` module), which keeps the netcode free
//! of rendering concerns.

use bevy::math::{Vec2, Vec3};
use bevy::prelude::*;
use std::collections::{HashMap, VecDeque};
use std::f32::consts::{PI, TAU};

use crate::GameState;
use crate::actions::Actions;
use crate::net::protocol::PlayerId;
use crate::net::session::{
    ClientSession, LocalInput, RemoteJoined, RemoteLeft, ServerConnectionLost, SnapshotReceived,
    client_disconnect, client_recv_tcp, client_recv_udp, client_send_input, connect,
};
use crate::net::shared::{TICK_DT, TICK_HZ, apply_input};
use crate::net::transport::ClientTransport;
use crate::player::{LocalPlayer, Player, PlayerState, RemotePlayer};

/// Prediction history size (~2s @ 60Hz). Indexed by `tick % HISTORY_LEN`.
const HISTORY_LEN: usize = 128;
/// Tolerated divergence between prediction and authoritative state before rewinding.
const RECONCILE_EPSILON: f32 = 0.01;
/// Render delay of remotes, in ticks (~100ms @ 60Hz).
const INTERP_DELAY_TICKS: f64 = 2.0;
/// How many snapshots to keep per remote player.
const REMOTE_BUFFER_CAP: usize = 32;

// ============================ Resources ============================

#[derive(Resource)]
struct PredictionHistory {
    /// Number of ticks already simulated. Index 0 is the spawn state.
    tick: u32,
    /// Movement + jump fed into that tick (yaw doesn't affect integration).
    inputs: [(Vec2, bool); HISTORY_LEN],
    /// Position AFTER simulating that tick.
    predicted_pos: [Vec3; HISTORY_LEN],
    /// Vertical velocity AFTER simulating that tick.
    predicted_vel_y: [f32; HISTORY_LEN],
}

impl PredictionHistory {
    fn new(spawn: Vec3) -> Self {
        Self {
            tick: 0,
            inputs: [(Vec2::ZERO, false); HISTORY_LEN],
            predicted_pos: [spawn; HISTORY_LEN],
            predicted_vel_y: [0.0; HISTORY_LEN],
        }
    }
}

#[derive(Resource, Default)]
struct RemoteBuffers(HashMap<PlayerId, VecDeque<(u32, Vec3, f32)>>);

#[derive(Resource, Default)]
struct InterpClock {
    latest_server_tick: u32,
    render_tick: f64,
}

// ============================ Plugin ============================

pub struct NetClientPlugin;

impl Plugin for NetClientPlugin {
    fn build(&self, app: &mut App) {
        app.add_message::<RemoteJoined>()
            .add_message::<RemoteLeft>()
            .add_message::<SnapshotReceived>()
            .add_message::<ServerConnectionLost>()
            .add_message::<LocalInput>()
            .add_systems(OnEnter(GameState::Playing), connect_to_server)
            .add_systems(OnExit(GameState::Playing), teardown)
            .add_systems(
                Update,
                (client_recv_tcp, handle_remote_lifecycle)
                    .chain()
                    .run_if(in_state(GameState::Playing))
                    .run_if(resource_exists::<ClientTransport>),
            )
            .add_systems(
                Update,
                (interpolate_remote_players, handle_connection_lost)
                    .run_if(in_state(GameState::Playing))
                    .run_if(resource_exists::<ClientTransport>),
            )
            .add_systems(Update, handle_escape.run_if(in_state(GameState::Playing)))
            .add_systems(
                FixedUpdate,
                (
                    client_recv_udp,
                    feed_and_reconcile,
                    sample_and_predict,
                    client_send_input,
                )
                    .chain()
                    .run_if(in_state(GameState::Playing))
                    .run_if(resource_exists::<ClientTransport>),
            );
    }
}

// ============================ Connection ============================

fn connect_to_server(
    mut commands: Commands,
    mut next_state: ResMut<NextState<GameState>>,
    mut joined: MessageWriter<RemoteJoined>,
) {
    match connect() {
        Ok(conn) => {
            let my_id = conn.session.my_id;
            // Only the logical entity is spawned here. The FPS camera rig and the
            // viewmodel are attached by the `view` layer reacting to `LocalPlayer`.
            commands.spawn((Player { id: my_id }, LocalPlayer, PlayerState::default()));
            // Spawn the initial roster through the same message path as later joins.
            for (id, pos, yaw) in conn.roster {
                joined.write(RemoteJoined {
                    player: id,
                    pos,
                    yaw,
                });
            }
            commands.insert_resource(conn.transport);
            commands.insert_resource(conn.session);
            commands.insert_resource(PredictionHistory::new(Vec3::ZERO));
            commands.insert_resource(RemoteBuffers::default());
            commands.insert_resource(InterpClock::default());
            info!("connected as {my_id:?}");
        }
        Err(e) => {
            error!("failed to connect to server: {e}");
            next_state.set(GameState::Menu);
        }
    }
}

fn spawn_remote(commands: &mut Commands, id: PlayerId, pos: Vec3, yaw: f32) {
    // Logical entity only; the `view` layer attaches the character model.
    commands.spawn((
        Player { id },
        RemotePlayer,
        PlayerState {
            pos,
            vel_y: 0.0,
            yaw,
        },
    ));
}

/// Spawns/despawns remote entities in response to the session's lifecycle messages.
fn handle_remote_lifecycle(
    mut commands: Commands,
    mut joined: MessageReader<RemoteJoined>,
    mut left: MessageReader<RemoteLeft>,
    remote_q: Query<(Entity, &Player), With<RemotePlayer>>,
    mut remotes: ResMut<RemoteBuffers>,
) {
    for e in joined.read() {
        spawn_remote(&mut commands, e.player, e.pos, e.yaw);
    }
    for e in left.read() {
        for (ent, p) in &remote_q {
            if p.id == e.player {
                commands.entity(ent).despawn();
            }
        }
        remotes.0.remove(&e.player);
    }
}

// ============================ Prediction & reconciliation ============================

/// Feeds the interpolation buffers from every snapshot and reconciles the local
/// player against the newest one.
fn feed_and_reconcile(
    mut snapshots: MessageReader<SnapshotReceived>,
    session: Res<ClientSession>,
    mut history: ResMut<PredictionHistory>,
    mut remotes: ResMut<RemoteBuffers>,
    mut clock: ResMut<InterpClock>,
    mut local_q: Query<&mut PlayerState, With<LocalPlayer>>,
) {
    let my_id = session.my_id;
    // (server_tick, pos, vel_y, acked client tick)
    let mut newest: Option<(u32, Vec3, f32, u32)> = None;

    for snap in snapshots.read() {
        for (id, pos, _vel_y, yaw, _ack) in &snap.players {
            if *id == my_id {
                continue;
            }
            let buf = remotes.0.entry(*id).or_default();
            if buf.back().is_none_or(|(t, _, _)| snap.server_tick > *t) {
                buf.push_back((snap.server_tick, *pos, *yaw));
                while buf.len() > REMOTE_BUFFER_CAP {
                    buf.pop_front();
                }
            }
        }
        clock.latest_server_tick = clock.latest_server_tick.max(snap.server_tick);
        if let Some((_, pos, vel_y, _yaw, ack)) =
            snap.players.iter().find(|(id, _, _, _, _)| *id == my_id)
        {
            if newest.is_none_or(|(t, _, _, _)| snap.server_tick > t) {
                newest = Some((snap.server_tick, *pos, *vel_y, *ack));
            }
        }
    }

    if let Some((_, pos, vel_y, acked)) = newest {
        reconcile(&mut history, acked, pos, vel_y, &mut local_q);
    }
}

/// Compares the local prediction at the server-acked tick with the authoritative
/// state; if they diverge, rewinds and re-simulates up to the present.
fn reconcile(
    history: &mut PredictionHistory,
    acked: u32,
    server_pos: Vec3,
    server_vel_y: f32,
    local_q: &mut Query<&mut PlayerState, With<LocalPlayer>>,
) {
    let current = history.tick;

    // Outside the history window: snap directly (should not happen with a 2s buffer).
    if current.saturating_sub(acked) >= HISTORY_LEN as u32 {
        let idx = (acked as usize) % HISTORY_LEN;
        history.predicted_pos[idx] = server_pos;
        history.predicted_vel_y[idx] = server_vel_y;
        write_local(local_q, server_pos, server_vel_y);
        return;
    }

    let idx = (acked as usize) % HISTORY_LEN;
    if history.predicted_pos[idx].distance(server_pos) <= RECONCILE_EPSILON
        && (history.predicted_vel_y[idx] - server_vel_y).abs() <= RECONCILE_EPSILON
    {
        return; // prediction correct
    }

    // Rollback: accept the server state and re-simulate the stored inputs.
    // Pure loop outside any Bevy schedule — that's why it uses apply_input/TICK_DT.
    history.predicted_pos[idx] = server_pos;
    history.predicted_vel_y[idx] = server_vel_y;
    let mut pos = server_pos;
    let mut vel_y = server_vel_y;
    for t in (acked + 1)..=current {
        let i = (t as usize) % HISTORY_LEN;
        let (mv, jump) = history.inputs[i];
        (pos, vel_y) = apply_input(pos, vel_y, mv, jump, TICK_DT);
        history.predicted_pos[i] = pos;
        history.predicted_vel_y[i] = vel_y;
    }
    write_local(local_q, pos, vel_y);
}

fn write_local(local_q: &mut Query<&mut PlayerState, With<LocalPlayer>>, pos: Vec3, vel_y: f32) {
    if let Ok(mut state) = local_q.single_mut() {
        state.pos = pos;
        state.vel_y = vel_y;
    }
}

/// Samples input, advances the prediction one tick, and hands the input to the
/// session layer via a [`LocalInput`] message.
fn sample_and_predict(
    actions: Res<Actions>,
    mut history: ResMut<PredictionHistory>,
    mut local_q: Query<&mut PlayerState, With<LocalPlayer>>,
    mut out: MessageWriter<LocalInput>,
) {
    // NOTE: `set_movement_actions` runs in Update (after RunFixedMainLoop),
    // so this tick consumes the previous frame's Actions — 1 frame of input
    // latency, acceptable in this scope.
    history.tick += 1;
    let tick = history.tick;
    let movement = actions.move_world.unwrap_or(Vec2::ZERO);
    let jump = actions.jump;
    let yaw = actions.yaw;

    let idx = (tick as usize) % HISTORY_LEN;
    let prev = ((tick - 1) as usize) % HISTORY_LEN;
    let (new_pos, new_vel_y) = apply_input(
        history.predicted_pos[prev],
        history.predicted_vel_y[prev],
        movement,
        jump,
        TICK_DT,
    );
    history.inputs[idx] = (movement, jump);
    history.predicted_pos[idx] = new_pos;
    history.predicted_vel_y[idx] = new_vel_y;

    if let Ok(mut state) = local_q.single_mut() {
        state.pos = new_pos;
        state.vel_y = new_vel_y;
        state.yaw = yaw;
    }

    out.write(LocalInput {
        tick,
        movement,
        yaw,
        jump,
    });
}

// ============================ Remote interpolation ============================

fn interpolate_remote_players(
    time: Res<Time>,
    mut clock: ResMut<InterpClock>,
    remotes: Res<RemoteBuffers>,
    mut q: Query<(&Player, &mut PlayerState), With<RemotePlayer>>,
) {
    clock.render_tick += time.delta_secs_f64() * TICK_HZ;
    // Gently pulls the render clock to ~INTERP_DELAY_TICKS behind the
    // newest snapshot, so it doesn't drift.
    let target = clock.latest_server_tick as f64 - INTERP_DELAY_TICKS;
    clock.render_tick += (target - clock.render_tick) * 0.1;
    let rt = clock.render_tick;

    for (player, mut state) in &mut q {
        let Some(buf) = remotes.0.get(&player.id) else {
            continue;
        };
        if let Some((pos, yaw)) = sample_buffer(buf, rt) {
            state.pos = pos;
            state.yaw = yaw;
        }
    }
}

/// Samples position + yaw at `render_tick` between two snapshots. Clamps at the ends
/// if `rt` falls outside the buffer (no extrapolation).
fn sample_buffer(buf: &VecDeque<(u32, Vec3, f32)>, rt: f64) -> Option<(Vec3, f32)> {
    let first = *buf.front()?;
    let last = *buf.back()?;
    if rt <= first.0 as f64 {
        return Some((first.1, first.2));
    }
    if rt >= last.0 as f64 {
        return Some((last.1, last.2));
    }
    for i in 0..buf.len() - 1 {
        let (t0, p0, y0) = buf[i];
        let (t1, p1, y1) = buf[i + 1];
        if rt >= t0 as f64 && rt <= t1 as f64 {
            let span = (t1 - t0) as f64;
            let f = if span > 0.0 { (rt - t0 as f64) / span } else { 0.0 } as f32;
            return Some((p0.lerp(p1, f), lerp_angle(y0, y1, f)));
        }
    }
    Some((last.1, last.2))
}

/// Shortest-arc interpolation between two yaw angles (radians).
fn lerp_angle(a: f32, b: f32, t: f32) -> f32 {
    let diff = (b - a + PI).rem_euclid(TAU) - PI;
    a + diff * t
}

// ============================ Lifecycle ============================

fn handle_connection_lost(
    mut lost: MessageReader<ServerConnectionLost>,
    mut next_state: ResMut<NextState<GameState>>,
) {
    if lost.read().next().is_some() {
        next_state.set(GameState::Menu);
    }
}

fn handle_escape(
    keyboard: Res<ButtonInput<KeyCode>>,
    mut next_state: ResMut<NextState<GameState>>,
) {
    if keyboard.just_pressed(KeyCode::Escape) {
        next_state.set(GameState::Menu);
    }
}

fn teardown(
    transport: Option<ResMut<ClientTransport>>,
    mut commands: Commands,
    players: Query<Entity, With<Player>>,
) {
    if let Some(mut transport) = transport {
        client_disconnect(&mut transport);
    }
    // Despawning each player also despawns its camera rig / model children.
    for e in &players {
        commands.entity(e).despawn();
    }
    commands.remove_resource::<ClientTransport>();
    commands.remove_resource::<ClientSession>();
    commands.remove_resource::<PredictionHistory>();
    commands.remove_resource::<RemoteBuffers>();
    commands.remove_resource::<InterpClock>();
}
