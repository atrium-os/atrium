#!/usr/bin/env python3
"""Write the yard: a small glTF scene for the Ludus checks.

    make-yard.py OUT_DIR

Writes yard.gltf, yard.bin and ground.png. It uses each way a glTF file
holds data that the cooker reads: a buffer in a file, a buffer in a data
URI, 16-bit and 32-bit indices, an image in a file, a node tree with a
parent's placement, a camera, a directional light, and bodies in extras.

The scene, in metres, +y up:
  ground  a 20 x 1 x 20 slab, top face at y = 0, checked texture, fixed box
  ball    a red ball of radius 0.5 dropped from y = 3 at the origin, dynamic
  crate-a an orange cube of side 1 resting at x = 3, dynamic box
  crate-b a second cube of the same mesh, 0.75 of the size, dropped onto
          crate-a from y = 2.5, placed through a parent node
  post    a tall blue box at x = -4, z = -3, no body
  goal    a flat blue pad 2 m square at x = -5, z = 5, no body: where the
          ball is to be rolled
  wall    a low blue wall, 4 m long, across the straight line from the
          ball to the goal, fixed box
  ramp    a blue slab 2 m square on the way round the wall, its far edge
          raised 0.4 m, so the ball climbs it and drops to the goal, fixed
          box turned about x
  camera  at (0, 4, 11), tipped down 0.3 radians
  sun     white, 2049 lux (3 W/m2), shining down and across
"""
import base64, json, math, struct, sys, zlib
from pathlib import Path


def box():
    """A unit cube, -1..1, four vertices a face, UVs on each face."""
    positions, normals, uvs, indices = [], [], [], []
    faces = [((1, 0, 0), (0, 0, -1), (0, 1, 0)), ((-1, 0, 0), (0, 0, 1), (0, 1, 0)),
             ((0, 1, 0), (1, 0, 0), (0, 0, -1)), ((0, -1, 0), (1, 0, 0), (0, 0, 1)),
             ((0, 0, 1), (1, 0, 0), (0, 1, 0)), ((0, 0, -1), (-1, 0, 0), (0, 1, 0))]
    for n, u, v in faces:
        base = len(positions)
        for su, sv in ((-1, -1), (1, -1), (1, 1), (-1, 1)):
            positions.append(tuple(n[i] + su * u[i] + sv * v[i] for i in range(3)))
            normals.append(n)
            uvs.append(((su + 1) / 2, (1 - sv) / 2))
        indices += [base, base + 1, base + 2, base, base + 2, base + 3]
    return positions, normals, uvs, indices


def ball(rings=16, sectors=32):
    positions, normals, uvs, indices = [], [], [], []
    for r in range(rings + 1):
        phi = math.pi * r / rings
        for s in range(sectors + 1):
            theta = 2 * math.pi * s / sectors
            p = (math.sin(phi) * math.cos(theta), math.cos(phi), math.sin(phi) * math.sin(theta))
            positions.append(p)
            normals.append(p)
            uvs.append((s / sectors, r / rings))
    for r in range(rings):
        for s in range(sectors):
            a = r * (sectors + 1) + s
            b = a + sectors + 1
            indices += [a, a + 1, b, a + 1, b + 1, b]
    return positions, normals, uvs, indices


def png(width, height, rgb):
    def chunk(kind, data):
        body = kind + data
        return struct.pack(">I", len(data)) + body + struct.pack(">I", zlib.crc32(body))
    rows = b"".join(b"\0" + bytes(c for x in range(width) for c in rgb(x, y)) for y in range(height))
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(rows, 9)) + chunk(b"IEND", b""))


class Buffer:
    def __init__(self):
        self.data = bytearray()
        self.views = []
        self.accessors = []

    def add(self, buffer_index, fmt, rows, kind, component, target, bounds=False):
        while len(self.data) % 4:
            self.data.append(0)
        offset = len(self.data)
        flat = [x for row in rows for x in (row if isinstance(row, tuple) else (row,))]
        self.data += struct.pack("<%d%s" % (len(flat), fmt), *flat)
        self.views.append({"buffer": buffer_index, "byteOffset": offset,
                           "byteLength": len(self.data) - offset, "target": target})
        accessor = {"bufferView": None, "componentType": component, "count": len(rows), "type": kind}
        if bounds:
            accessor["min"] = [min(r[i] for r in rows) for i in range(3)]
            accessor["max"] = [max(r[i] for r in rows) for i in range(3)]
        self.accessors.append(accessor)
        return accessor


