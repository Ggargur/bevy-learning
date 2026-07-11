//! Layer 3 (client) — prediction, reconciliation, interpolation.
//!
//! This is the client's half of the simulation. It never touches a socket: the
//! session layer's systems ([`client_recv_tcp`], [`client_recv_udp`],
//! [`client_send_input`]) turn the network into messages, and the systems here
//! consume those messages to predict the local player, reconcile against the
//! authoritative snapshots, interpolate remotes, and manage entities.

use bevy::math::Vec2;
use bevy::prelude::*;
use std::collections::{HashMap, VecDeque};

use crate::GameState;
use crate::actions::Actions;
use crate::loading::TextureAssets;
use crate::net::protocol::PlayerId;
use crate::net::session::{
    ClientSession, LocalInput, RemoteJoined, RemoteLeft, ServerConnectionLost, SnapshotReceived,
    client_disconnect, client_recv_tcp, client_recv_udp, client_send_input, connect,
};
use crate::net::shared::{TICK_DT, TICK_HZ, apply_input};
use crate::net::transport::ClientTransport;
use crate::player::{LocalPlayer, Player, RemotePlayer};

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
    /// Number of ticks already simulated. `predicted_pos[0]` is the spawn state.
    tick: u32,
    inputs: [Vec2; HISTORY_LEN],
    /// Position AFTER simulating that tick.
    predicted_pos: [Vec2; HISTORY_LEN],
}

impl PredictionHistory {
    fn new(spawn: Vec2) -> Self {
        Self {
            tick: 0,
            inputs: [Vec2::ZERO; HISTORY_LEN],
            predicted_pos: [spawn; HISTORY_LEN],
        }
    }
}

