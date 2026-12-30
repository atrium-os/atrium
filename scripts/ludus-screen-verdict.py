#!/usr/bin/env python3
"""Judge the screens the Ludus display gate kept (docs/spec/ludus.md §9).

    ludus-screen-verdict.py RUN_DIRECTORY

RUN_DIRECTORY holds screen-both.png and geometry-both.tsv (two games held at
the same frame of the same play, each with its scene bound into its window)
and screen-after.png and geometry-after.tsv (one game killed, the other held
at a later frame). The last line printed is `screen ok` or `screen FAIL: why`.

    ludus-screen-verdict.py RUN_DIRECTORY launch

judges screen-launch.png and geometry-launch.tsv instead: one game, launched
the ordinary way, standing still with the scene limend bound into its
window. The last line is `launch ok` or `launch FAIL: why`.

    ludus-screen-verdict.py RUN_DIRECTORY newgame

judges screen-newgame.png and geometry-newgame.tsv: the game of a project
fresh from the SDK's template, its red ball lying in the middle of its
scene; and pushed-newgame-N.png, taken while the up arrow was held, one of
which must show the ball further away, which is higher. The last line is
`newgame ok` or `newgame FAIL: why`.

    ludus-screen-verdict.py RUN_DIRECTORY lamplighter

judges screen-lamplighter.png and pushed-lamplighter-N.png the same way:
the figure in its red coat stands in the scene, and while the up arrow is
held it stays in the picture and most of the rest changes, since the view
goes along. The last line is `lamplighter ok` or `lamplighter FAIL: why`.

    ludus-screen-verdict.py RUN_DIRECTORY menu

judges screen-lamplighter{title,pause,still}.png: the game's title page and
its pause, each over the scene, which is as large and in the same place as
in play, and the pause the same a while later. The last line is `menu ok` or `menu FAIL: why`.

    ludus-screen-verdict.py RUN_DIRECTORY level

judges screen-level.png and screen-level{ball,up,set,copy,wrong}.png with
geometry-level.tsv: the same project's level in Artifex, before its ball was
chosen and after, with the ball dragged up, with it made blue in the panel,
with a copy of it on the floor beside it, and, all that undone, with a level that no longer cooks. Of the picture only the marks round the ball and its
handles may change, and the ball where it is dragged. The last line is `level ok` or
`level FAIL: why`.

    ludus-screen-verdict.py RUN_DIRECTORY live

judges that project's game Run from Artifex: screen-levelrun.png and
screen-levelfollow.png, the picture before and after it follows the game,
where the ball has fallen to the floor; and screen-live.png and
pushed-live-N.png, the game's own window over a corner, with the up arrow
held after the push was made to pull: the ball must come nearer, which is
lower. The last line is `live ok` or `live FAIL: why`.
"""
import struct
import sys
import zlib
from pathlib import Path

SCENE = (320, 180)
SCENE_AT = (16, 40)
# Where Artifex, over a whole screen of 1280 by 720, has a level's picture:
# right of its strip and list, under its two bars, over its line of status.
LEVEL = (348, 88, 932, 608)
MAX_PNG = 64 << 20


def png(path):
    """Decode an 8-bit RGB or RGBA, non-interlaced PNG to rows of RGB tuples."""
    data = path.read_bytes()
    if len(data) > MAX_PNG or data[:8] != b"\x89PNG\r\n\x1a\n":
        raise ValueError(f"{path.name}: not a PNG")
    at, idat, head = 8, b"", None
    while at + 8 <= len(data):
        (length,), kind = struct.unpack(">I", data[at:at + 4]), data[at + 4:at + 8]
        body = data[at + 8:at + 8 + length]
        if kind == b"IHDR":
            head = struct.unpack(">IIBBBBB", body)
        elif kind == b"IDAT":
            idat += body
        at += 12 + length
    if head is None:
        raise ValueError(f"{path.name}: no header")
    width, height, depth, colour, _, _, interlace = head
    if depth != 8 or colour not in (2, 6) or interlace != 0:
        raise ValueError(f"{path.name}: unsupported PNG form")
    n = 3 if colour == 2 else 4
    raw = zlib.decompress(idat)
    stride = width * n
    if len(raw) != (stride + 1) * height:
        raise ValueError(f"{path.name}: truncated")
    rows, prev = [], bytearray(stride)
    for y in range(height):
        f = raw[y * (stride + 1)]
        line = bytearray(raw[y * (stride + 1) + 1:(y + 1) * (stride + 1)])
        for i in range(stride):
            a = line[i - n] if i >= n else 0
            b = prev[i]
            c = prev[i - n] if i >= n else 0
            if f == 1:
                line[i] = (line[i] + a) & 255
            elif f == 2:
                line[i] = (line[i] + b) & 255
            elif f == 3:
                line[i] = (line[i] + ((a + b) >> 1)) & 255
            elif f == 4:
                p = a + b - c
                pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
                line[i] = (line[i] + (a if pa <= pb and pa <= pc else b if pb <= pc else c)) & 255
            elif f != 0:
                raise ValueError(f"{path.name}: bad filter")
        rows.append([tuple(line[x * n:x * n + 3]) for x in range(width)])
        prev = line
    return rows


