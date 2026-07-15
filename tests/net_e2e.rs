//! End-to-end test: brings up the real server (`NetServerPlugin`) on a thread and
//! acts as a raw client speaking the real wire protocol (same types the game
//! client uses). Covers handshake, roster, join/leave, and the authoritative
//! simulation over UDP.

use bevy::app::ScheduleRunnerPlugin;
use bevy::prelude::*;
use bevy_game::net::protocol::{ClientTcp, ClientUdp, PROTOCOL_VERSION, ServerTcp, ServerUdp};
use bevy_game::net::server::NetServerPlugin;
use bevy_game::net::shared::{PLAYER_SPEED, TICK_DT, TICK_HZ};
use serde::Serialize;
use std::io::{Read, Write};
use std::net::{TcpStream, UdpSocket};
use std::time::Duration;

fn write_frame<T: Serialize>(stream: &mut TcpStream, msg: &T) {
    let payload = postcard::to_allocvec(msg).unwrap();
    stream
        .write_all(&(payload.len() as u32).to_le_bytes())
        .unwrap();
    stream.write_all(&payload).unwrap();
}

fn read_frame(stream: &mut TcpStream) -> std::io::Result<Vec<u8>> {
    let mut len = [0u8; 4];
    stream.read_exact(&mut len)?;
    let n = u32::from_le_bytes(len) as usize;
    let mut buf = vec![0u8; n];
    stream.read_exact(&mut buf)?;
    Ok(buf)
}

#[test]
fn full_session_handshake_movement_and_join_leave() {
    const TCP: &str = "127.0.0.1:15300";
    const UDP: &str = "127.0.0.1:15301";
    unsafe {
        std::env::set_var("SERVER_TCP_ADDR", TCP);
        std::env::set_var("SERVER_UDP_ADDR", UDP);
    }

    // Real server on a thread, stepped manually (without using run()).
    std::thread::spawn(|| {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins.set(ScheduleRunnerPlugin::run_loop(
            Duration::from_secs_f64(1.0 / (TICK_HZ * 4.0)),
        )))
        .insert_resource(Time::<Fixed>::from_hz(TICK_HZ))
        .add_plugins(NetServerPlugin);
        loop {
            app.update();
            std::thread::sleep(Duration::from_millis(2));
        }
    });
    std::thread::sleep(Duration::from_millis(400)); // let the bind happen

    // --- Client A: handshake ---
    let mut tcp_a = TcpStream::connect(TCP).unwrap();
    tcp_a.set_nodelay(true).ok();
    write_frame(
        &mut tcp_a,
        &ClientTcp::Hello {
            protocol: PROTOCOL_VERSION,
        },
    );
    let welcome_a: ServerTcp = postcard::from_bytes(&read_frame(&mut tcp_a).unwrap()).unwrap();
    let (id_a, token_a, udp_port) = match welcome_a {
        ServerTcp::Welcome {
            player_id,
            token,
            udp_port,
            current_players,
        } => {
            assert!(current_players.is_empty(), "A should be the first");
            (player_id, token, udp_port)
        }
        other => panic!("expected Welcome, got {other:?}"),
    };

    // --- Client B: handshake, should see A in the roster ---
    let mut tcp_b = TcpStream::connect(TCP).unwrap();
    tcp_b.set_nodelay(true).ok();
    write_frame(
        &mut tcp_b,
        &ClientTcp::Hello {
            protocol: PROTOCOL_VERSION,
        },
    );
    let welcome_b: ServerTcp = postcard::from_bytes(&read_frame(&mut tcp_b).unwrap()).unwrap();
    let id_b = match welcome_b {
        ServerTcp::Welcome {
            player_id,
            current_players,
            ..
        } => {
            assert!(
                current_players.iter().any(|(id, _, _)| *id == id_a),
                "B should see A in the roster"
            );
            player_id
        }
        other => panic!("expected Welcome, got {other:?}"),
    };
    assert_ne!(id_a, id_b);

    // A should receive PlayerJoined(B) via TCP.
    tcp_a
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let joined: ServerTcp = postcard::from_bytes(&read_frame(&mut tcp_a).unwrap()).unwrap();
    assert!(
        matches!(joined, ServerTcp::PlayerJoined { player_id, .. } if player_id == id_b),
        "expected PlayerJoined(B), got {joined:?}"
    );

    // --- Authoritative movement: A sends +x inputs via UDP ---
    let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
    udp.connect(("127.0.0.1", udp_port)).unwrap();
    udp.set_read_timeout(Some(Duration::from_millis(200))).unwrap();

    let mut last_pos = [0f32; 3];
    let mut last_ack = 0u32;
    let mut saw_both = false;
    for tick in 1..=90u32 {
        let start = tick.saturating_sub(7);
        let inputs: Vec<_> = (start..=tick).map(|_| ([1.0, 0.0], 0.0, false)).collect();
        let msg = ClientUdp {
            player_id: id_a,
            token: token_a,
            first_tick: start,
            inputs,
        };
        udp.send(&postcard::to_allocvec(&msg).unwrap()).unwrap();

        let mut buf = [0u8; 1500];
        if let Ok(n) = udp.recv(&mut buf) {
            let snap: ServerUdp = postcard::from_bytes(&buf[..n]).unwrap();
            if snap.players.len() >= 2 {
                saw_both = true;
            }
            if let Some((_, pos, _vel_y, _yaw, ack)) =
                snap.players.iter().find(|(id, _, _, _, _)| *id == id_a)
            {
                last_pos = *pos;
                last_ack = *ack;
            }
        }
        std::thread::sleep(Duration::from_millis(8));
    }

    assert!(last_ack > 0, "server processed no input");
    assert!(saw_both, "snapshot never contained both players");
    assert!(last_pos[0] > 0.0, "player did not move in +x: {last_pos:?}");
    assert!(last_pos[1].abs() < 1e-3, "y should stay 0: {last_pos:?}");
    assert!(last_pos[2].abs() < 1e-3, "z should stay 0: {last_pos:?}");
    // The server consumes 1 input per tick, all +x -> pos.x == ack * speed * dt.
    let expected = last_ack as f32 * PLAYER_SPEED * TICK_DT;
    assert!(
        (last_pos[0] - expected).abs() < 2.0,
        "pos.x {} diverges from expected {expected} (ack={last_ack})",
        last_pos[0]
    );

    // --- B disconnects: A should receive PlayerLeft(B) ---
    drop(tcp_b);
    let left = loop {
        match read_frame(&mut tcp_a) {
            Ok(bytes) => {
                let msg: ServerTcp = postcard::from_bytes(&bytes).unwrap();
                if matches!(msg, ServerTcp::PlayerLeft { .. }) {
                    break msg;
                }
                // ignore other messages (e.g. MatchState) until PlayerLeft
            }
            Err(e) => panic!("expected PlayerLeft, read error: {e}"),
        }
    };
    assert!(
        matches!(left, ServerTcp::PlayerLeft { player_id } if player_id == id_b),
        "expected PlayerLeft(B), got {left:?}"
    );
}

