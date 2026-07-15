//! Fixed-tick simulation shared between client and server.
//!
//! The authoritative server, client prediction, and rollback re-simulation all
//! call exactly the same step function. This is what makes reconciliation
//! possible: given the same inputs, the same machine produces the same result.
//!
//! Determinism rule: this module only ever does `+ - * clamp compare`, which are
//! IEEE-consistent across machines. It never calls trigonometry. The client turns
//! the player's look direction into a *world-space* movement vector before it
//! reaches the wire (see `actions`), so the simulation only integrates it.

use bevy::math::{Vec2, Vec3};

/// Simulation rate. Both apps must insert `Time::<Fixed>::from_hz(TICK_HZ)`
/// explicitly — Bevy's default is 64Hz and would make client and server diverge.
pub const TICK_HZ: f64 = 60.0;

/// Time delta of one tick. **Constant** — the simulation never uses `time.delta_secs()`,
/// because rollback re-simulation runs outside any Bevy schedule.
pub const TICK_DT: f32 = 1.0 / 60.0;

/// Horizontal player speed in units (~meters) per second. The models are
/// meter-scale, so this is a walking speed, not the old 2D pixel value.
pub const PLAYER_SPEED: f32 = 6.0;

/// Downward acceleration in units per second squared.
pub const GRAVITY: f32 = 20.0;

/// Upward velocity imparted by a jump, in units per second.
pub const JUMP_SPEED: f32 = 8.0;

/// The single simulation step function.
///
/// `movement` is a horizontal wish-direction **already in world space** (x → world
/// x, y → world z), normalized or zero. `jump` requests a jump, honored only when
/// grounded. Returns the new position and vertical velocity.
pub fn apply_input(pos: Vec3, vel_y: f32, movement: Vec2, jump: bool, dt: f32) -> (Vec3, f32) {
    // Grounded test happens before gravity so a jump on the landing tick works.
    let grounded = pos.y <= 0.0 && vel_y <= 0.0;
    let mut vy = vel_y;
    if grounded && jump {
        vy = JUMP_SPEED;
    }
    vy -= GRAVITY * dt;

    let mut p = pos;
    p.x += movement.x * PLAYER_SPEED * dt;
    p.z += movement.y * PLAYER_SPEED * dt;
    p.y += vy * dt;

    if p.y <= 0.0 {
        p.y = 0.0;
        vy = 0.0;
    }
    (p, vy)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(start: Vec3, inputs: &[(Vec2, bool)]) -> (Vec3, f32) {
        let mut p = start;
        let mut vy = 0.0;
        for &(mv, jump) in inputs {
            let (np, nvy) = apply_input(p, vy, mv, jump, TICK_DT);
            p = np;
            vy = nvy;
        }
        (p, vy)
    }

    #[test]
    fn resimulation_is_deterministic() {
        // Simulating from a state with a sequence of inputs must yield the
        // same result as re-simulating the same sequence from the same start.
        let inputs = [
            (Vec2::new(1.0, 0.0), false),
            (Vec2::new(0.0, 1.0), true),
            (Vec2::ZERO, false),
            (Vec2::new(-1.0, -1.0).normalize(), false),
        ];
        let start = Vec3::new(3.0, 0.0, -2.0);
        assert_eq!(run(start, &inputs), run(start, &inputs));
    }

    #[test]
    fn falls_back_to_the_ground() {
        // From up high with no input, gravity pulls the player back to y == 0.
        let mut p = Vec3::new(0.0, 5.0, 0.0);
        let mut vy = 0.0;
        for _ in 0..600 {
            (p, vy) = apply_input(p, vy, Vec2::ZERO, false, TICK_DT);
        }
        assert_eq!(p.y, 0.0);
        assert_eq!(vy, 0.0);
    }
}