def main():
    out = Path(sys.argv[1])
    out.mkdir(parents=True, exist_ok=True)
    FLOAT, USHORT, UINT = 5126, 5123, 5125
    ARRAY, ELEMENT = 34962, 34963
    in_file, in_uri = Buffer(), Buffer()
    views, accessors, meshes = [], [], []

    def mesh(name, shape, where, which, index_fmt, index_type, material):
        positions, normals, uvs, indices = shape
        made = [where.add(which, "f", positions, "VEC3", FLOAT, ARRAY, bounds=True),
                where.add(which, "f", normals, "VEC3", FLOAT, ARRAY),
                where.add(which, "f", uvs, "VEC2", FLOAT, ARRAY),
                where.add(which, index_fmt, indices, "SCALAR", index_type, ELEMENT)]
        first = len(accessors)
        for accessor in made:
            accessor["bufferView"] = len(views)
            views.append(where.views[len(where.accessors) - len(made) + made.index(accessor)])
            accessors.append(accessor)
        meshes.append({"name": name, "primitives": [{
            "attributes": {"POSITION": first, "NORMAL": first + 1, "TEXCOORD_0": first + 2},
            "indices": first + 3, "material": material}]})
        return len(meshes) - 1

    cube = mesh("cube", box(), in_file, 0, "H", USHORT, 0)
    sphere = mesh("sphere", ball(), in_uri, 1, "I", UINT, 1)
    crate = mesh("crate", box(), in_file, 0, "H", USHORT, 2)
    post = mesh("post", box(), in_file, 0, "H", USHORT, 3)

    def body(kind, shape):
        return {"ludus": {"body": kind, "shape": shape}}

    tilt = -0.3
    nodes = [
        {"name": "ground", "mesh": cube, "translation": [0, -0.5, 0], "scale": [10, 0.5, 10],
         "extras": body("fixed", "box")},
        {"name": "ball", "mesh": sphere, "translation": [0, 3, 0], "scale": [0.5, 0.5, 0.5],
         "extras": body("dynamic", "ball")},
        {"name": "crate-a", "mesh": crate, "translation": [3, 0.5, 0], "scale": [0.5, 0.5, 0.5],
         "extras": body("dynamic", "box")},
        {"name": "stack", "translation": [3, 2.5, 0], "scale": [0.75, 0.75, 0.75], "children": [4]},
        {"name": "crate-b", "mesh": crate, "scale": [0.5, 0.5, 0.5], "extras": body("dynamic", "box")},
        {"name": "post", "mesh": post, "translation": [-4, 1.5, -3], "scale": [0.25, 1.5, 0.25]},
        {"name": "camera", "camera": 0, "translation": [0, 4, 11],
         "rotation": [math.sin(tilt / 2), 0, 0, math.cos(tilt / 2)]},
        # Turned so that its -z points down and across: light comes from
        # above, from +x and +z.
        {"name": "sun", "extensions": {"KHR_lights_punctual": {"light": 0}},
         "rotation": [-0.5, 0.25, 0.0, 0.8291562]},
        {"name": "goal", "mesh": post, "translation": [-5, 0.02, 5], "scale": [1, 0.02, 1]},
        {"name": "wall", "mesh": post, "translation": [-2, 0.3, 2.5], "scale": [2, 0.3, 0.15],
         "extras": body("fixed", "box")},
        {"name": "ramp", "mesh": post, "translation": [-5.25, 0.1, 2.5], "scale": [1, 0.1, 1],
         "rotation": [math.sin(-0.1), 0, 0, math.cos(-0.1)], "extras": body("fixed", "box")},
    ]
    (out / "yard.bin").write_bytes(bytes(in_file.data))
    (out / "ground.png").write_bytes(png(64, 64, lambda x, y: (230, 230, 230) if (x // 8 + y // 8) % 2 else (90, 110, 90)))
    gltf = {
        "asset": {"version": "2.0", "generator": "atrium ludus-cook/fixtures/make-yard.py"},
        "extensionsUsed": ["KHR_lights_punctual"],
        "extensions": {"KHR_lights_punctual": {"lights": [
            {"type": "directional", "color": [1, 1, 1], "intensity": 2049}]}},
        "scene": 0,
        "scenes": [{"nodes": [0, 1, 2, 3, 5, 6, 7, 8, 9, 10]}],
        "nodes": nodes,
        "cameras": [{"type": "perspective", "perspective": {"yfov": 0.7, "aspectRatio": 16 / 9, "znear": 0.1}}],
        "meshes": meshes,
        "materials": [
            {"name": "ground", "doubleSided": True,
             "pbrMetallicRoughness": {"baseColorTexture": {"index": 0}, "metallicFactor": 0}},
            {"name": "red", "doubleSided": True,
             "pbrMetallicRoughness": {"baseColorFactor": [0.8, 0.1, 0.1, 1], "metallicFactor": 0}},
            {"name": "orange", "doubleSided": True,
             "pbrMetallicRoughness": {"baseColorFactor": [0.9, 0.5, 0.1, 1], "metallicFactor": 0}},
            {"name": "blue", "doubleSided": True,
             "pbrMetallicRoughness": {"baseColorFactor": [0.1, 0.2, 0.8, 1], "metallicFactor": 0}},
        ],
        "textures": [{"source": 0, "sampler": 0}],
        "samplers": [{"wrapS": 10497, "wrapT": 10497}],
        "images": [{"uri": "ground.png"}],
        "buffers": [
            {"uri": "yard.bin", "byteLength": len(in_file.data)},
            {"uri": "data:application/octet-stream;base64," + base64.b64encode(bytes(in_uri.data)).decode(),
             "byteLength": len(in_uri.data)},
        ],
        "bufferViews": views,
        "accessors": accessors,
    }
    (out / "yard.gltf").write_text(json.dumps(gltf, indent=1))


main()
