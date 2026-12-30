#!/usr/bin/env python3
"""Write the face: a small glTF scene with morph targets, for the Ludus checks.

    make-face.py OUT_DIR

Writes face.gltf with its buffer in a data URI. The mesh "mask" has two
parts, each with the same two targets, named in its extras as Blender
names them:

  skin   a square of a metre, 20 by 20 cells, upright and facing +z
         smile  the part below y = -0.2 rises by 0.8 x x: 0.2 m at the
                corners, nothing in the middle; no normal is given
         puff   it swells towards the eye by 0.3 (1 - 4xx)(1 - 4yy), with
                the normals' change
  plate  a wider square of one cell, a tenth of a metre behind
         smile  moves nothing
         puff   its upper edge leans back by 0.2 m

The mesh starts with puff at a quarter. Three nodes draw it:

  calm     as the mesh starts, at (-0.8, 0, 0)
  merry    with weights of its own, smile at one and puff at none, at
           (0.8, 0, 0)
  talker   as the mesh starts, at (0, 1.4, 0); two animations weigh it:
           talk   smile goes to one in a second and back in the next,
                  puff stays at a quarter: linear keys
           swell  puff goes from none to one in half a second on a cubic
                  spline with level ends; smile stays at none
"""
import base64, json, struct, sys
from pathlib import Path

CELLS = 20


def main():
    out = Path(sys.argv[1])
    out.mkdir(parents=True, exist_ok=True)
    data, views, accessors = bytearray(), [], []

    def add(fmt, rows, kind, component, target=None):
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
        if kind == "VEC3":
            accessor["min"] = [min(r[i] for r in rows) for i in range(3)]
            accessor["max"] = [max(r[i] for r in rows) for i in range(3)]
        accessors.append(accessor)
        return len(accessors) - 1

    FLOAT, USHORT, VERTEX, INDEX = 5126, 5123, 34962, 34963
    places = [(i / CELLS - 0.5, j / CELLS - 0.5) for j in range(CELLS + 1) for i in range(CELLS + 1)]
    cells = []
    for j in range(CELLS):
        for i in range(CELLS):
            a = j * (CELLS + 1) + i
            b = a + CELLS + 1
            cells += [a, a + 1, b + 1, a, b + 1, b]

    def vec3(rows):
        return add("f", rows, "VEC3", FLOAT, VERTEX)

    skin = {
        "attributes": {
            "POSITION": vec3([(x, y, 0.0) for x, y in places]),
            "NORMAL": vec3([(0.0, 0.0, 1.0)] * len(places)),
        },
        "indices": add("H", cells, "SCALAR", USHORT, INDEX),
        "material": 0,
        "targets": [
            {"POSITION": vec3([(0.0, 0.8 * x * x if y < -0.2 else 0.0, 0.0) for x, y in places])},
            {
                "POSITION": vec3([(0.0, 0.0, 0.3 * (1 - 4 * x * x) * (1 - 4 * y * y)) for x, y in places]),
                "NORMAL": vec3([(2.4 * x * (1 - 4 * y * y), 2.4 * y * (1 - 4 * x * x), 0.0) for x, y in places]),
            },
        ],
    }
    corners = [(-0.6, -0.6), (0.6, -0.6), (0.6, 0.6), (-0.6, 0.6)]
    plate = {
        "attributes": {
            "POSITION": vec3([(x, y, -0.1) for x, y in corners]),
            "NORMAL": vec3([(0.0, 0.0, 1.0)] * 4),
        },
        "indices": add("H", [0, 1, 2, 0, 2, 3], "SCALAR", USHORT, INDEX),
        "material": 1,
        "targets": [
            {"POSITION": vec3([(0.0, 0.0, 0.0)] * 4)},
            {"POSITION": vec3([(0.0, 0.0, -0.2 if y > 0 else 0.0) for x, y in corners])},
        ],
    }

    def animation(name, times, values, interpolation):
        return {
            "name": name,
            "samplers": [{"input": add("f", times, "SCALAR", FLOAT), "output": add("f", values, "SCALAR", FLOAT),
                          "interpolation": interpolation}],
            "channels": [{"sampler": 0, "target": {"node": 2, "path": "weights"}}],
        }

    talk = animation("talk", [0.0, 1.0, 2.0], [0.0, 0.25, 1.0, 0.25, 0.0, 0.25], "LINEAR")
    # For each key the in-tangents, the values and the out-tangents.
    level = [0.0, 0.0]
    swell = animation("swell", [0.0, 0.5], level + [0.0, 0.0] + level + level + [0.0, 1.0] + level, "CUBICSPLINE")

    def material(name, colour):
        return {"name": name, "doubleSided": True,
                "pbrMetallicRoughness": {"baseColorFactor": colour, "metallicFactor": 0}}

    doc = {
        "asset": {"version": "2.0", "generator": "ludus make-face.py"},
        "scene": 0,
        "scenes": [{"nodes": [0, 1, 2, 3, 4]}],
        "nodes": [
            {"name": "calm", "mesh": 0, "translation": [-0.8, 0, 0]},
            {"name": "merry", "mesh": 0, "translation": [0.8, 0, 0], "weights": [1.0, 0.0]},
            {"name": "talker", "mesh": 0, "translation": [0, 1.4, 0]},
            {"name": "camera", "camera": 0, "translation": [0, 0.7, 4.5]},
            {"name": "sun", "extensions": {"KHR_lights_punctual": {"light": 0}},
             "rotation": [-0.3826834, 0.0, 0.0, 0.9238795]},
        ],
        "animations": [talk, swell],
        "meshes": [{"name": "mask", "primitives": [skin, plate], "weights": [0.0, 0.25],
                    "extras": {"targetNames": ["smile", "puff"]}}],
        "materials": [material("skin", [0.8, 0.5, 0.3, 1]), material("plate", [0.2, 0.3, 0.5, 1])],
        "cameras": [{"type": "perspective", "perspective": {"yfov": 0.7, "znear": 0.1, "aspectRatio": 16 / 9}}],
        "extensionsUsed": ["KHR_lights_punctual"],
        "extensions": {"KHR_lights_punctual": {"lights": [
            {"type": "directional", "color": [1, 1, 1], "intensity": 2049}]}},
        "buffers": [{"byteLength": len(data),
                     "uri": "data:application/octet-stream;base64," + base64.b64encode(bytes(data)).decode()}],
        "bufferViews": views,
        "accessors": accessors,
    }
    (out / "face.gltf").write_text(json.dumps(doc, indent=1))


if __name__ == "__main__":
    main()
