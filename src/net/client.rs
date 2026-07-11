//! Network client.
//!
//! Per fixed-tick flow (60Hz): receives snapshots and reconciles the local player,
//! samples input and predicts the next state, sends input over UDP. Remote
//! players are interpolated in `Update` from a snapshot buffer.
//!
//! TCP carries the session lifecycle (handshake, join/leave); UDP carries
//! per-tick input and snapshots.

use bevy::math::Vec2;
use bevy::prelude::*;
use std::collections::{HashMap, VecDeque};
use std::io::{self, Read};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::time::{Duration, Instant};

use crate::GameState;
use crate::actions::Actions;
use crate::loading::TextureAssets;
use crate::net::protocol::{
    ClientTcp, ClientUdp, DEFAULT_TCP_PORT, INPUT_REDUNDANCY, PROTOCOL_VERSION, PlayerId, ServerTcp,
    ServerUdp,
};
use crate::net::shared::{TICK_DT, TICK_HZ, apply_input};
use crate::net::{drain_frames, write_frame};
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
struct NetClient {
    tcp: TcpStream,
    tcp_buf: Vec<u8>,
    udp: UdpSocket,
    my_id: PlayerId,
    token: u64,
    /// Artificial latency in ms (env `NET_FAKE_LAG_MS`); 0 = off.
    lag_ms: u64,
    send_queue: VecDeque<(Instant, Vec<u8>)>,
    recv_queue: VecDeque<(Instant, Vec<u8>)>,
}

