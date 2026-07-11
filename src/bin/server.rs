//! Headless authoritative server binary: `cargo run --bin server`.
//!
//! Runs Bevy with `MinimalPlugins` (no window/render) in a fixed-tick simulation
//! loop. The crate's render features are still compiled (features are crate-wide),
//! but none of that initializes at runtime.

use bevy::app::ScheduleRunnerPlugin;
use bevy::log::LogPlugin;
use bevy::prelude::*;
use bevy_game::net::server::NetServerPlugin;
use bevy_game::net::shared::TICK_HZ;
use std::time::Duration;

fn main() {
    App::new()
        .add_plugins(
            MinimalPlugins.set(ScheduleRunnerPlugin::run_loop(
                // Wakes ~4x per tick; the Time<Fixed> accumulator guarantees
                // exactly 60 FixedUpdate/s regardless of loop jitter.
                Duration::from_secs_f64(1.0 / (TICK_HZ * 4.0)),
            )),
        )
        // LogPlugin is not part of MinimalPlugins; added to get `info!`.
        .add_plugins(LogPlugin::default())
        .insert_resource(Time::<Fixed>::from_hz(TICK_HZ))
        .add_plugins(NetServerPlugin)
        .run();
}
