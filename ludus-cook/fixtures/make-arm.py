#!/usr/bin/env python3
"""Write the arm: a small glTF scene with a skin, for the Ludus checks.

    make-arm.py OUT_DIR

Writes arm.gltf with its buffer in a data URI. It holds what the cooker
reads of a skin, in the forms that are easy to get wrong:

  rig     a node that is no joint, at (0, 1, 0), above the first joint
  upper   the shoulder joint, at the rig
  spacer  a node that is no joint between two joints, 1.2 m along x
  lower   the elbow joint, at the spacer
  hand    the wrist joint, 0.8 m along x from the elbow
  arm     the mesh's node, placed far away: a skinned mesh's own
          placement counts for nothing

The skin lists its joints child first (hand, lower, upper), with joints
as bytes and weights as floats that do not all sum to one. The mesh is
the arm at rest in the scene: 2.4 m along x from the shoulder, 0.3 m
thick, in rings a tenth of a metre apart, blended across the elbow.

Two animations move it, and between them use each way glTF keys a joint:

  bend    the elbow turns a quarter about z in a second and back in the
          next: linear rotation keys
  wave    the hand snaps to a turn of 0.6 radians about x at half a
          second (step keys) and rises 0.2 m in a second (linear); the
          elbow, under the spacer, rises 0.1 m in a second; the shoulder,
          under the rig, rises 0.3 m in half a second on a cubic spline
          with level ends; and the rig itself, which is no joint, is
          moved too, which a cooker has to leave out and say so
"""
import base64, json, struct, sys
from pathlib import Path

RINGS = 24