/// Checks that a wrong UDP token is rejected (the player does not move).
#[test]
fn udp_rejects_wrong_token() {
    const TCP: &str = "127.0.0.1:15310";
    const UDP: &str = "127.0.0.1:15311";
    unsafe {
        std::env::set_var("SERVER_TCP_ADDR", TCP);
        std::env::set_var("SERVER_UDP_ADDR", UDP);
    }
    std::thread::spawn(|| {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins.set(ScheduleRunnerPlugin::run_loop(
            Duration::from_secs_f64(1.0 / (TICK_HZ * 4.0)),
        )))
        .insert_resource(Time::<Fixed>::from_hz(TICK_HZ))
        .add_plugins(NetServerPlugin);
        loop {
            app.update();
            std::thread::sleep(Duration::from_millis(2));
        }
    });
    std::thread::sleep(Duration::from_millis(400));

    let mut tcp = TcpStream::connect(TCP).unwrap();
    write_frame(
        &mut tcp,
        &ClientTcp::Hello {
            protocol: PROTOCOL_VERSION,
        },
    );
    let (id, good_token, udp_port) =
        match postcard::from_bytes::<ServerTcp>(&read_frame(&mut tcp).unwrap()).unwrap() {
            ServerTcp::Welcome {
                player_id,
                token,
                udp_port,
                ..
            } => (player_id, token, udp_port),
            other => panic!("expected Welcome, got {other:?}"),
        };
    assert_ne!(good_token, 0);

    let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
    udp.connect(("127.0.0.1", udp_port)).unwrap();
    udp.set_read_timeout(Some(Duration::from_millis(200))).unwrap();

    // Sends +x inputs with the WRONG token.
    let wrong = good_token.wrapping_add(1);
    let mut last_x = 0f32;
    for tick in 1..=40u32 {
        let msg = ClientUdp {
            player_id: id,
            token: wrong,
            first_tick: tick,
            inputs: vec![([1.0, 0.0], 0.0, false)],
        };
        udp.send(&postcard::to_allocvec(&msg).unwrap()).unwrap();
        let mut buf = [0u8; 1500];
        if let Ok(n) = udp.recv(&mut buf) {
            let snap: ServerUdp = postcard::from_bytes(&buf[..n]).unwrap();
            if let Some((_, pos, _, _, _)) = snap.players.iter().find(|(pid, _, _, _, _)| *pid == id)
            {
                last_x = pos[0];
            }
        }
        std::thread::sleep(Duration::from_millis(8));
    }
    assert!(
        last_x.abs() < 1e-3,
        "wrong token should not move the player, but x={last_x}"
    );
}
