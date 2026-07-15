//! Presentation layer for players.
//!
//! Everything visual about a player lives here and depends only on the logical
//! seam ([`PlayerState`] + the marker components) plus the loaded [`ModelAssets`].
//! The netcode never references a camera, model or `Transform`; this module turns
//! its output into something on screen.
//!
//! - The local player gets a first-person camera rig and a viewmodel (hands +
//!   sword) rendered on a dedicated [`RenderLayers`] so it draws on top and is
//!   never visible to anyone else.
//! - Remote players get the `human` character model.

use bevy::camera::visibility::RenderLayers;
use bevy::prelude::*;
use bevy::scene::SceneInstanceReady;
use bevy::window::{CursorGrabMode, CursorOptions, PrimaryWindow};

use crate::GameState;
use crate::actions::Actions;
use crate::loading::ModelAssets;
use crate::player::{LocalPlayer, RemotePlayer};

/// Render layer the viewmodel (and its camera) live on. Layer 0 is everything else.
const VIEW_MODEL_LAYER: usize = 1;
/// Camera height above the player's feet.
const EYE_HEIGHT: f32 = 1.6;

pub struct ViewPlugin;

impl Plugin for ViewPlugin {
    fn build(&self, app: &mut App) {
        app.add_observer(propagate_viewmodel_layers)
            .add_systems(OnEnter(GameState::Playing), grab_cursor)
            .add_systems(OnExit(GameState::Playing), release_cursor)
            .add_systems(
                Update,
                (setup_local_view, setup_remote_view, apply_camera_pitch)
                    .run_if(in_state(GameState::Playing)),
            );
    }
}

// ============================ Markers ============================

/// Child of the player root that carries the look pitch. Yaw lives on the root
/// (from `PlayerState`), pitch here, so the body yaws but only the view tilts.
#[derive(Component)]
struct CameraPivot;

/// The main first-person camera (world model, layer 0).
#[derive(Component)]
struct FpsCamera;

/// Root of a spawned viewmodel scene; its meshes are pushed onto the viewmodel layer.
#[derive(Component)]
struct ViewModel;

// ============================ Local player rig ============================

/// Builds the first-person camera rig and viewmodel when the local player appears.
fn setup_local_view(
    mut commands: Commands,
    models: Res<ModelAssets>,
    new_local: Query<Entity, Added<LocalPlayer>>,
) {
    let view_layer = RenderLayers::layer(VIEW_MODEL_LAYER);
    for player in &new_local {
        commands.entity(player).with_children(|root| {
            root.spawn((
                CameraPivot,
                Transform::from_xyz(0.0, EYE_HEIGHT, 0.0),
                Visibility::default(),
            ))
            .with_children(|pivot| {
                // World-model camera: renders layer 0 (default) with a wide FOV.
                pivot.spawn((
                    FpsCamera,
                    Camera3d::default(),
                    Projection::from(PerspectiveProjection {
                        fov: 75.0_f32.to_radians(),
                        ..default()
                    }),
                ));
                // Viewmodel camera: renders only layer 1, on top of the world.
                pivot.spawn((
                    Camera3d::default(),
                    Camera {
                        order: 1,
                        clear_color: ClearColorConfig::None,
                        ..default()
                    },
                    Projection::from(PerspectiveProjection {
                        fov: 60.0_f32.to_radians(),
                        ..default()
                    }),
                    view_layer.clone(),
                ));
                // Hands + sword, positioned in front of the view on the viewmodel
                // layer. Offsets/scale/rotation are art-dependent tuning knobs —
                // adjust to taste for the specific models.
                // The hand model is ~7 units long and the sword ~1, so they use
                // independent scales to look proportional. Offsets/scale are
                // art-dependent tuning knobs — adjust to taste.
                pivot.spawn((
                    ViewModel,
                    SceneRoot(models.hands.clone()),
                    Transform::from_xyz(0.32, -0.55, -0.75).with_scale(Vec3::splat(0.07)),
                    view_layer.clone(),
                ));
                pivot.spawn((
                    ViewModel,
                    SceneRoot(models.sword.clone()),
                    Transform::from_xyz(0.28, -0.4, -0.8).with_scale(Vec3::splat(0.35)),
                    view_layer.clone(),
                ));
            });
        });
    }
}

/// Tilts the camera pivot to match the accumulated look pitch (local-only input).
fn apply_camera_pitch(actions: Res<Actions>, mut pivots: Query<&mut Transform, With<CameraPivot>>) {
    if let Ok(mut tf) = pivots.single_mut() {
        tf.rotation = Quat::from_rotation_x(actions.pitch);
    }
}

// ============================ Remote players ============================

/// Attaches the character model to a remote player when it appears.
fn setup_remote_view(
    mut commands: Commands,
    models: Res<ModelAssets>,
    new_remote: Query<Entity, Added<RemotePlayer>>,
) {
    for player in &new_remote {
        commands.entity(player).with_child((
            SceneRoot(models.human.clone()),
            // human.glb spans y ∈ [-0.978, 1.026] (~2 m, origin at the waist);
            // lift it so the feet rest on the ground plane at y == 0.
            Transform::from_xyz(0.0, 0.98, 0.0),
        ));
    }
}

// ============================ Render-layer propagation ============================

/// `RenderLayers` does not propagate into a spawned scene's descendants, so once a
/// viewmodel scene is ready we push the layer onto every mesh it contains — without
/// this the arms would render on the world camera and clip through geometry.
fn propagate_viewmodel_layers(
    ready: On<SceneInstanceReady>,
    is_viewmodel: Query<(), With<ViewModel>>,
    children: Query<&Children>,
    mut commands: Commands,
) {
    let root = ready.event().entity;
    if is_viewmodel.get(root).is_err() {
        return;
    }
    let layer = RenderLayers::layer(VIEW_MODEL_LAYER);
    let mut stack = vec![root];
    while let Some(e) = stack.pop() {
        commands.entity(e).insert(layer.clone());
        if let Ok(kids) = children.get(e) {
            stack.extend(kids.iter());
        }
    }
}

// ============================ Cursor ============================

fn grab_cursor(mut windows: Query<&mut CursorOptions, With<PrimaryWindow>>) {
    if let Ok(mut cursor) = windows.single_mut() {
        // `Confined` is the portable choice (X11 does not support `Locked`).
        cursor.grab_mode = CursorGrabMode::Confined;
        cursor.visible = false;
    }
}

fn release_cursor(mut windows: Query<&mut CursorOptions, With<PrimaryWindow>>) {
    if let Ok(mut cursor) = windows.single_mut() {
        cursor.grab_mode = CursorGrabMode::None;
        cursor.visible = true;
    }
}
