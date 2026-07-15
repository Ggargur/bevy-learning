use crate::GameState;
use crate::net::protocol::PlayerId;
use bevy::prelude::*;

pub struct PlayerPlugin;

/// A player in the match. Spawning and movement are driven by the network (see
/// [`crate::net::client`]); this module owns the components and the seam that
/// turns logical state into a rendered `Transform`.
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

/// Authoritative/predicted logical state of a player. This is the **only**
/// interface between the netcode and everything that draws the game: `net`
/// writes it, presentation (`view`) reads it. Keeping the seam here means the
/// simulation never needs to know about cameras, models or `Transform`.
///
/// It *requires* the spatial/visibility components so the netcode can spawn a
/// player with logical state alone and let this seam pull in the rendering
/// scaffolding — the netcode never names `Transform` or `Visibility` itself.
#[derive(Component, Clone, Copy, Debug, Default)]
#[require(Transform, Visibility)]
pub struct PlayerState {
    /// World position; `y == 0` is the ground plane.
    pub pos: Vec3,
    /// Vertical velocity, carried so jumps reconcile exactly after a rollback.
    pub vel_y: f32,
    /// Body facing (radians about +Y). Orients remotes and the local body.
    pub yaw: f32,
}

impl Plugin for PlayerPlugin {
    fn build(&self, app: &mut App) {
        // Presentation-side seam: mirror the logical state onto the transform.
        // Runs in PostUpdate before transform propagation so it always sees the
        // freshest state, whether it came from FixedUpdate prediction or Update
        // interpolation.
        app.add_systems(
            PostUpdate,
            sync_state_to_transform
                .run_if(in_state(GameState::Playing))
                .before(TransformSystems::Propagate),
        );
    }
}

/// Copies each player's logical [`PlayerState`] onto its `Transform`: position
/// plus body yaw. Pitch is a local-only, camera-side concern and is applied
/// separately (see `view`), so it never touches the body rotation here.
fn sync_state_to_transform(mut q: Query<(&PlayerState, &mut Transform)>) {
    for (state, mut tf) in &mut q {
        tf.translation = state.pos;
        tf.rotation = Quat::from_rotation_y(state.yaw);
    }
}
