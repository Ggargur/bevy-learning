use bevy::input::mouse::AccumulatedMouseMotion;
use bevy::prelude::*;
use std::f32::consts::FRAC_PI_2;

use crate::GameState;
use crate::actions::game_control::{GameControl, get_movement};

mod game_control;

/// Mouse look sensitivity (radians per pixel of motion).
const MOUSE_SENSITIVITY: f32 = 0.0025;
/// Keep the pitch just short of straight up/down to avoid gimbal flips.
const PITCH_LIMIT: f32 = FRAC_PI_2 - 0.01;

pub struct ActionsPlugin;

// Listens for keyboard + mouse input and converts it into [`Actions`], the input
// contract the prediction system consumes.
impl Plugin for ActionsPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<Actions>().add_systems(
            Update,
            set_movement_actions.run_if(in_state(GameState::Playing)),
        );
    }
}

/// The per-frame input the game acts on. Split by concern: `move_world`, `yaw`
/// and `jump` are **simulation** input (sent to the server and predicted);
/// `pitch` is **presentation** input (drives only the local camera and is never
/// networked).
#[derive(Default, Resource)]
pub struct Actions {
    /// Horizontal wish-direction in world space (`x`, `z`), normalized, or `None`.
    pub move_world: Option<Vec2>,
    /// Accumulated look yaw (radians about +Y).
    pub yaw: f32,
    /// Accumulated look pitch (radians), clamped to just under ±90°.
    pub pitch: f32,
    /// Whether the jump key is held this frame.
    pub jump: bool,
}

pub fn set_movement_actions(
    mut actions: ResMut<Actions>,
    keyboard_input: Res<ButtonInput<KeyCode>>,
    mouse_motion: Res<AccumulatedMouseMotion>,
) {
    // --- Look: accumulate yaw/pitch from raw mouse delta (already per-frame). ---
    let delta = mouse_motion.delta;
    if delta != Vec2::ZERO {
        actions.yaw -= delta.x * MOUSE_SENSITIVITY;
        actions.pitch = (actions.pitch - delta.y * MOUSE_SENSITIVITY).clamp(-PITCH_LIMIT, PITCH_LIMIT);
    }

    // --- Movement: WASD in local space, rotated into world space by the yaw. ---
    // This is the only place trig runs; it stays client-side so the server never
    // needs it (a determinism requirement — see net::shared).
    let forward = get_movement(GameControl::Forward, &keyboard_input)
        - get_movement(GameControl::Back, &keyboard_input);
    let strafe = get_movement(GameControl::Right, &keyboard_input)
        - get_movement(GameControl::Left, &keyboard_input);

    let look = Quat::from_rotation_y(actions.yaw);
    let fwd_dir = (look * Vec3::NEG_Z).xz();
    let right_dir = (look * Vec3::X).xz();
    let wish = fwd_dir * forward + right_dir * strafe;

    actions.move_world = if wish != Vec2::ZERO {
        Some(wish.normalize())
    } else {
        None
    };

    actions.jump = keyboard_input.pressed(KeyCode::Space);
}