def parents(path):
    """Origins of the windows that have a child bound into them, left to right."""
    surfaces, bound = {}, []
    for line in path.read_text().splitlines()[1:]:
        f = line.split("\t")
        if f[0] == "surface" and len(f) == 8:
            surfaces[f[1]] = (round(float(f[4])), round(float(f[5])))
        elif f[0] == "embed" and len(f) == 3:
            bound.append(f[2])
    return sorted(surfaces[p] for p in bound if p in surfaces)


def crop(rows, origin, at=SCENE_AT, size=SCENE):
    x0, y0 = origin[0] + at[0], origin[1] + at[1]
    if y0 + size[1] > len(rows) or x0 + size[0] > len(rows[0]):
        raise ValueError(f"the part at {x0},{y0} is off the screen")
    return [p for row in rows[y0:y0 + size[1]] for p in row[x0:x0 + size[0]]]


def heading(rows, origin):
    """The strip above the scene, where the game draws its own line of text."""
    return crop(rows, origin, (SCENE_AT[0], 4), (SCENE[0], SCENE_AT[1] - 8))


def differing(a, b):
    return sum(1 for p, q in zip(a, b) if p != q)


def main():
    run = Path(sys.argv[1])
    total = SCENE[0] * SCENE[1]
    both, after = png(run / "screen-both.png"), png(run / "screen-after.png")
    print(f"screen {len(both[0])}x{len(both)}")
    held = parents(run / "geometry-both.tsv")
    left = parents(run / "geometry-after.tsv")
    print(f"windows with a scene bound: both {held}, after {left}")
    if len(held) != 2:
        return f"expected two games' windows with a scene bound, found {len(held)}"
    if len(left) != 1 or left[0] != held[1]:
        return f"after the kill only the second game's window should hold a scene, found {left}"
    a, b = crop(both, held[0]), crop(both, held[1])
    colours_a, colours_b = len(set(a)), len(set(b))
    apart = differing(a, b)
    print(f"both: colours {colours_a} and {colours_b}; pixels differing between the two scenes {apart} of {total}")
    if min(colours_a, colours_b) < 50:
        return "a scene on the screen is nearly one colour: not a rendered frame"
    if apart * 200 > total:
        return "the two games held at the same frame show different pictures"
    gone, later = crop(after, held[0]), crop(after, held[1])
    changed_a, changed_b = differing(a, gone), differing(b, later)
    print(f"after: where the killed game's scene was, {changed_a} pixels changed and {len(set(gone))} colours remain; "
          f"the other scene has {len(set(later))} colours and {changed_b} pixels moved on")
    if changed_a * 2 < total:
        return "the killed game's scene is still on the screen"
    if len(set(later)) < 50 or changed_b < 200:
        return "the surviving game's scene did not move on"
    line_a, line_b, line_later = heading(both, held[0]), heading(both, held[1]), heading(after, held[1])
    rewritten = differing(line_b, line_later)
    print(f"heading: {len(set(line_a))} and {len(set(line_b))} colours with both showing, "
          f"{differing(line_a, line_b)} pixels apart; {rewritten} pixels rewritten after the ball moved")
    if min(len(set(line_a)), len(set(line_b))) < 2:
        return "a game's own line of text is not on the screen"
    if rewritten < 20:
        return "the surviving game's line of text did not follow the ball"
    return None


