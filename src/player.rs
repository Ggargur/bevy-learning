use crate::net::protocol::PlayerId;
use bevy::prelude::*;

pub struct PlayerPlugin;

/// A player in the match. Spawning and movement are now driven by the
/// network (see [`crate::net::client`]); this plugin only defines the components.
#[derive(Component)]
pub struct Player {
    pub id: PlayerId,
}

/// Marks the player controlled by this client. Target of prediction + rollback.
#[derive(Component)]
pub struct LocalPlayer;

/// Marks a remote player. Target of interpolation.
#[derive(Component)]
pub struct RemotePlayer;

impl Plugin for PlayerPlugin {
    fn build(&self, _app: &mut App) {
        // Local movement lives in `net::client` (FixedUpdate + rollback).
    }
}