#[derive(Resource, Default)]
struct RemoteBuffers(HashMap<PlayerId, VecDeque<(u32, Vec2)>>);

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
    textures: Res<TextureAssets>,
    mut next_state: ResMut<NextState<GameState>>,
    mut joined: MessageWriter<RemoteJoined>,
) {
    match connect() {
        Ok(conn) => {
            let my_id = conn.session.my_id;
            commands.spawn((
                Sprite::from_image(textures.bevy.clone()),
                Transform::from_translation(Vec3::new(0., 0., 1.)),
                Player { id: my_id },
                LocalPlayer,
            ));
            // Spawn the initial roster through the same message path as later joins.
            for (id, pos) in conn.roster {
                joined.write(RemoteJoined { player: id, pos });
            }
            commands.insert_resource(conn.transport);
            commands.insert_resource(conn.session);
            commands.insert_resource(PredictionHistory::new(Vec2::ZERO));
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

fn spawn_remote(commands: &mut Commands, textures: &TextureAssets, id: PlayerId, pos: Vec2) {
    // Tints remotes to visually distinguish them from the local player.
    let mut sprite = Sprite::from_image(textures.bevy.clone());
    sprite.color = Color::srgb(1.0, 0.5, 0.5);
    commands.spawn((
        sprite,
        Transform::from_translation(Vec3::new(pos.x, pos.y, 1.)),
        Player { id },
        RemotePlayer,
    ));
}

/// Spawns/despawns remote entities in response to the session's lifecycle messages.
fn handle_remote_lifecycle(
    mut commands: Commands,
    textures: Res<TextureAssets>,
    mut joined: MessageReader<RemoteJoined>,
    mut left: MessageReader<RemoteLeft>,
    remote_q: Query<(Entity, &Player), With<RemotePlayer>>,
    mut remotes: ResMut<RemoteBuffers>,
) {
    for e in joined.read() {
        spawn_remote(&mut commands, &textures, e.player, e.pos);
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
    mut local_q: Query<&mut Transform, With<LocalPlayer>>,
) {
    let my_id = session.my_id;
    let mut newest: Option<(u32, Vec2, u32)> = None;

    for snap in snapshots.read() {
        for (id, pos, _ack) in &snap.players {
            if *id == my_id {
                continue;
            }
            let buf = remotes.0.entry(*id).or_default();
            if buf.back().is_none_or(|(t, _)| snap.server_tick > *t) {
                buf.push_back((snap.server_tick, *pos));
                while buf.len() > REMOTE_BUFFER_CAP {
                    buf.pop_front();
                }
            }
        }
        clock.latest_server_tick = clock.latest_server_tick.max(snap.server_tick);
        if let Some((_, pos, ack)) = snap.players.iter().find(|(id, _, _)| *id == my_id) {
            if newest.is_none_or(|(t, _, _)| snap.server_tick > t) {
                newest = Some((snap.server_tick, *pos, *ack));
            }
        }
    }

    if let Some((_, pos, acked)) = newest {
        reconcile(&mut history, acked, pos, &mut local_q);
    }
}

/// Compares the local prediction at the server-acked tick with the authoritative
/// state; if they diverge, rewinds and re-simulates up to the present.
fn reconcile(
    history: &mut PredictionHistory,
    acked: u32,
    server_pos: Vec2,
    local_q: &mut Query<&mut Transform, With<LocalPlayer>>,
) {
    let current = history.tick;

    // Outside the history window: snap directly (should not happen with a 2s buffer).
    if current.saturating_sub(acked) >= HISTORY_LEN as u32 {
        history.predicted_pos[(acked as usize) % HISTORY_LEN] = server_pos;
        write_local(local_q, server_pos);
        return;
    }

    let idx = (acked as usize) % HISTORY_LEN;
    if history.predicted_pos[idx].distance(server_pos) <= RECONCILE_EPSILON {
        return; // prediction correct
    }

    // Rollback: accept the server state and re-simulate the stored inputs.
    // Pure loop outside any Bevy schedule — that's why it uses apply_input/TICK_DT.
    history.predicted_pos[idx] = server_pos;
    let mut pos = server_pos;
    for t in (acked + 1)..=current {
        let i = (t as usize) % HISTORY_LEN;
        pos = apply_input(pos, history.inputs[i], TICK_DT);
        history.predicted_pos[i] = pos;
    }
    write_local(local_q, pos);
}

fn write_local(local_q: &mut Query<&mut Transform, With<LocalPlayer>>, pos: Vec2) {
    if let Ok(mut tf) = local_q.single_mut() {
        tf.translation.x = pos.x;
        tf.translation.y = pos.y;
    }
}

/// Samples input, advances the prediction one tick, and hands the input to the
/// session layer via a [`LocalInput`] message.
fn sample_and_predict(
    actions: Res<Actions>,
    mut history: ResMut<PredictionHistory>,
    mut local_q: Query<&mut Transform, With<LocalPlayer>>,
    mut out: MessageWriter<LocalInput>,
) {
    // NOTE: `set_movement_actions` runs in Update (after RunFixedMainLoop),
    // so this tick consumes the previous frame's Actions — 1 frame of input
    // latency, acceptable in this scope.
    history.tick += 1;
    let tick = history.tick;
    let movement = actions.player_movement.unwrap_or(Vec2::ZERO);

    let idx = (tick as usize) % HISTORY_LEN;
    let prev = history.predicted_pos[((tick - 1) as usize) % HISTORY_LEN];
    let new_pos = apply_input(prev, movement, TICK_DT);
    history.inputs[idx] = movement;
    history.predicted_pos[idx] = new_pos;
    write_local(&mut local_q, new_pos);

    out.write(LocalInput { tick, movement });
}

// ============================ Remote interpolation ============================

fn interpolate_remote_players(
    time: Res<Time>,
    mut clock: ResMut<InterpClock>,
    remotes: Res<RemoteBuffers>,
    mut q: Query<(&Player, &mut Transform), With<RemotePlayer>>,
) {
    clock.render_tick += time.delta_secs_f64() * TICK_HZ;
    // Gently pulls the render clock to ~INTERP_DELAY_TICKS behind the
    // newest snapshot, so it doesn't drift.
    let target = clock.latest_server_tick as f64 - INTERP_DELAY_TICKS;
    clock.render_tick += (target - clock.render_tick) * 0.1;
    let rt = clock.render_tick;

    for (player, mut tf) in &mut q {
        let Some(buf) = remotes.0.get(&player.id) else {
            continue;
        };
        if let Some(pos) = sample_buffer(buf, rt) {
            tf.translation.x = pos.x;
            tf.translation.y = pos.y;
        }
    }
}

/// Samples the position at `render_tick` between two snapshots. Clamps at the ends
/// if `rt` falls outside the buffer (no extrapolation).
fn sample_buffer(buf: &VecDeque<(u32, Vec2)>, rt: f64) -> Option<Vec2> {
    let first = *buf.front()?;
    let last = *buf.back()?;
    if rt <= first.0 as f64 {
        return Some(first.1);
    }
    if rt >= last.0 as f64 {
        return Some(last.1);
    }
    for i in 0..buf.len() - 1 {
        let (t0, p0) = buf[i];
        let (t1, p1) = buf[i + 1];
        if rt >= t0 as f64 && rt <= t1 as f64 {
            let span = (t1 - t0) as f64;
            let f = if span > 0.0 { (rt - t0 as f64) / span } else { 0.0 };
            return Some(p0.lerp(p1, f as f32));
        }
    }
    Some(last.1)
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
    for e in &players {
        commands.entity(e).despawn();
    }
    commands.remove_resource::<ClientTransport>();
    commands.remove_resource::<ClientSession>();
    commands.remove_resource::<PredictionHistory>();
    commands.remove_resource::<RemoteBuffers>();
    commands.remove_resource::<InterpClock>();
}