impl NetClient {
    /// Sends a UDP datagram, respecting the artificial latency.
    fn udp_send(&mut self, bytes: Vec<u8>) {
        if self.lag_ms == 0 {
            let _ = self.udp.send(&bytes);
        } else {
            let at = Instant::now() + Duration::from_millis(self.lag_ms);
            self.send_queue.push_back((at, bytes));
        }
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

    /// Drains the UDP socket and returns the datagrams already released by the latency.
    fn udp_recv_ready(&mut self) -> Vec<Vec<u8>> {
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
        app.add_systems(OnEnter(GameState::Playing), connect_to_server)
            .add_systems(OnExit(GameState::Playing), teardown)
            .add_systems(
                Update,
                (client_tcp_recv, interpolate_remote_players)
                    .run_if(in_state(GameState::Playing))
                    .run_if(resource_exists::<NetClient>),
            )
            .add_systems(
                Update,
                handle_escape.run_if(in_state(GameState::Playing)),
            )
            .add_systems(
                FixedUpdate,
                (client_udp_recv_and_reconcile, sample_and_predict, send_input_udp)
                    .chain()
                    .run_if(in_state(GameState::Playing))
                    .run_if(resource_exists::<NetClient>),
            );
    }
}

// ============================ Connection ============================

fn connect_to_server(
    mut commands: Commands,
    textures: Res<TextureAssets>,
    mut next_state: ResMut<NextState<GameState>>,
) {
    match try_connect() {
        Ok((net, current_players, my_id)) => {
            commands.spawn((
                Sprite::from_image(textures.bevy.clone()),
                Transform::from_translation(Vec3::new(0., 0., 1.)),
                Player { id: my_id },
                LocalPlayer,
            ));
            for (id, pos) in current_players {
                spawn_remote(&mut commands, &textures, id, pos);
            }
            commands.insert_resource(net);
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

fn try_connect() -> io::Result<(NetClient, Vec<(PlayerId, Vec2)>, PlayerId)> {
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

    // Handshake: blocks (with a deadline) waiting for the single Welcome frame.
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

    // From here on, everything is non-blocking.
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

    let players = current
        .into_iter()
        .map(|(id, p)| (id, Vec2::new(p[0], p[1])))
        .collect();

    Ok((
        NetClient {
            tcp,
            tcp_buf: Vec::new(),
            udp,
            my_id,
            token,
            lag_ms,
            send_queue: VecDeque::new(),
            recv_queue: VecDeque::new(),
        },
        players,
        my_id,
    ))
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

// ============================ TCP (game state) ============================

fn client_tcp_recv(
    mut net: ResMut<NetClient>,
    mut commands: Commands,
    textures: Res<TextureAssets>,
    remote_q: Query<(Entity, &Player), With<RemotePlayer>>,
    mut remotes: ResMut<RemoteBuffers>,
    mut next_state: ResMut<NextState<GameState>>,
) {
    let frames = {
        let net = &mut *net;
        match drain_frames(&mut net.tcp, &mut net.tcp_buf) {
            Ok(Some(frames)) => frames,
            Ok(None) | Err(_) => {
                warn!("connection to server lost");
                next_state.set(GameState::Menu);
                return;
            }
        }
    };

    for f in frames {
        let Ok(msg) = postcard::from_bytes::<ServerTcp>(&f) else {
            continue;
        };
        match msg {
            ServerTcp::PlayerJoined { player_id, pos } => {
                info!("{player_id:?} joined");
                spawn_remote(&mut commands, &textures, player_id, Vec2::new(pos[0], pos[1]));
            }
            ServerTcp::PlayerLeft { player_id } => {
                info!("{player_id:?} left");
                for (e, p) in &remote_q {
                    if p.id == player_id {
                        commands.entity(e).despawn();
                    }
                }
                remotes.0.remove(&player_id);
            }
            ServerTcp::MatchState { .. } | ServerTcp::Welcome { .. } | ServerTcp::Reject { .. } => {}
        }
    }
}

// ============================ UDP + reconciliation ============================

fn client_udp_recv_and_reconcile(
    mut net: ResMut<NetClient>,
    mut history: ResMut<PredictionHistory>,
    mut remotes: ResMut<RemoteBuffers>,
    mut clock: ResMut<InterpClock>,
    mut local_q: Query<&mut Transform, With<LocalPlayer>>,
) {
    let payloads = net.udp_recv_ready();
    let my_id = net.my_id;

    let mut newest: Option<ServerUdp> = None;
    for p in payloads {
        let Ok(snap) = postcard::from_bytes::<ServerUdp>(&p) else {
            continue;
        };
        // Feeds the interpolation buffers with all remotes.
        for (id, pos, _ack) in &snap.players {
            if *id == my_id {
                continue;
            }
            let buf = remotes.0.entry(*id).or_default();
            if buf.back().is_none_or(|(t, _)| snap.server_tick > *t) {
                buf.push_back((snap.server_tick, Vec2::new(pos[0], pos[1])));
                while buf.len() > REMOTE_BUFFER_CAP {
                    buf.pop_front();
                }
            }
        }
        clock.latest_server_tick = clock.latest_server_tick.max(snap.server_tick);
        if newest
            .as_ref()
            .is_none_or(|n| snap.server_tick > n.server_tick)
        {
            newest = Some(snap);
        }
    }

    let Some(snap) = newest else {
        return;
    };
    let Some((_, pos, acked)) = snap.players.iter().find(|(id, _, _)| *id == my_id) else {
        return;
    };
    reconcile(
        &mut history,
        *acked,
        Vec2::new(pos[0], pos[1]),
        &mut local_q,
    );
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

fn sample_and_predict(
    actions: Res<Actions>,
    mut history: ResMut<PredictionHistory>,
    mut local_q: Query<&mut Transform, With<LocalPlayer>>,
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
}

fn send_input_udp(mut net: ResMut<NetClient>, history: Res<PredictionHistory>) {
    let tick = history.tick;
    let start = tick.saturating_sub(INPUT_REDUNDANCY as u32 - 1);
    let inputs: Vec<[f32; 2]> = (start..=tick)
        .map(|t| {
            let mv = history.inputs[(t as usize) % HISTORY_LEN];
            [mv.x, mv.y]
        })
        .collect();
    let msg = ClientUdp {
        player_id: net.my_id,
        token: net.token,
        first_tick: start,
        inputs,
    };
    if let Ok(bytes) = postcard::to_allocvec(&msg) {
        net.udp_send(bytes);
    } else {
        net.flush_send();
    }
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

fn handle_escape(
    keyboard: Res<ButtonInput<KeyCode>>,
    mut next_state: ResMut<NextState<GameState>>,
) {
    if keyboard.just_pressed(KeyCode::Escape) {
        next_state.set(GameState::Menu);
    }
}

fn teardown(
    net: Option<ResMut<NetClient>>,
    mut commands: Commands,
    players: Query<Entity, With<Player>>,
) {
    if let Some(mut net) = net {
        let _ = write_frame(&mut net.tcp, &ClientTcp::Bye);
    }
    for e in &players {
        commands.entity(e).despawn();
    }
    commands.remove_resource::<NetClient>();
    commands.remove_resource::<PredictionHistory>();
    commands.remove_resource::<RemoteBuffers>();
    commands.remove_resource::<InterpClock>();
}
