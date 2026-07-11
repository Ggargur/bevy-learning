//! Network protocol: wire messages, identifiers, and constants.
//!
//! Wire types use `[f32; 2]` instead of `Vec2` because Bevy's feature list in
//! this crate does not enable glam's serde integration. The conversions to/from
//! `Vec2` are concentrated in the client/server systems.

use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u16 = 1;
pub const DEFAULT_TCP_PORT: u16 = 5000;
pub const DEFAULT_UDP_PORT: u16 = 5001;

/// How many recent input ticks each UDP packet resends. Cheap redundancy
/// that makes the loss of a single datagram invisible to the server.
pub const INPUT_REDUNDANCY: usize = 8;

/// Stable identifier of a player within a match.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct PlayerId(pub u32);

/// Reliable messages from client to server (TCP).
#[derive(Serialize, Deserialize, Debug)]
pub enum ClientTcp {
    Hello { protocol: u16 },
    Bye,
}

/// Reliable messages from server to client (TCP).
#[derive(Serialize, Deserialize, Debug)]
pub enum ServerTcp {
    /// Response to `Hello`: assigns identity and reports who is already in the match.
    Welcome {
        player_id: PlayerId,
        /// Authenticates this client's UDP packets.
        token: u64,
        /// Server's UDP port.
        udp_port: u16,
        current_players: Vec<(PlayerId, [f32; 2])>,
    },
    PlayerJoined {
        player_id: PlayerId,
        pos: [f32; 2],
    },
    PlayerLeft {
        player_id: PlayerId,
    },
    /// Reserved for growth (scoreboard, match phase, etc.).
    MatchState {
        tick: u32,
    },
    Reject {
        reason: String,
    },
}

/// Input packet from client to server (UDP).
///
/// `inputs[i]` corresponds to tick `first_tick + i` (redundant window, from oldest
/// to newest). Ticks are counted in the client's own tick space, starting at 0
/// when it joins the match.
#[derive(Serialize, Deserialize, Debug)]
pub struct ClientUdp {
    pub player_id: PlayerId,
    pub token: u64,
    pub first_tick: u32,
    pub inputs: Vec<[f32; 2]>,
}

/// Authoritative snapshot from server to clients (UDP, broadcast).
///
/// For each player: `(id, position, last CLIENT input tick processed)`.
/// The last field is what the client uses as its reconciliation point, compared
/// in its own tick space.
#[derive(Serialize, Deserialize, Debug)]
pub struct ServerUdp {
    pub server_tick: u32,
    pub players: Vec<(PlayerId, [f32; 2], u32)>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_udp_roundtrips() {
        let msg = ClientUdp {
            player_id: PlayerId(7),
            token: 0xDEAD_BEEF_CAFE_0001,
            first_tick: 42,
            inputs: vec![[1.0, 0.0], [0.0, -1.0], [0.5, 0.5]],
        };
        let bytes = postcard::to_allocvec(&msg).unwrap();
        let back: ClientUdp = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(back.player_id, msg.player_id);
        assert_eq!(back.token, msg.token);
        assert_eq!(back.first_tick, msg.first_tick);
        assert_eq!(back.inputs, msg.inputs);
    }

    #[test]
    fn server_udp_roundtrips() {
        let msg = ServerUdp {
            server_tick: 1000,
            players: vec![(PlayerId(1), [10.0, 20.0], 998), (PlayerId(2), [-5.0, 0.0], 1000)],
        };
        let bytes = postcard::to_allocvec(&msg).unwrap();
        let back: ServerUdp = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(back.server_tick, msg.server_tick);
        assert_eq!(back.players, msg.players);
    }
}
