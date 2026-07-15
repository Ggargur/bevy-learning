//! The static 3D environment: a ground plane and a light. Spawned while playing
//! and torn down on exit. Independent of the netcode and of any player.

use bevy::camera::visibility::RenderLayers;
use bevy::prelude::*;

use crate::GameState;

/// Half-extent of the square ground plane.
const GROUND_SIZE: f32 = 200.0;

pub struct WorldPlugin;

impl Plugin for WorldPlugin {
    fn build(&self, app: &mut App) {
        app.add_systems(OnEnter(GameState::Playing), setup_world)
            .add_systems(OnExit(GameState::Playing), cleanup_world);
    }
}

/// Marks entities belonging to the game world so they can be despawned together.
#[derive(Component)]
struct WorldScene;

fn setup_world(
    mut commands: Commands,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
) {
    // Ground plane at y == 0, matching the simulation's ground clamp.
    commands.spawn((
        Mesh3d(meshes.add(Plane3d::default().mesh().size(GROUND_SIZE, GROUND_SIZE))),
        MeshMaterial3d(materials.add(StandardMaterial {
            base_color: Color::srgb(0.3, 0.5, 0.3),
            perceptual_roughness: 1.0,
            ..default()
        })),
        WorldScene,
    ));

    // One directional light, on both render layers so it lights the world model
    // (layer 0) and the viewmodel (layer 1) alike.
    commands.spawn((
        DirectionalLight {
            shadows_enabled: true,
            ..default()
        },
        Transform::from_xyz(4.0, 8.0, 4.0).looking_at(Vec3::ZERO, Vec3::Y),
        RenderLayers::from_layers(&[0, 1]),
        WorldScene,
    ));
}

fn cleanup_world(mut commands: Commands, scene: Query<Entity, With<WorldScene>>) {
    for e in &scene {
        commands.entity(e).despawn();
    }
}
