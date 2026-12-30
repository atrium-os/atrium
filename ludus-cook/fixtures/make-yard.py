#!/usr/bin/env python3
"""Write the yard: a small glTF scene for the Ludus checks.

    make-yard.py OUT_DIR [--figure] [--fountain] [--toon] [--lit] [--walker]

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

With --figure the yard also has a waver: a green reed 2 m tall and 0.2 m
thick standing at x = 5.5, z = -3, skinned to three joints (root, mid at
0.8 m, tip at 1.5 m) and swayed by the animation `wave`, two seconds
long, which turns mid and tip about z against each other. It has no
body. The yard without it is unchanged, byte for byte.

With --fountain the yard also has a fountain: a low blue basin 0.8 m
square at x = 5.5, z = 2, no body. It is a model like any other; a game
that finds a model of that name sprays from it.

With --toon the ball's red material is drawn by a surface stage of the
yard's own: toon.surface.glsl, written beside the scene, which lights it
in three flat steps with a blue dark side.

With --lit the yard is lit by more than its sun: a polished steel orb
half a metre across stands at x = 2, z = 4 (no body); a warm lamp of
300 W hangs a metre and a half over the ramp and reaches 6 m; and a
cool spot of 500 W shines straight down from 3.5 m over where the
fountain stands, 0.5 radians wide, reaching 8 m and casting shadows.

With --walker a figure of boxes 1.6 m tall stands across the middle of the
ramp, facing +x: hips, chest, head, two arms and two legs under thirteen
joints, each box held by one. As drawn it stands on level ground at the
height of the ramp's middle, so its left foot (towards -z) hangs over the
ramp and its right one is in it. It has no body and no animation.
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
    scene_nodes = [0, 1, 2, 3, 5, 6, 7, 8, 9, 10]
    extra = {}
    materials_more = []
    UBYTE = 5121

    def put(fmt, rows, kind, component, target=None):
        accessor = in_uri.add(1, fmt, rows, kind, component, target, bounds=(kind == "VEC3" and target == ARRAY))
        view = in_uri.views[-1]
        if target is None:
            del view["target"]
        accessor["bufferView"] = len(views)
        views.append(view)
        accessors.append(accessor)
        return len(accessors) - 1

    if "--figure" in sys.argv[2:]:
        at = (5.5, 0.0, -3.0)
        positions, held, weights, indices = [], [], [], []
        rings = 20
        for ring in range(rings + 1):
            y = 2.0 * ring / rings
            tip = min(max((y - 1.3) / 0.4, 0.0), 1.0)
            mid = (1 - tip) * min(max((y - 0.6) / 0.4, 0.0), 1.0)
            for x, z in ((-0.1, -0.1), (0.1, -0.1), (0.1, 0.1), (-0.1, 0.1)):
                positions.append((at[0] + x, y, at[2] + z))
                held.append((0, 1, 2, 0))
                weights.append((1 - mid - tip, mid, tip, 0.0))
            if ring:
                a, b = (ring - 1) * 4, ring * 4
                for side in range(4):
                    nxt = (side + 1) % 4
                    indices += [a + side, b + nxt, a + nxt, a + side, b + side, b + nxt]
        end = rings * 4
        indices += [0, 1, 2, 0, 2, 3, end, end + 2, end + 1, end, end + 3, end + 2]
        attributes = {"POSITION": put("f", positions, "VEC3", FLOAT, ARRAY),
                      "JOINTS_0": put("B", held, "VEC4", UBYTE, ARRAY),
                      "WEIGHTS_0": put("f", weights, "VEC4", FLOAT, ARRAY)}
        meshes.append({"name": "waver", "primitives": [{
            "attributes": attributes, "indices": put("H", indices, "SCALAR", USHORT, ELEMENT), "material": 4}]})
        # Column-major inverse binds: each joint rests unturned at its height.
        binds = [(1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, -at[0], -h, -at[2], 1) for h in (0.0, 0.8, 1.5)]
        first = len(nodes)
        nodes.extend([
            {"name": "waver-root", "translation": list(at), "children": [first + 1]},
            {"name": "waver-mid", "translation": [0, 0.8, 0], "children": [first + 2]},
            {"name": "waver-tip", "translation": [0, 0.7, 0]},
            {"name": "waver", "mesh": len(meshes) - 1, "skin": 0},
        ])
        scene_nodes += [first, first + 3]

        def about_z(angle):
            return (0.0, 0.0, math.sin(angle / 2), math.cos(angle / 2))

        times = put("f", [0.0, 1.0, 2.0], "SCALAR", FLOAT)
        accessors[times]["min"], accessors[times]["max"] = [0.0], [2.0]
        sway = put("f", [about_z(-0.4), about_z(0.4), about_z(-0.4)], "VEC4", FLOAT)
        whip = put("f", [about_z(0.3), about_z(-0.3), about_z(0.3)], "VEC4", FLOAT)
        extra["skins"] = [{"name": "waver", "joints": [first, first + 1, first + 2],
                           "inverseBindMatrices": put("f", binds, "MAT4", FLOAT)}]
        extra["animations"] = [{"name": "wave", "samplers": [
            {"input": times, "output": sway, "interpolation": "LINEAR"},
            {"input": times, "output": whip, "interpolation": "LINEAR"}],
            "channels": [{"sampler": 0, "target": {"node": first + 1, "path": "rotation"}},
                         {"sampler": 1, "target": {"node": first + 2, "path": "rotation"}}]}]
        materials_more.append({"name": "green", "doubleSided": True,
                               "pbrMetallicRoughness": {"baseColorFactor": [0.2, 0.7, 0.3, 1], "metallicFactor": 0}})
    if "--walker" in sys.argv[2:]:
        # Over the middle of the ramp's top, which is turned 0.2 about x.
        foot = (-5.25, 0.1 + 0.1 / math.cos(0.2), 2.5)
        # Name, parent, place from the parent, and the box the joint holds:
        # its middle from the joint, and its half sizes.
        bones = [
            ("hips", None, (0, 0.92, 0), (0, 0.06, 0), (0.09, 0.08, 0.16)),
            ("chest", 0, (0, 0.15, 0), (0, 0.2, 0), (0.1, 0.2, 0.19)),
            ("head", 1, (0, 0.44, 0), (0, 0.12, 0), (0.1, 0.12, 0.09)),
            ("arm.l", 1, (0, 0.36, -0.26), (0, -0.14, 0), (0.05, 0.14, 0.05)),
            ("elbow.l", 3, (0, -0.28, 0), (0, -0.14, 0), (0.04, 0.14, 0.04)),
            ("arm.r", 1, (0, 0.36, 0.26), (0, -0.14, 0), (0.05, 0.14, 0.05)),
            ("elbow.r", 5, (0, -0.28, 0), (0, -0.14, 0), (0.04, 0.14, 0.04)),
            ("hip.l", 0, (0, 0, -0.2), (0, -0.21, 0), (0.07, 0.21, 0.07)),
            ("knee.l", 7, (0, -0.42, 0), (0, -0.21, 0), (0.06, 0.21, 0.06)),
            ("ankle.l", 8, (0, -0.42, 0), (0.06, -0.04, 0), (0.14, 0.04, 0.06)),
            ("hip.r", 0, (0, 0, 0.2), (0, -0.21, 0), (0.07, 0.21, 0.07)),
            ("knee.r", 10, (0, -0.42, 0), (0, -0.21, 0), (0.06, 0.21, 0.06)),
            ("ankle.r", 11, (0, -0.42, 0), (0.06, -0.04, 0), (0.14, 0.04, 0.06)),
        ]
        first, places = len(nodes), []
        positions, held, weights, indices, binds = [], [], [], [], []
        corners, _, _, faces = box()
        for index, (name, parent, place, middle, half) in enumerate(bones):
            under = foot if parent is None else places[parent]
            rests = tuple(u + p for u, p in zip(under, place))
            places.append(rests)
            node = {"name": "walker-" + name, "translation": list(rests if parent is None else place)}
            under = [first + at for at, bone in enumerate(bones) if bone[1] == index]
            if under:
                node["children"] = under
            nodes.append(node)
            start = len(positions)
            for corner in corners:
                positions.append(tuple(r + m + c * h for r, m, c, h in zip(rests, middle, corner, half)))
                held.append((index, 0, 0, 0))
                weights.append((1.0, 0.0, 0.0, 0.0))
            indices += [start + face for face in faces]
            binds.append((1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, -rests[0], -rests[1], -rests[2], 1))
        attributes = {"POSITION": put("f", positions, "VEC3", FLOAT, ARRAY),
                      "JOINTS_0": put("B", held, "VEC4", UBYTE, ARRAY),
                      "WEIGHTS_0": put("f", weights, "VEC4", FLOAT, ARRAY)}
        meshes.append({"name": "walker", "primitives": [{
            "attributes": attributes, "indices": put("H", indices, "SCALAR", USHORT, ELEMENT),
            "material": 4 + len(materials_more)}]})
        skins = extra.setdefault("skins", [])
        skins.append({"name": "walker", "joints": list(range(first, first + len(bones))),
                      "inverseBindMatrices": put("f", binds, "MAT4", FLOAT)})
        scene_nodes += [first, len(nodes)]
        nodes.append({"name": "walker", "mesh": len(meshes) - 1, "skin": len(skins) - 1})
        materials_more.append({"name": "sand", "doubleSided": True,
                               "pbrMetallicRoughness": {"baseColorFactor": [0.8, 0.7, 0.4, 1], "metallicFactor": 0}})
    (out / "yard.bin").write_bytes(bytes(in_file.data))
    (out / "ground.png").write_bytes(png(64, 64, lambda x, y: (230, 230, 230) if (x // 8 + y // 8) % 2 else (90, 110, 90)))
    if "--fountain" in sys.argv[2:]:
        scene_nodes.append(len(nodes))
        nodes.append({"name": "fountain", "mesh": post, "translation": [5.5, 0.1, 2], "scale": [0.4, 0.1, 0.4]})

    lights_more = []
    if "--lit" in sys.argv[2:]:
        # The sphere's accessors again, with a material of its own.
        steel = len(meshes)
        meshes.append({"name": "orb", "primitives": [dict(meshes[sphere]["primitives"][0], material=4 + len(materials_more))]})
        materials_more.append({"name": "steel", "doubleSided": True,
                               "pbrMetallicRoughness": {"baseColorFactor": [0.9, 0.9, 0.92, 1],
                                                        "metallicFactor": 1, "roughnessFactor": 0.3}})
        # A light's candela are its watts all round over four pi, times 683.
        candela = lambda watts: watts * 683 / (4 * math.pi)
        lights_more += [
            {"type": "point", "color": [1, 0.8, 0.6], "intensity": candela(300), "range": 6},
            {"type": "spot", "color": [0.7, 0.85, 1], "intensity": candela(500), "range": 8,
             "spot": {"innerConeAngle": 0.3, "outerConeAngle": 0.5}},
        ]
        scene_nodes.extend(range(len(nodes), len(nodes) + 3))
        nodes.extend([
            {"name": "orb", "mesh": steel, "translation": [2, 0.5, 4], "scale": [0.5, 0.5, 0.5]},
            {"name": "lamp", "translation": [-5.25, 1.5, 2.5], "extensions": {"KHR_lights_punctual": {"light": 1}}},
            # Turned a quarter about x: its -z, the way it shines, is down.
            {"name": "spot", "translation": [5.5, 3.5, 2], "rotation": [math.sin(-math.pi / 4), 0, 0, math.cos(-math.pi / 4)],
             "extras": {"ludus": {"shadow": True}}, "extensions": {"KHR_lights_punctual": {"light": 2}}},
        ])

    red = {"name": "red", "doubleSided": True,
           "pbrMetallicRoughness": {"baseColorFactor": [0.8, 0.1, 0.1, 1], "metallicFactor": 0}}
    if "--toon" in sys.argv[2:]:
        # Three steps up to a light of 1.2; the darkest step tinted blue.
        red["extras"] = {"ludus": {"stage": "toon.surface.glsl", "own": [3, 1.2, 0, 0, 0.1, 0.1, 0.5]}}
        (out / "toon.surface.glsl").write_bytes((Path(__file__).parent / "toon.surface.glsl").read_bytes())

    gltf = {
        "asset": {"version": "2.0", "generator": "atrium ludus-cook/fixtures/make-yard.py"},
        "extensionsUsed": ["KHR_lights_punctual"],
        "extensions": {"KHR_lights_punctual": {"lights": [
            {"type": "directional", "color": [1, 1, 1], "intensity": 2049}] + lights_more}},
        "scene": 0,
        "scenes": [{"nodes": scene_nodes}],
        "nodes": nodes,
        "cameras": [{"type": "perspective", "perspective": {"yfov": 0.7, "aspectRatio": 16 / 9, "znear": 0.1}}],
        "meshes": meshes,
        "materials": [
            {"name": "ground", "doubleSided": True,
             "pbrMetallicRoughness": {"baseColorTexture": {"index": 0}, "metallicFactor": 0}},
            red,
            {"name": "orange", "doubleSided": True,
             "pbrMetallicRoughness": {"baseColorFactor": [0.9, 0.5, 0.1, 1], "metallicFactor": 0}},
            {"name": "blue", "doubleSided": True,
             "pbrMetallicRoughness": {"baseColorFactor": [0.1, 0.2, 0.8, 1], "metallicFactor": 0}},
        ] + materials_more,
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
    gltf.update(extra)
    (out / "yard.gltf").write_text(json.dumps(gltf, indent=1))


main()