def launched():
    run = Path(sys.argv[1])
    screen = png(run / "screen-launch.png")
    held = parents(run / "geometry-launch.tsv")
    print(f"windows with a scene bound: {held}")
    if len(held) != 1:
        return f"expected one game's window with a scene bound, found {len(held)}"
    scene, line = crop(screen, held[0]), heading(screen, held[0])
    # The window's own background beside the scene: one flat colour.
    margin = crop(screen, held[0], (2, SCENE_AT[1]), (SCENE_AT[0] - 4, SCENE[1]))
    print(f"scene: {len(set(scene))} colours; heading: {len(set(line))} colours; margin: {len(set(margin))}")
    if len(set(scene)) < 50:
        return "the scene's place is nearly one colour: not a rendered frame"
    if len(set(line)) < 2:
        return "the game's own line of text is not on the screen"
    if len(set(margin)) != 1:
        return "the window's margin is not its own flat background: wrong place judged"
    return None


def window_of_the_scene(path):
    """The one window with a child bound into it: x, y, width, height."""
    surfaces, bound = {}, set()
    for line in path.read_text().splitlines()[1:]:
        f = line.split("\t")
        if f[0] == "surface" and len(f) == 8:
            surfaces[f[1]] = tuple(round(float(v)) for v in f[4:8])
        elif f[0] == "embed" and len(f) == 3:
            bound.add(f[2])
    if len(bound) != 1 or not bound <= surfaces.keys():
        raise ValueError(f"expected one window with a scene bound, found {len(bound)}")
    return surfaces[bound.pop()]


def ball(rows, window):
    """The red pixels in the window: how many, and their middle's height."""
    x0, y0, w, h = window
    ys = [y - y0 for y in range(max(y0, 0), min(y0 + h, len(rows)))
          for r, g, b in rows[y][max(x0, 0):x0 + w] if r > 60 and r > 1.7 * g and r > 1.7 * b]
    return len(ys), sum(ys) / len(ys) if ys else None


def new_game():
    run = Path(sys.argv[1])
    window = window_of_the_scene(run / "geometry-newgame.tsv")
    screen = png(run / "screen-newgame.png")
    x0, y0, w, h = window
    colours = len({p for row in screen[max(y0, 0):y0 + h] for p in row[max(x0, 0):x0 + w]})
    count, rest = ball(screen, window)
    print(f"window {window}: {colours} colours; the ball is {count} pixels, its middle at height {rest}")
    if colours < 50:
        return "the scene is nearly one colour: not a rendered frame"
    if count < 40:
        return "the ball is not on the screen"
    highest = rest
    for path in sorted(run.glob("pushed-newgame-*.png")):
        try:
            seen, middle = ball(png(path), window)
        except (ValueError, zlib.error, struct.error) as e:
            # Copied while the compositor was writing it.
            print(f"{path.name}: {e}")
            continue
        print(f"{path.name}: {seen} pixels at {middle}")
        if seen >= 10:
            highest = min(highest, middle)
    if highest > rest - 4:
        return "the ball did not roll away while the up arrow was held"
    return None


def lamplighter():
    run = Path(sys.argv[1])
    window = window_of_the_scene(run / "geometry-lamplighter.tsv")
    screen = png(run / "screen-lamplighter.png")
    x0, y0, w, h = window
    inside = [(x, y) for y in range(max(y0, 0), min(y0 + h, len(screen))) for x in range(max(x0, 0), min(x0 + w, len(screen[0])))]
    colours = len({screen[y][x] for x, y in inside})
    count, _ = ball(screen, window)
    print(f"window {window}: {colours} colours; the figure's coat is {count} pixels")
    if colours < 200:
        return "the scene is nearly one colour: not a rendered frame"
    if count < 60:
        return "the figure is not on the screen"
    most = 0.0
    for path in sorted(run.glob("pushed-lamplighter-*.png")):
        try:
            now = png(path)
            seen, _ = ball(now, window)
        except (ValueError, zlib.error, struct.error) as e:
            print(f"{path.name}: {e}")
            continue
        moved = sum(max(abs(a - b) for a, b in zip(screen[y][x], now[y][x])) > 12 for x, y in inside) / max(len(inside), 1)
        print(f"{path.name}: coat {seen} pixels, {moved:.0%} of the picture is another")
        if seen >= 60:
            most = max(most, moved)
    if most < 0.15:
        return "the figure did not walk on while the up arrow was held"
    return None


