#!/usr/bin/env python3
"""Write Lamplighter's art: figure.gltf, the lamplighter with a skeleton and
three movements, and pieces.gltf, what the island is built of.

    make-art.py OUT_DIR

Lengths are metres, +y is up. The figure stands at the origin and faces
+z. Every piece stands on its own origin, or hangs from it where it says.
Colours are places in a small picture, so that one thing is one mesh.
"""
import base64, json, math, struct, sys, zlib
from pathlib import Path

# The colours, by name; each is a square of the picture.
COLOURS = {
    "coat": (150, 44, 38), "hood": (120, 32, 32), "trousers": (52, 48, 66), "boots": (44, 30, 24),
    "skin": (222, 170, 130), "belt": (90, 62, 34), "scarf": (214, 160, 62), "eyes": (24, 20, 26),
    "grass": (96, 128, 70), "earth": (112, 88, 68), "stone": (126, 124, 132), "pale": (164, 160, 164),
    "wood": (124, 86, 54), "leaf": (56, 98, 72), "iron": (58, 60, 70), "crate": (170, 122, 70),
}
SIDE = 4
CELL = 16


def place_of(colour):
    at = list(COLOURS).index(colour)
    return ((at % SIDE + 0.5) / SIDE, (at // SIDE + 0.5) / SIDE)


def png():
    size = SIDE * CELL
    names = list(COLOURS.values())
    rows = b"".join(b"\0" + b"".join(bytes(names[(y // CELL) * SIDE + x // CELL]) for x in range(size)) for y in range(size))
    chunk = lambda kind, data: struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", size, size, 8, 2, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(rows, 9)) + chunk(b"IEND", b""))


def sub(a, b): return tuple(x - y for x, y in zip(a, b))
def add(a, b): return tuple(x + y for x, y in zip(a, b))
def mul(a, k): return tuple(x * k for x in a)
def dot(a, b): return sum(x * y for x, y in zip(a, b))
def cross(a, b): return (a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0])
def unit(a):
    long = math.sqrt(dot(a, a))
    return mul(a, 1 / long) if long > 1e-9 else (0.0, 1.0, 0.0)


class Mesh:
    """Corners with a normal, a colour and up to two joints that hold them."""

    def __init__(self):
        self.points, self.normals, self.uvs, self.held, self.faces = [], [], [], [], []

    def corner(self, point, normal, colour, held=((0, 1.0),)):
        self.points.append(tuple(point))
        self.normals.append(unit(normal))
        self.uvs.append(place_of(colour))
        self.held.append(held)
        return len(self.points) - 1

    def flat(self, corners, colour, held=((0, 1.0),)):
        """A flat face, its corners round it against the clock."""
        normal = cross(sub(corners[1], corners[0]), sub(corners[2], corners[0]))
        at = [self.corner(c, normal, colour, held) for c in corners]
        self.faces += [(at[0], at[i], at[i + 1]) for i in range(1, len(at) - 1)]

    def tube(self, rings, colour, sides=14, squash=1.0):
        """A round body through `rings`: (centre, radius, held), upwards or
        along its way. An end of radius nought is a point."""
        first = len(self.points)
        for i, (centre, radius, held) in enumerate(rings):
            before, after = rings[max(i - 1, 0)], rings[min(i + 1, len(rings) - 1)]
            way = unit(sub(after[0], before[0]))
            side = unit(cross((0, 0, 1) if abs(way[2]) < 0.9 else (1, 0, 0), way))
            front = cross(way, side)
            run = math.sqrt(dot(sub(after[0], before[0]), sub(after[0], before[0])))
            lean = (before[1] - after[1]) / max(run, 1e-6)
            if radius == 0:
                lean = 1e3 if i else -1e3
            for s in range(sides):
                angle = 2 * math.pi * s / sides
                out = add(mul(side, math.cos(angle)), mul(front, math.sin(angle) * squash))
                normal = add(add(mul(side, math.cos(angle)), mul(front, math.sin(angle) / squash)), mul(way, lean))
                self.corner(add(centre, mul(out, radius)), normal, colour, held)
        for i in range(len(rings) - 1):
            for s in range(sides):
                a, b = first + i * sides + s, first + i * sides + (s + 1) % sides
                c, d = a + sides, b + sides
                if rings[i][1] > 0:
                    self.faces.append((a, b, d))
                if rings[i + 1][1] > 0:
                    self.faces.append((a, d, c))
        # Open ends are closed flat.
        for ring, turn in ((0, -1), (len(rings) - 1, 1)):
            centre, radius, held = rings[ring]
            if radius > 0:
                rim = [self.points[first + ring * sides + s] for s in range(sides)]
                self.flat(rim if turn > 0 else rim[::-1], colour, held)

    def ball(self, centre, radius, colour, held=((0, 1.0),), stretch=1.0, rings=9, sides=16):
        self.tube([(add(centre, (0, -math.cos(math.pi * r / rings) * radius * stretch, 0)),
                    0 if r in (0, rings) else math.sin(math.pi * r / rings) * radius, held)
                   for r in range(rings + 1)], colour, sides)

    def slab(self, size, top, side, middle=(0, 0, 0), bevel=0.12, held=((0, 1.0),)):
        """A box with its upper edges taken off: `top` coloured above,
        `side` beside and below."""
        (w, h, d), (x, y, z) = (s / 2 for s in size), middle
        e = min(bevel, w / 2, d / 2, h)
        def rect(w, d, y_):
            return [(x - w, y + y_, z + d), (x + w, y + y_, z + d), (x + w, y + y_, z - d), (x - w, y + y_, z - d)]
        low, mid, up = rect(w, d, -h), rect(w, d, h - e), rect(w - e, d - e, h)
        self.flat(up, top, held)
        self.flat(low[::-1], side, held)
        for i in range(4):
            j = (i + 1) % 4
            self.flat([low[i], low[j], mid[j], mid[i]], side, held)
            self.flat([mid[i], mid[j], up[j], up[i]], top, held)


class File:
    """A glTF file of one buffer and one picture."""

    def __init__(self, who):
        self.data, self.views, self.accessors = bytearray(), [], []
        self.out = {"asset": {"version": "2.0", "generator": "atrium lamplighter/art/make-art.py: " + who},
                    "scene": 0, "nodes": [], "meshes": [], "materials": [], "textures": [{"source": 0, "sampler": 0}],
                    "samplers": [{"magFilter": 9728, "minFilter": 9728, "wrapS": 10497, "wrapT": 10497}],
                    "images": [{"uri": "data:image/png;base64," + base64.b64encode(png()).decode()}]}

    def put(self, fmt, rows, kind, component, bounds=False):
        while len(self.data) % 4:
            self.data.append(0)
        flat = [x for row in rows for x in (row if isinstance(row, tuple) else (row,))]
        start = len(self.data)
        self.data += struct.pack("<%d%s" % (len(flat), fmt), *flat)
        self.views.append({"buffer": 0, "byteOffset": start, "byteLength": len(self.data) - start})
        accessor = {"bufferView": len(self.views) - 1, "componentType": component, "count": len(rows), "type": kind}
        if bounds:
            wide = [row if isinstance(row, tuple) else (row,) for row in rows]
            # As the buffer holds them: in single precision.
            single = lambda x: struct.unpack("<f", struct.pack("<f", x))[0]
            accessor["min"] = [single(min(r[i] for r in wide)) for i in range(len(wide[0]))]
            accessor["max"] = [single(max(r[i] for r in wide)) for i in range(len(wide[0]))]
        self.accessors.append(accessor)
        return len(self.accessors) - 1

    def material(self, name, colour=None, rough=0.9, metal=0.0, glow=None):
        pbr = {"metallicFactor": metal, "roughnessFactor": rough}
        if colour:
            pbr["baseColorFactor"] = [*colour, 1]
        else:
            pbr["baseColorTexture"] = {"index": 0}
        made = {"name": name, "doubleSided": True, "pbrMetallicRoughness": pbr}
        if glow:
            made["emissiveFactor"] = glow
        self.out["materials"].append(made)
        return len(self.out["materials"]) - 1

    def mesh(self, name, mesh, material, skinned=False, targets=()):
        attributes = {"POSITION": self.put("f", mesh.points, "VEC3", 5126, True), "NORMAL": self.put("f", mesh.normals, "VEC3", 5126),
                      "TEXCOORD_0": self.put("f", mesh.uvs, "VEC2", 5126)}
        if skinned:
            four = lambda held, at, none: tuple(h[at] for h in held) + (none,) * (4 - len(held))
            attributes["JOINTS_0"] = self.put("B", [four(h, 0, 0) for h in mesh.held], "VEC4", 5121)
            attributes["WEIGHTS_0"] = self.put("f", [four(h, 1, 0.0) for h in mesh.held], "VEC4", 5126)
        part = {"attributes": attributes, "indices": self.put("H", [i for f in mesh.faces for i in f], "SCALAR", 5123), "material": material}
        made = {"name": name, "primitives": [part]}
        if targets:
            part["targets"] = [{"POSITION": self.put("f", [sub(b, a) for a, b in zip(mesh.points, t)], "VEC3", 5126, True)} for _, t in targets]
            made["extras"] = {"targetNames": [name for name, _ in targets]}
        self.out["meshes"].append(made)
        return len(self.out["meshes"]) - 1

    def node(self, **node):
        self.out["nodes"].append(node)
        return len(self.out["nodes"]) - 1

    def write(self, path, roots):
        self.out.update({"scenes": [{"nodes": roots}], "bufferViews": self.views, "accessors": self.accessors, "buffers": [
            {"uri": "data:application/octet-stream;base64," + base64.b64encode(bytes(self.data)).decode(), "byteLength": len(self.data)}]})
        path.write_text(json.dumps(self.out, indent=1) + "\n")


# Name, the joint it hangs from, and its place from there.
BONES = [
    ("root", None, (0, 0, 0)), ("hips", "root", (0, 0.76, 0)), ("chest", "hips", (0, 0.22, 0)), ("head", "chest", (0, 0.36, 0)),
    ("arm.l", "chest", (0.21, 0.27, 0)), ("elbow.l", "arm.l", (0.06, -0.24, 0)), ("hand.l", "elbow.l", (0.02, -0.22, 0.02)),
    ("arm.r", "chest", (-0.21, 0.27, 0)), ("elbow.r", "arm.r", (-0.06, -0.24, 0)), ("hand.r", "elbow.r", (-0.02, -0.22, 0.02)),
    ("hip.l", "hips", (0.1, 0, 0)), ("knee.l", "hip.l", (0, -0.34, 0.01)), ("ankle.l", "knee.l", (0, -0.34, -0.01)),
    ("hip.r", "hips", (-0.1, 0, 0)), ("knee.r", "hip.r", (0, -0.34, 0.01)), ("ankle.r", "knee.r", (0, -0.34, -0.01)),
]
NAMES = [name for name, _, _ in BONES]


def rests():
    at = {}
    for name, parent, place in BONES:
        at[name] = add(at[parent], place) if parent else place
    return at


def figure(out):
    f, at, m = File("the figure"), rests(), Mesh()
    one = lambda name: ((NAMES.index(name), 1.0),)
    both = lambda a, b, share=0.5: ((NAMES.index(a), 1 - share), (NAMES.index(b), share))
    up = lambda name, y, x=0, z=0: add(at[name], (x, y, z))
    # The coat, from its wide hem to the neck; the hem swings with the hips.
    m.tube([(up("hips", -0.26), 0.25, one("hips")), (up("hips", -0.1), 0.21, one("hips")), (up("hips", 0.06), 0.175, one("hips")),
            (up("hips", 0.17), 0.17, both("hips", "chest")), (up("chest", 0.1), 0.195, one("chest")), (up("chest", 0.24), 0.18, one("chest")),
            (up("chest", 0.31), 0.09, one("chest")), (up("chest", 0.35), 0, one("chest"))], "coat", 18, 0.82)
    m.tube([(up("hips", 0.05), 0.185, one("hips")), (up("hips", 0.1), 0.185, one("hips"))], "belt", 18, 0.82)
    m.tube([(up("chest", 0.26), 0.13, one("chest")), (up("chest", 0.31), 0.145, one("chest")), (up("chest", 0.36), 0.115, one("chest"))], "scarf", 16, 0.95)
    # The head in a pointed hood that falls back.
    m.ball(up("head", 0.13, 0, 0.012), 0.135, "skin", one("head"), 1.1)
    m.tube([(up("head", 0.0, 0, -0.035), 0.13, one("head")), (up("head", 0.1, 0, -0.045), 0.165, one("head")), (up("head", 0.2, 0, -0.04), 0.155, one("head")),
            (up("head", 0.29, 0, -0.07), 0.1, one("head")), (up("head", 0.36, 0, -0.14), 0.05, one("head")), (up("head", 0.39, 0, -0.24), 0, one("head"))], "hood", 16)
    for side in (-1, 1):
        m.ball(up("head", 0.145, 0.05 * side, 0.137), 0.018, "eyes", one("head"), 1.5, 6, 8)
    for s in "lr":
        arm, elbow, hand, hip, knee, ankle = (f"{j}.{s}" for j in ("arm", "elbow", "hand", "hip", "knee", "ankle"))
        between = lambda a, b, share: add(at[a], mul(sub(at[b], at[a]), share))
        m.tube([(add(at[arm], (0, 0.05, 0)), 0, one(arm)), (add(at[arm], (0, 0.03, 0)), 0.05, one(arm)), (between(arm, elbow, 0.2), 0.068, one(arm)), (between(arm, elbow, 0.75), 0.058, one(arm)),
                (at[elbow], 0.056, both(arm, elbow)), (between(elbow, hand, 0.3), 0.056, one(elbow)), (between(elbow, hand, 0.85), 0.066, one(elbow))], "coat", 12)
        m.ball(add(at[hand], (0, -0.015, 0)), 0.048, "skin", one(hand), 1.15, 7, 10)
        m.tube([(between(hip, knee, -0.05), 0.085, one(hip)), (between(hip, knee, 0.7), 0.07, one(hip)), (at[knee], 0.064, both(hip, knee)),
                (between(knee, ankle, 0.35), 0.06, one(knee))], "trousers", 12)
        m.tube([(between(knee, ankle, 0.3), 0.075, one(knee)), (between(knee, ankle, 0.8), 0.06, one(knee)), (add(at[ankle], (0, 0, 0)), 0.062, both(knee, ankle)),
                (add(at[ankle], (0, -0.08, 0)), 0.062, one(ankle))], "boots", 12)
        m.tube([(add(at[ankle], (0, -0.045, -0.055)), 0, one(ankle)), (add(at[ankle], (0, -0.042, -0.04)), 0.036, one(ankle)), (add(at[ankle], (0, -0.038, 0.06)), 0.041, one(ankle)),
                (add(at[ankle], (0, -0.045, 0.13)), 0.033, one(ankle)), (add(at[ankle], (0, -0.05, 0.155)), 0, one(ankle))], "boots", 10)
    # The lamplighter's pole, held upright in the right hand.
    grip = add(at["hand.r"], (0, -0.015, 0.0))
    m.tube([(add(grip, (0, -0.35, 0)), 0.013, one("hand.r")), (add(grip, (0, 1.0, 0)), 0.011, one("hand.r"))], "wood", 8)
    m.tube([(add(grip, (0, 1.0, 0)), 0.022, one("hand.r")), (add(grip, (0, 1.04, 0)), 0.03, one("hand.r"))], "iron", 10)

    body = f.mesh("lamplighter", m, f.material("cloth"), skinned=True)
    first = len(f.out["nodes"])
    for name, _, place in BONES:
        under = [first + i for i, (_, parent, _) in enumerate(BONES) if parent == name]
        f.node(name=name, translation=list(place), **({"children": under} if under else {}))
    binds = [(1.0, 0, 0, 0, 0, 1.0, 0, 0, 0, 0, 1.0, 0, -at[n][0], -at[n][1], -at[n][2], 1.0) for n in NAMES]
    f.out["skins"] = [{"name": "lamplighter", "joints": list(range(first, first + len(BONES))), "inverseBindMatrices": f.put("f", binds, "MAT4", 5126)}]
    drawn = f.node(name="body", mesh=body, skin=0)
    whole = f.node(name="figure", children=[first, drawn])

    def turn(x=0.0, y=0.0, z=0.0):
        """About z, then x, then y, in radians."""
        q = (0.0, 0.0, 0.0, 1.0)
        for axis, angle in ((1, y), (0, x), (2, z)):
            p = [0.0, 0.0, 0.0, math.cos(angle / 2)]
            p[axis] = math.sin(angle / 2)
            ax, ay, az, aw = q
            bx, by, bz, bw = p
            q = (aw * bx + ax * bw + ay * bz - az * by, aw * by - ax * bz + ay * bw + az * bx, aw * bz + ax * by - ay * bx + az * bw, aw * bw - ax * bx - ay * by - az * bz)
        return q

    f.out["animations"] = []

    def clip(name, seconds, steps, pose):
        """`pose(t)`, t from 0 to 1, says each joint's turn, and the hips'
        height over their rest."""
        poses = [pose(i / steps) for i in range(steps + 1)]
        times = f.put("f", [seconds * i / steps for i in range(steps + 1)], "SCALAR", 5126, True)
        samplers, channels = [], []
        def move(joint, path, rows, kind):
            samplers.append({"input": times, "output": f.put("f", rows, kind, 5126), "interpolation": "LINEAR"})
            channels.append({"sampler": len(samplers) - 1, "target": {"node": first + NAMES.index(joint), "path": path}})
        for joint in NAMES[1:]:
            move(joint, "rotation", [turns.get(joint, turn()) for turns, _ in poses], "VEC4")
        move("hips", "translation", [add(BONES[1][2], (0, high, 0)) for _, high in poses], "VEC3")
        f.out["animations"].append({"name": name, "samplers": samplers, "channels": channels})

    # The right arm holds the pole forward and out of the way, whatever
    # the rest does: the hand undoes the arm's turns.
    def pole(lift=0.0):
        up_, fore = -0.35 + lift, -1.1
        return {"arm.r": turn(x=up_, z=-0.12), "elbow.r": turn(x=fore), "hand.r": turn(x=-(up_ + fore), z=0.1)}

    def idle(t):
        b = math.sin(2 * math.pi * t)
        return ({"chest": turn(x=0.02 + 0.015 * b), "head": turn(x=-0.02 - 0.01 * b, y=0.12 * math.sin(2 * math.pi * t)),
                 "arm.l": turn(x=0.03 * b, z=0.12), "elbow.l": turn(x=-0.25 - 0.04 * b), **pole(0.02 * b)}, 0.004 * b - 0.004)

    def walk(t):
        """A whole stride: 1.7 m over the ground."""
        a = 2 * math.pi * t
        def leg(a):
            # Forward is a turn of the thigh about x against the clock; the
            # knee bends while the leg comes forward.
            thigh = -0.12 - 0.62 * math.sin(a)
            knee = 0.22 + 1.05 * max(0.0, math.cos(a)) ** 1.5
            foot = -(thigh + knee) * 0.55 + 0.1
            return thigh, knee, foot
        (tl, kl, fl), (tr, kr, fr) = leg(a), leg(a + math.pi)
        s, bob = math.sin(a), math.cos(2 * a)
        return ({"hips": turn(x=0.1, y=-0.12 * s, z=0.03 * math.cos(a)), "chest": turn(x=0.06, y=0.22 * s), "head": turn(x=-0.12, y=-0.1 * s),
                 "arm.l": turn(x=0.65 * s, z=0.14), "elbow.l": turn(x=-0.75 + 0.25 * s), **pole(-0.12 * s),
                 "hip.l": turn(x=tl), "knee.l": turn(x=kl), "ankle.l": turn(x=fl),
                 "hip.r": turn(x=tr), "knee.r": turn(x=kr), "ankle.r": turn(x=fr)}, -0.045 + 0.022 * bob)

    def leap(t):
        """Off the ground: the legs drawn up, then reaching down."""
        draw = math.sin(math.pi * min(t * 1.3, 1.0))
        return ({"hips": turn(x=0.12), "chest": turn(x=0.08), "head": turn(x=-0.15), "arm.l": turn(x=-0.4 - 0.5 * draw, z=0.5 + 0.3 * draw), "elbow.l": turn(x=-0.5),
                 **pole(-0.35 * draw), "hip.l": turn(x=-0.5 - 0.6 * draw), "knee.l": turn(x=0.6 + 0.8 * draw), "ankle.l": turn(x=0.25),
                 "hip.r": turn(x=0.25 - 0.3 * draw), "knee.r": turn(x=0.5 + 0.5 * draw), "ankle.r": turn(x=0.3)}, 0.0)

    clip("idle", 3.0, 24, idle)
    clip("walk", 1.0, 24, walk)
    clip("leap", 0.9, 16, leap)
    f.write(out / "figure.gltf", [whole])


def pieces(out):
    f = File("the island")
    painted, roots = f.material("painted"), []

    def piece(name, mesh, material=painted, targets=()):
        roots.append(f.node(name=name, mesh=f.mesh(name, mesh, material, targets=targets)))

    # Ground: the top is at the origin's height, the middle over it.
    for name, size, top, side in (
        ("isle", (10, 2.4, 10), "grass", "earth"), ("isle-wide", (14, 2.4, 12), "grass", "earth"), ("isle-small", (8, 2.4, 8), "grass", "earth"), ("bare", (8, 2.4, 8), "pale", "stone"),
        ("stone", (2, 2.4, 2), "pale", "stone"), ("ramp", (5, 0.6, 10.6), "pale", "stone"), ("plank", (4, 0.24, 1.3), "wood", "wood"),
        ("step", (3, 2.0, 0.7), "pale", "stone"),
    ):
        m = Mesh()
        m.slab(size, top, side, (0, -size[1] / 2, 0), 0.05 if name in ("step", "plank") else 0.14)
        piece(name, m)
    # A crate, about its middle, with a frame of darker wood.
    m = Mesh()
    m.slab((0.7, 0.7, 0.7), "crate", "crate", bevel=0.03)
    for x in (-1, 1):
        for z in (-1, 1):
            m.slab((0.09, 0.72, 0.09), "wood", "wood", (0.32 * x, 0, 0.32 * z), 0.01)
    piece("crate", m)
    # A boulder about its middle: not quite round to look at.
    m = Mesh()
    m.ball((0, 0, 0), 0.7, "stone", rings=8, sides=11)
    m.points = [mul(p, 1 - 0.05 * (0.5 + 0.5 * math.sin(7 * p[0] + 3 * p[1] + 5 * p[2]))) for p in m.points]
    piece("boulder", m)
    # A tree: the trunk stands in the way and the crown does not.
    m = Mesh()
    m.tube([((0, -0.1, 0), 0.16, ((0, 1.0),)), ((0, 0.9, 0), 0.1, ((0, 1.0),))], "wood", 9)
    piece("trunk", m)
    m = Mesh()
    for base, high, wide in ((0.7, 1.5, 0.95), (1.5, 1.3, 0.75), (2.2, 1.2, 0.52)):
        m.tube([((0, base, 0), wide, ((0, 1.0),)), ((0, base + high, 0), 0, ((0, 1.0),))], "leaf", 10)
    piece("crown", m)
    m = Mesh()
    for i in range(9):
        a, r = i * 2.4, 0.05 + 0.03 * i
        x, z, h = r * math.cos(a), r * math.sin(a), 0.16 + 0.05 * (i % 3)
        m.tube([((x, -0.02, z), 0.03, ((0, 1.0),)), ((x * 1.5, h, z * 1.5), 0, ((0, 1.0),))], "leaf", 5)
    piece("tuft", m)
    # Reeds, thinner and higher than a tuft, some with a head.
    m = Mesh()
    for i in range(11):
        a, r = i * 2.4, 0.08 + 0.05 * i
        x, z, h = r * math.cos(a), r * math.sin(a), 0.8 + 0.13 * (i % 5)
        m.tube([((x, -0.3, z), 0.022, ((0, 1.0),)), ((x * 1.2, h, z * 1.2), 0, ((0, 1.0),))], "leaf", 5)
        if i % 3 == 0:
            m.tube([((x * 1.2, h - 0.12, z * 1.2), 0.035, ((0, 1.0),)), ((x * 1.2, h + 0.1, z * 1.2), 0.035, ((0, 1.0),))], "wood", 6)
    piece("reeds", m)
    # A rotten plank, as large as a sound one and in five boards.
    m = Mesh()
    for i in range(5):
        m.slab((0.72, 0.2, 1.3 - 0.12 * (i % 2)), "boots" if i % 2 else "belt", "boots", (-1.62 + 0.81 * i, -0.12 + 0.02 * (i % 3 - 1), 0.03 * (i % 3 - 1)), 0.03)
    m.slab((4, 0.1, 0.16), "boots", "boots", (0, -0.19, 0.35), 0.01)
    m.slab((4, 0.1, 0.16), "boots", "boots", (0, -0.19, -0.35), 0.01)
    piece("rotten", m)
    # A lantern on its post: iron, with a cage the flame sits in 1.62 up.
    m = Mesh()
    held = ((0, 1.0),)
    m.tube([((0, 0, 0), 0.16, held), ((0, 0.12, 0), 0.12, held), ((0, 0.16, 0), 0.05, held), ((0, 1.38, 0), 0.04, held), ((0, 1.44, 0), 0.16, held), ((0, 1.48, 0), 0.17, held)], "iron", 12)
    for i in range(6):
        a = math.pi * i / 3
        x, z = 0.14 * math.cos(a), 0.14 * math.sin(a)
        m.tube([((x, 1.47, z), 0.012, held), ((x, 1.82, z), 0.012, held)], "iron", 6)
    m.tube([((0, 1.81, 0), 0.19, held), ((0, 1.86, 0), 0.18, held), ((0, 1.98, 0), 0.05, held), ((0, 2.05, 0), 0, held)], "iron", 12)
    piece("lantern", m)
    # Its flame, about its middle, with two ways to lick.
    m = Mesh()
    m.tube([((0, -0.11, 0), 0, held), ((0, -0.08, 0), 0.05, held), ((0, -0.02, 0), 0.07, held), ((0, 0.05, 0), 0.05, held), ((0, 0.12, 0), 0.02, held), ((0, 0.17, 0), 0, held)], "scarf", 10)
    high = lambda p: max(0.0, p[1] + 0.08)
    piece("flame", m, f.material("flame", (1.0, 0.6, 0.2), 1.0, glow=[1.0, 0.62, 0.22]),
          [("tall", [add(p, (0, high(p) * 0.5, 0)) for p in m.points]), ("lean", [add(p, (high(p) ** 2 * 1.6, 0, 0)) for p in m.points])])
    # The gate: two pillars and a lintel, and the bars between them, which
    # are a piece of their own and slide.
    m = Mesh()
    m.slab((0.6, 2.8, 0.6), "pale", "stone", (0, 1.4, 0), 0.06)
    piece("pillar", m)
    m = Mesh()
    m.slab((3.8, 0.4, 0.8), "pale", "stone", (0, 0.2, 0), 0.08)
    piece("lintel", m)
    m = Mesh()
    for i in range(8):
        x = -0.98 + 0.28 * i
        m.tube([((x, 0, 0), 0.035, held), ((x, 2.6, 0), 0.035, held)], "iron", 8)
    for y in (0.5, 2.1):
        m.slab((2.2, 0.08, 0.06), "iron", "iron", (0, y, 0), 0.01)
    piece("bars", m)
    # A wall beside the gate, so that there is one way.
    m = Mesh()
    m.slab((2.4, 1.6, 0.5), "pale", "stone", (0, 0.8, 0), 0.08)
    piece("wall", m)
    # The sea.
    m = Mesh()
    m.flat([(-90, 0, 90), (90, 0, 90), (90, 0, -90), (-90, 0, -90)], "leaf")
    piece("sea", m, f.material("water", (0.03, 0.09, 0.14), 0.18))
    f.write(out / "pieces.gltf", roots)


if __name__ == "__main__":
    where = Path(sys.argv[1])
    where.mkdir(parents=True, exist_ok=True)
    figure(where)
    pieces(where)
