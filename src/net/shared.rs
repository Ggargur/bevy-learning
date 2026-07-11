//! Fixed-tick simulation shared between client and server.
//!
//! The authoritative server, client prediction, and rollback re-simulation all
//! call exactly the same step function. This is what makes reconciliation
//! possible: given the same inputs, the same machine produces the same result.

use bevy::math::Vec2;

/// Simulation rate. Both apps must insert `Time::<Fixed>::from_hz(TICK_HZ)`
/// explicitly — Bevy's default is 64Hz and would make client and server diverge.
pub const TICK_HZ: f64 = 60.0;

/// Time delta of one tick. **Constant** — the simulation never uses `time.delta_secs()`,
/// because rollback re-simulation runs outside any Bevy schedule.
pub const TICK_DT: f32 = 1.0 / 60.0;

/// Player speed in units per second.
pub const PLAYER_SPEED: f32 = 150.0;

/// The single simulation step function.
///
/// `movement` must be a direction vector (normalized or zero).
pub fn apply_input(pos: Vec2, movement: Vec2, dt: f32) -> Vec2 {
    pos + movement * PLAYER_SPEED * dt
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resimulation_is_deterministic() {
        // Simulating from a state with a sequence of inputs must yield the
        // same result as re-simulating the same sequence from the same start.
        let inputs = [
            Vec2::new(1.0, 0.0),
            Vec2::new(0.0, 1.0),
            Vec2::ZERO,
            Vec2::new(-1.0, -1.0).normalize(),
        ];
        let run = |start: Vec2| {
            let mut p = start;
            for i in inputs {
                p = apply_input(p, i, TICK_DT);
            }
            p
        };
        let start = Vec2::new(3.0, -2.0);
        assert_eq!(run(start), run(start));
    }
}