def menu():
    run = Path(sys.argv[1])
    window = window_of_the_scene(run / "geometry-lamplighter.tsv")
    x0, y0, w, h = window
    title, playing, pause, still = (png(run / f"screen-lamplighter{name}.png") for name in ("title", "", "pause", "still"))
    inside = [(x, y) for y in range(max(y0, 0), min(y0 + h, len(title))) for x in range(max(x0, 0), min(x0 + w, len(title[0])))]
    def near(p, q):
        return max(abs(a - b) for a, b in zip(p, q)) <= 6
    # PAGE in ludus/src/play.rs: the line that is chosen.
    chosen = (43, 61, 84)
    left = [(x, y) for x, y in inside if x < x0 + w * 0.38]
    def light(screen):
        return sum(sum(screen[y][x]) for x, y in left) / (3 * max(len(left), 1))
    # What the page only dims: the scene there is the played one, darker.
    right = [(x, y) for x, y in inside if x > x0 + w * 0.75]
    def grey(screen):
        return [sum(screen[y][x]) for x, y in right]
    def alike(one, other):
        ma, mb = sum(one) / len(one), sum(other) / len(other)
        va, vb = sum((a - ma) ** 2 for a in one), sum((b - mb) ** 2 for b in other)
        return sum((a - ma) * (b - mb) for a, b in zip(one, other)) / max((va * vb) ** 0.5, 1)
    bright = light(playing)
    for name, screen in (("title", title), ("pause", pause), ("play", playing)):
        line = sum(near(screen[y][x], chosen) for x, y in inside)
        words = sum(min(screen[y][x]) > 200 for x, y in left)
        seen, same = len({screen[y][x] for x, y in right}), alike(grey(screen), grey(playing))
        print(f"{name}: chosen line {line} pixels, words {words}, left side {light(screen):.0f} bright, right of it {seen} colours, {same:.2f} like the play")
        if name == "play":
            if line > 500:
                return "the page is still there while the game is played"
        elif line < 500 or words < 40 or light(screen) > 0.75 * bright:
            return f"the {name} page is not on the screen"
        elif seen < 60:
            return f"the scene is not under the {name} page"
        elif name == "title" and same < 0.9:
            return "the scene under the title page is not where it is played"
    moved = sum(pause[y][x] != still[y][x] for x, y in inside)
    print(f"{moved} pixels changed in the pause")
    if moved:
        return "something moved while the game was paused"
    return None


def levels():
    run = Path(sys.argv[1])
    window = window_of_the_scene(run / "geometry-lamplighternext.tsv")
    x0, y0, w, h = window
    home, after = (png(run / f"screen-lamplighter{name}.png") for name in ("home", "next"))
    inside = [(x, y) for y in range(max(y0, 0), min(y0 + h, len(after))) for x in range(max(x0, 0), min(x0 + w, len(after[0])))]
    def other(now, then):
        return sum(max(abs(a - b) for a, b in zip(now[y][x], then[y][x])) > 12 for x, y in inside) / max(len(inside), 1)
    colours = len({after[y][x] for x, y in inside})
    coats = [ball(screen, window)[0] for screen in (home, after)]
    print(f"window {window}: {colours} colours, coats {coats} pixels, {other(after, home):.0%} of the picture is another than at home")
    if colours < 200 or coats[1] < 60:
        return "the next level is not on the screen with its figure"
    if other(after, home) < 0.4:
        return "the picture is still the last level's"
    most = 0.0
    for path in sorted(run.glob("pushed-lamplighternext-*.png")):
        try:
            most = max(most, other(png(path), after))
        except (ValueError, zlib.error, struct.error) as e:
            print(f"{path.name}: {e}")
    print(f"at most {most:.0%} of the picture changed while the up arrow was held")
    if most < 0.15:
        return "the figure did not walk in the next level: the keys are not the game's any more"
    return None


