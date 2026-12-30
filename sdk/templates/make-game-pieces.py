#!/usr/bin/env python3
"""Write the game template's art, game/art/pieces.gltf: a cube of side 1 and
a ball of diameter 1, each a node of its own at the origin with one plain
material. One text file, its numbers in a data URI.

    make-game-pieces.py > game/art/pieces.gltf
"""
import base64, json, math, struct, sys


def cube():
    points, normals, indices = [], [], []
    for n, u, v in (((1, 0, 0), (0, 0, -1), (0, 1, 0)), ((-1, 0, 0), (0, 0, 1), (0, 1, 0)),
                    ((0, 1, 0), (1, 0, 0), (0, 0, -1)), ((0, -1, 0), (1, 0, 0), (0, 0, 1)),
                    ((0, 0, 1), (1, 0, 0), (0, 1, 0)), ((0, 0, -1), (-1, 0, 0), (0, 1, 0))):
        base = len(points)
        for a, b in ((-1, -1), (1, -1), (1, 1), (-1, 1)):
            points.append([(n[i] + a * u[i] + b * v[i]) / 2 for i in range(3)])
            normals.append(n)
        indices += [base, base + 1, base + 2, base, base + 2, base + 3]
    return points, normals, indices


def ball(rings=12, sectors=24):
    points, normals, indices = [], [], []
    for r in range(rings + 1):
        for s in range(sectors + 1):
            down, round_ = math.pi * r / rings, 2 * math.pi * s / sectors
            n = (math.sin(down) * math.cos(round_), math.cos(down), math.sin(down) * math.sin(round_))
            normals.append(n)
            points.append([x / 2 for x in n])
    for r in range(rings):
        for s in range(sectors):
            a = r * (sectors + 1) + s
            b = a + sectors + 1
            # The poles are points: one triangle there, not two.
            indices += ([a, a + 1, b] if r else []) + ([a + 1, b + 1, b] if r < rings - 1 else [])
    return points, normals, indices


def main():
    data, views, accessors, meshes = bytearray(), [], [], []

    def rows(fmt, component, kind, values, target, bounds=False):
        while len(data) % 4:
            data.append(0)
        flat = [x for v in values for x in v] if kind == "VEC3" else values
        raw = struct.pack("<%d%s" % (len(flat), fmt), *flat)
        views.append({"buffer": 0, "byteOffset": len(data), "byteLength": len(raw), "target": target})
        data.extend(raw)
        accessor = {"bufferView": len(views) - 1, "componentType": component, "count": len(values), "type": kind}
        if bounds:
            accessor["min"] = [min(v[i] for v in values) for i in range(3)]
            accessor["max"] = [max(v[i] for v in values) for i in range(3)]
        accessors.append(accessor)
        return len(accessors) - 1

    for name, (points, normals, indices) in (("cube", cube()), ("ball", ball())):
        meshes.append({"name": name, "primitives": [{"material": 0, "attributes": {
            "POSITION": rows("f", 5126, "VEC3", points, 34962, True),
            "NORMAL": rows("f", 5126, "VEC3", normals, 34962),
        }, "indices": rows("H", 5123, "SCALAR", indices, 34963)}]})
    json.dump({
        "asset": {"version": "2.0", "generator": "make-game-pieces.py"},
        "scene": 0,
        "scenes": [{"nodes": [0, 1]}],
        "nodes": [{"name": "cube", "mesh": 0}, {"name": "ball", "mesh": 1}],
        "materials": [{"name": "plain", "doubleSided": True, "pbrMetallicRoughness": {
            "baseColorFactor": [0.8, 0.8, 0.8, 1], "metallicFactor": 0, "roughnessFactor": 0.8}}],
        "meshes": meshes,
        "accessors": accessors,
        "bufferViews": views,
        "buffers": [{"byteLength": len(data),
                     "uri": "data:application/octet-stream;base64," + base64.b64encode(data).decode()}],
    }, sys.stdout, indent=1)
    print()


main()