def main():
    out = Path(sys.argv[1])
    out.mkdir(parents=True, exist_ok=True)
    positions, joints, weights, indices = [], [], [], []
    for ring in range(RINGS + 1):
        x = 2.4 * ring / RINGS
        hand = min(max((x - 1.9) / 0.2, 0.0), 1.0)
        fore = (1 - hand) * min(max((x - 0.9) / 0.6, 0.0), 1.0)
        for y, z in ((-0.15, -0.15), (0.15, -0.15), (0.15, 0.15), (-0.15, 0.15)):
            positions.append((x, 1 + y, z))
            # The skin's own numbers: 0 hand, 1 lower, 2 upper. Twice the
            # shares, to be brought back to one by the cooker.
            joints.append((2, 1, 0, 0))
            weights.append((2 * (1 - hand - fore), 2 * fore, 2 * hand, 0.0))
        if ring:
            a, b = (ring - 1) * 4, ring * 4
            for side in range(4):
                nxt = (side + 1) % 4
                indices += [a + side, a + nxt, b + nxt, a + side, b + nxt, b + side]
    end = RINGS * 4
    indices += [0, 2, 1, 0, 3, 2, end, end + 1, end + 2, end, end + 2, end + 3]

    def inverse_bind(x):
        # Column-major: the joint rests at (x, 1, 0), unturned.
        return (1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, -x, -1, 0, 1)

    binds = [inverse_bind(2.0), inverse_bind(1.2), inverse_bind(0.0)]
    data, views, accessors = bytearray(), [], []

    def add(fmt, rows, kind, component, target=None, bounds=False):
        while len(data) % 4:
            data.append(0)
        offset = len(data)
        flat = [x for row in rows for x in (row if isinstance(row, tuple) else (row,))]
        data.extend(struct.pack("<%d%s" % (len(flat), fmt), *flat))
        view = {"buffer": 0, "byteOffset": offset, "byteLength": len(data) - offset}
        if target:
            view["target"] = target
        views.append(view)
        accessor = {"bufferView": len(views) - 1, "componentType": component, "count": len(rows), "type": kind}
        if bounds:
            accessor["min"] = [min(r[i] for r in rows) for i in range(3)]
            accessor["max"] = [max(r[i] for r in rows) for i in range(3)]
        accessors.append(accessor)
        return len(accessors) - 1

    FLOAT, UBYTE, USHORT = 5126, 5121, 5123
    position = add("f", positions, "VEC3", FLOAT, 34962, bounds=True)
    joint = add("B", joints, "VEC4", UBYTE, 34962)
    weight = add("f", weights, "VEC4", FLOAT, 34962)
    index = add("H", indices, "SCALAR", USHORT, 34963)
    bind = add("f", binds, "MAT4", FLOAT)

    import math
    half = math.sqrt(0.5)
    samplers, channels = [], []

    def channel(node, path, times, values, kind, interpolation):
        samplers.append({"input": add("f", times, "SCALAR", FLOAT), "output": add("f", values, kind, FLOAT),
                         "interpolation": interpolation})
        channels.append({"sampler": len(samplers) - 1, "target": {"node": node, "path": path}})

    def animation(name):
        made = {"name": name, "samplers": list(samplers), "channels": list(channels)}
        samplers.clear()
        channels.clear()
        return made

    channel(3, "rotation", [0.0, 1.0, 2.0], [(0, 0, 0, 1), (0, 0, half, half), (0, 0, 0, 1)], "VEC4", "LINEAR")
    bend = animation("bend")
    channel(4, "rotation", [0.0, 0.5], [(0, 0, 0, 1), (math.sin(0.3), 0, 0, math.cos(0.3))], "VEC4", "STEP")
    channel(4, "translation", [0.0, 1.0], [(0.8, 0, 0), (0.8, 0.2, 0)], "VEC3", "LINEAR")
    channel(3, "translation", [0.0, 1.0], [(0, 0, 0), (0, 0.1, 0)], "VEC3", "LINEAR")
    # In-tangent, value, out-tangent for each key.
    channel(1, "translation", [0.0, 0.5],
            [(0, 0, 0), (0, 0, 0), (0, 0, 0), (0, 0, 0), (0, 0.3, 0), (0, 0, 0)], "VEC3", "CUBICSPLINE")
    channel(0, "translation", [0.0, 1.0], [(0, 1, 0), (0, 2, 0)], "VEC3", "LINEAR")
    wave = animation("wave")

    doc = {
        "asset": {"version": "2.0", "generator": "ludus make-arm.py"},
        "scene": 0,
        "scenes": [{"nodes": [0, 5, 6, 7]}],
        "nodes": [
            {"name": "rig", "translation": [0, 1, 0], "children": [1]},
            {"name": "upper", "children": [2]},
            {"name": "spacer", "translation": [1.2, 0, 0], "children": [3]},
            {"name": "lower", "children": [4]},
            {"name": "hand", "translation": [0.8, 0, 0]},
            {"name": "arm", "mesh": 0, "skin": 0, "translation": [9, 9, 9]},
            {"name": "camera", "camera": 0, "translation": [1.2, 1.2, 5]},
            {"name": "sun", "extensions": {"KHR_lights_punctual": {"light": 0}},
             "rotation": [-0.3826834, 0.0, 0.0, 0.9238795]},
        ],
        "animations": [bend, wave],
        "skins": [{"name": "arm", "joints": [4, 3, 1], "inverseBindMatrices": bind, "skeleton": 1}],
        "meshes": [{"name": "arm", "primitives": [{
            "attributes": {"POSITION": position, "JOINTS_0": joint, "WEIGHTS_0": weight},
            "indices": index, "material": 0}]}],
        "materials": [{"name": "skin", "doubleSided": True,
                       "pbrMetallicRoughness": {"baseColorFactor": [0.8, 0.5, 0.3, 1], "metallicFactor": 0}}],
        "cameras": [{"type": "perspective", "perspective": {"yfov": 0.7, "znear": 0.1, "aspectRatio": 16 / 9}}],
        "extensionsUsed": ["KHR_lights_punctual"],
        "extensions": {"KHR_lights_punctual": {"lights": [
            {"type": "directional", "color": [1, 1, 1], "intensity": 2049}]}},
        "buffers": [{"byteLength": len(data),
                     "uri": "data:application/octet-stream;base64," + base64.b64encode(bytes(data)).decode()}],
        "bufferViews": views,
        "accessors": accessors,
    }
    (out / "arm.gltf").write_text(json.dumps(doc, indent=1))


if __name__ == "__main__":
    main()