def level():
    run = Path(sys.argv[1])
    if window_of_the_scene(run / "geometry-level.tsv") != (0, 0, 1280, 720):
        return "Artifex is not over the whole screen"
    x0, y0, w, h = LEVEL
    before, after, up, blue, copy, wrong = (png(run / f"screen-{name}.png") for name in ("level", "levelball", "levelup", "levelset", "levelcopy", "levelwrong"))
    inside = [(x, y) for y in range(max(y0, 0), min(y0 + h, len(before))) for x in range(max(x0, 0), min(x0 + w, len(before[0])))]
    colours = len({before[y][x] for x, y in inside})
    count, height = ball(before, LEVEL)
    marked = [(x - x0, y - y0) for x, y in inside if before[y][x] != after[y][x]]
    print(f"picture {LEVEL}: {colours} colours; the ball is {count} pixels, its middle at height {height}; "
          f"{len(marked)} pixels marked")
    if len(inside) != w * h:
        return "the picture is not whole on the screen"
    if colours < 50:
        return "the picture is nearly one colour: not a rendered frame"
    if count < 200:
        return "the ball is not in the picture"
    if len(marked) < 100:
        return "nothing marks the chosen ball"
    left, right = min(x for x, _ in marked), max(x for x, _ in marked)
    top, bottom = min(y for _, y in marked), max(y for _, y in marked)
    print(f"the marks lie in {left}..{right} by {top}..{bottom}")
    # The ball is two metres up over the middle; its box is a metre wide,
    # and its arrows reach a metre and a half out of it.
    if not (left < w / 2 < right and top < height < bottom):
        return "the marks are not round the ball"
    if right - left > w / 3 or bottom - top > h / 2:
        return "more than the marks changed"
    # Up by three quarters of a metre, which is 49 pixels there.
    risen = ball(after, LEVEL)[1] - ball(up, LEVEL)[1]
    print(f"dragged, the ball is {risen} pixels higher")
    if not 44 < risen < 54:
        return "the ball is not where it was dragged"
    # Blue where the ball was red; its box, its handles and a glint lie over
    # some of it.
    was = [(x, y) for x, y in inside if ball([before[y][x:x + 1]], (0, 0, 1, 1))[0]]
    painted = sum(b > 60 and b > 2 * max(r, g) for r, g, b in (blue[y][x] for x, y in was))
    still = sum(b > 60 and b > 2 * max(r, g) for r, g, b in (after[y][x] for x, y in was))
    print(f"given another colour, {painted} of the ball's {len(was)} pixels are blue; {still} were before")
    if painted < 0.7 * len(was) or still > 0.2 * len(was):
        return "the ball does not have the colour it was given in the panel"
    # The copy is a metre to the right of where the view looks, which is 63
    # pixels there, and as wide.
    there = [(x, y) for x, y in inside if (x - x0 - 529) ** 2 + (y - y0 - 304) ** 2 < 20 ** 2]
    second, floor = (sum(ball([screen[y][x:x + 1]], (0, 0, 1, 1))[0] for x, y in there) for screen in (copy, before))
    print(f"where the copy stands, {second} of {len(there)} pixels are the ball's red; {floor} were before")
    if second < 0.7 * len(there) or floor > 0.1 * len(there):
        return "the copy of the ball is not on the floor beside it"
    if any(after[y][x] != wrong[y][x] for x, y in inside):
        return "undone, the picture is not as it was, or it changed when the level no longer cooked"
    return None


def live():
    run = Path(sys.argv[1])
    before, after = ball(png(run / "screen-levelrun.png"), LEVEL), ball(png(run / "screen-levelfollow.png"), LEVEL)
    print(f"the picture's ball: {before} in the level, {after} following the game")
    if min(before[0], after[0]) < 100:
        return "the ball is not in the picture"
    # A metre and a half, in a picture that is two thirds as high as the
    # one a ball was dragged in, or a little less.
    if not 40 < after[1] - before[1] < 110:
        return "the picture does not show the ball where the game has it"
    # Artifex's window has a scene bound too; the game's is the small one.
    window = (0, 0, 480, 270)
    count, rest = ball(png(run / "screen-live.png"), window)
    print(f"the game's ball is {count} pixels, its middle at height {rest}")
    if count < 40:
        return "the game's ball is not on the screen"
    # The first way it goes: near enough, it falls off the edge, and the game
    # puts it back up at its start.
    first = 0
    for path in sorted(run.glob("pushed-live-*.png")):
        try:
            seen, middle = ball(png(path), window)
        except (ValueError, zlib.error, struct.error) as e:
            print(f"{path.name}: {e}")
            continue
        print(f"{path.name}: {seen} pixels at {middle}")
        if seen >= 40 and first == 0 and abs(middle - rest) >= 4:
            first = middle - rest
    if first <= 0:
        return "the ball did not come nearer while the up arrow was held: the game did not take the value"
    return None


if __name__ == "__main__":
    which, judge = {"launch": ("launch", launched), "newgame": ("newgame", new_game), "lamplighter": ("lamplighter", lamplighter), "menu": ("menu", menu), "levels": ("levels", levels), "level": ("level", level), "live": ("live", live)}.get(
        "".join(sys.argv[2:3]), ("screen", main))
    try:
        why = judge()
    except (OSError, ValueError, IndexError, zlib.error, struct.error) as e:
        why = str(e)
    print(f"{which} ok" if why is None else f"{which} FAIL: {why}")
    sys.exit(0 if why is None else 1)
