"""Convert the FBX models used by the game into GLB (glTF binary) with embedded
textures, which is the only 3D scene format Bevy loads natively.

Run headless:
    blender --background --python tools/convert_models.py

Output goes to assets/glb/ (tracked in git; assets/models/ is gitignored).
For each model we import the FBX, make sure the Principled BSDF base color is
wired to the sibling PNG texture (the FBX files don't reference them), apply
transforms, and export an embedded GLB. Bounding-box dimensions are printed so
the in-engine scale can be tuned.
"""

import os
import bpy

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
OUT_DIR = os.path.join(ROOT, "assets", "glb")

# (fbx path, base-color png path, output glb name)
MODELS = [
    ("assets/models/hands/hand.fbx", "assets/models/hands/base.png", "hands.glb"),
    (
        "assets/models/weapons/Swords/RustedSword/rustedsword_01/rustedsword_01.fbx",
        "assets/models/weapons/Swords/RustedSword/rustedsword_01/base.png",
        "rustedsword.glb",
    ),
    ("assets/models/human/human.fbx", "assets/models/human/_human_male_default.png", "human.glb"),
]


def assign_base_color(png_abs):
    """Ensure every material's Principled BSDF base color has an image texture."""
    if not os.path.exists(png_abs):
        print(f"  WARNING: texture not found: {png_abs}")
        return
    image = bpy.data.images.load(png_abs, check_existing=True)
    for mat in bpy.data.materials:
        if not mat.use_nodes or mat.node_tree is None:
            continue
        bsdf = next((n for n in mat.node_tree.nodes if n.type == "BSDF_PRINCIPLED"), None)
        if bsdf is None:
            continue
        base = bsdf.inputs["Base Color"]
        if base.is_linked:
            continue  # already textured
        tex = mat.node_tree.nodes.new("ShaderNodeTexImage")
        tex.image = image
        mat.node_tree.links.new(tex.outputs["Color"], base)


def convert(fbx_rel, png_rel, out_name):
    print(f"Converting {fbx_rel} -> {out_name}")
    bpy.ops.wm.read_factory_settings(use_empty=True)
    bpy.ops.import_scene.fbx(filepath=os.path.join(ROOT, fbx_rel))

    assign_base_color(os.path.join(ROOT, png_rel))

    # Apply object transforms so the exported mesh is in a clean local space.
    bpy.ops.object.select_all(action="SELECT")
    meshes = [o for o in bpy.context.selected_objects if o.type == "MESH"]
    if meshes:
        bpy.context.view_layer.objects.active = meshes[0]
        bpy.ops.object.transform_apply(location=True, rotation=True, scale=True)
        for o in meshes:
            print(f"  {o.name} dimensions: {tuple(round(d, 3) for d in o.dimensions)}")

    os.makedirs(OUT_DIR, exist_ok=True)
    bpy.ops.export_scene.gltf(
        filepath=os.path.join(OUT_DIR, out_name),
        export_format="GLB",
        export_yup=True,
    )
    print(f"  wrote {out_name}")


def main():
    for fbx_rel, png_rel, out_name in MODELS:
        convert(fbx_rel, png_rel, out_name)
    print("Done.")


if __name__ == "__main__":
    main()
