#version 450
layout(push_constant) uniform Draw {
    mat4 clip_from_mesh;
    vec4 rel0;
    vec4 rel1;
    vec4 rel2;
    vec3 reflectance;
    uint id;
} d;
layout(set = 0, binding = 0) uniform Frame {
    // From eye-relative world space to the sun's shadow map.
    mat4 shadow_from_rel;
    vec4 environment;
    // Towards the sun, length one; w is zero when there is no sun.
    vec4 sun_direction;
    // Already divided by pi.
    vec4 sun_irradiance;
    // x: how far along the normal to step before the lookup, in metres.
    // y: how much nearer the sun a texel may be without casting a shadow.
    vec4 shadow_bias;
#ifndef SURFACE
    // The way the camera looks, length one.
    vec4 forward;
    // x, y: cells of the view across and down for each pixel; z: how
    // many lights the scene has. With none, neither the lights' table
    // nor their cells are read.
    // w: how many further maps of the sun there are, none to two.
    vec4 cells;
    // The sun's maps of what is further from the eye than the first
    // holds, and each one's numbers as `shadow_bias` gives the first's.
    mat4 shadow1_from_rel;
    mat4 shadow2_from_rel;
    vec4 shadow1_bias;
    vec4 shadow2_bias;
#endif
} f;
layout(set = 0, binding = 1) uniform sampler2D shadow;
// A game's own surface stage is not lit by the scene's lights: its
// interface gives it the environment's light and the sun's, and admits
// no loop.
#ifndef SURFACE
// The scene's lights, three rows each: where it is from the eye and its
// range; its power over four pi and the cosine of its cone's inner
// angle; the way a spot points and the cosine of its cone's outer angle
// (a point light's two cosines are under any real one).
// Then the spots that cast shadows, at most four: from eye-relative
// world space to each one's map (its depth the distance along the
// spot's axis); the number of each one's light, or -1; and how wide one
// texel of each map is a metre along the axis.
layout(set = 0, binding = 2) uniform Lamps {
    vec4 rows[768];
    mat4 map_from_rel[4];
    vec4 shadowed;
    vec4 texel;
} lamps;
// The lights of each cell of the view (`fresco_3d::clusters`): a row of
// nine texels a cell, the first's red their count and then four of
// their numbers a texel, each a byte.
layout(set = 0, binding = 3) uniform sampler2D sorted;
// The maps of the spots that cast shadows: depth from each, zero at
// NEAR_A_SPOT along its axis and one at its range.
layout(set = 0, binding = 4) uniform sampler2D map0;
layout(set = 0, binding = 5) uniform sampler2D map1;
layout(set = 0, binding = 6) uniform sampler2D map2;
layout(set = 0, binding = 7) uniform sampler2D map3;
const float NEAR_A_SPOT = 0.05;
layout(set = 0, binding = 8) uniform sampler2D shadow1;
layout(set = 0, binding = 9) uniform sampler2D shadow2;
#endif
// The placement's base colour texture, or white. Level zero only: the
// reference blends the four nearest texels and knows no smaller levels.
layout(set = 1, binding = 0) uniform sampler2D base;
layout(location = 0) in vec3 rel;
layout(location = 1) in vec2 st;
// The mesh's normal in world space at the triangle's corners, blended;
// zeros for a mesh that gives none.
layout(location = 4) in vec3 lit;
#ifdef ROWS
// An instance's tint, and its number among the rows drawn: `d.id` is then
// the placement number of row zero.
layout(location = 2) flat in vec3 tint;
layout(location = 3) flat in uint instance;
#endif
#ifdef SURFACE
// A game's own surface stage (docs/spec/ludus.md §9.20): this file with
// the game's `surface` after it is the stage. What it is given, and
// sixteen numbers of the game's own.
struct Surface {
    // The material's colour times its texture's here.
    vec3 base;
    // The normal the surface is lit by, length one: the mesh's own,
    // blended, on the eye's side of the triangle; the triangle's where
    // the mesh gives none.
    vec3 normal;
    vec2 uv;
    // The light arriving here: the environment's, and the sun's where it
    // reaches. Already divided by pi.
    vec3 light;
};
layout(set = 3, binding = 0) uniform Own {
    vec4 own[4];
} o;
// The colour the surface sends to the eye.
vec3 surface(Surface s, vec4 own[4]);
#endif
#ifdef FINISH
// A finish (docs/spec/ludus.md §9.24): the surface of
// `fresco_3d::shade::Matter`, whose two functions the two below repeat.
// Its four further textures, each white for a finish that names none.
// Green of the first is roughness and blue is metal.
layout(set = 1, binding = 1) uniform sampler2D measures;
// A normal in the surface's own frame: red along growing u, green up the
// image, blue out of the surface.
layout(set = 1, binding = 2) uniform sampler2D bumps;
// Red: how much of the environment's light arrives.
layout(set = 1, binding = 3) uniform sampler2D opening;
layout(set = 1, binding = 4) uniform sampler2D glow;
layout(set = 3, binding = 0) uniform Finish {
    // Metal, roughness, the normal texture's scale, the occlusion's
    // strength.
    vec4 numbers;
    // What the surface sends of itself; w is one with a normal texture.
    vec4 emissive;
    // x: how much of the surface is there, times its base colour
    // texture's alpha; y: a cut-out's cutoff.
    vec4 sheer;
    // One for each texture the finish names: the measures', the
    // occlusion's, the emissive's, the base colour's. One it does not
    // name would read white, so it is not read.
    vec4 named;
} m;
const float PI = 3.14159265358979;
// `Matter::lit`: radiance to `v` for each unit of irradiance from `l`.
vec3 lit_by(vec3 base, float metallic, float roughness, vec3 n, vec3 v, vec3 l) {
    float nl = dot(n, l);
    float nv = dot(n, v);
    if (!(nl > 0.0 && nv > 0.0)) {
        return vec3(0.0);
    }
    vec3 h = v + l;
    float len = length(h);
    if (!(len > 1e-6)) {
        return vec3(0.0);
    }
    h /= len;
    float nh = clamp(dot(n, h), 0.0, 1.0);
    float vh = clamp(dot(v, h), 0.0, 1.0);
    float alpha = clamp(roughness, 0.045, 1.0);
    alpha *= alpha;
    float a2 = alpha * alpha;
    float spread = nh * nh * (a2 - 1.0) + 1.0;
    float facing = a2 / (PI * spread * spread);
    float seen = 0.5 / (nl * sqrt(nv * nv * (1.0 - a2) + a2) + nv * sqrt(nl * nl * (1.0 - a2) + a2));
    float rise = 1.0 - vh;
    rise = rise * rise * rise * rise * rise;
    vec3 head_on = vec3(0.04) + (base - vec3(0.04)) * metallic;
    vec3 scattered = base * (1.0 - metallic);
    vec3 fresnel = head_on + (vec3(1.0) - head_on) * rise;
    return (scattered * (vec3(1.0) - fresnel) / PI + fresnel * facing * seen) * nl;
}
// `Matter::under_sky`: radiance to `v` under an even sky of one.
vec3 under_sky(vec3 base, float metallic, float roughness, vec3 n, vec3 v) {
    float nv = clamp(dot(n, v), 0.0, 1.0);
    float r = clamp(roughness, 0.045, 1.0);
    vec4 q = r * vec4(-1.0, -0.0275, -0.572, 0.022) + vec4(1.0, 0.0425, 1.04, -0.04);
    float a004 = min(q.x * q.x, exp2(-9.28 * nv)) * q.x + q.y;
    float scale = -1.04 * a004 + q.z;
    float bias = a004 + q.w;
    vec3 head_on = vec3(0.04) + (base - vec3(0.04)) * metallic;
    return base * (1.0 - metallic) + head_on * scale + vec3(bias);
}
#endif
#ifndef SURFACE
// What one light sends to this point (`LightParams::reaching` in the
// reference): what a plane facing it receives, and the way to it.
bool lamp(int number, out vec3 arriving, out vec3 to) {
    vec4 placed = lamps.rows[3 * number];
    vec4 power = lamps.rows[3 * number + 1];
    vec4 pointed = lamps.rows[3 * number + 2];
    to = placed.xyz - rel;
    float squared = dot(to, to);
    float far = sqrt(squared);
    arriving = vec3(0.0);
    if (!(far > 0.0 && far < placed.w)) {
        return false;
    }
    to /= far;
    float part = far / placed.w;
    float left = clamp(1.0 - part * part * part * part, 0.0, 1.0);
    float along = -dot(to, pointed.xyz);
    float cone = 1.0;
    if (along <= pointed.w) {
        cone = 0.0;
    } else if (along < power.w) {
        float place = (along - pointed.w) / (power.w - pointed.w);
        cone = place * place;
    }
    arriving = power.rgb * (left * left * cone / squared);
    return true;
}
// Whether the spot of map `which` reaches this point past what its map
// holds: the point, stepped off its surface by a texel and a half of
// the map there, is no further along the spot's axis than the nearest
// thing the map saw that way, give or take as much again.
bool reached(int which, float range, vec3 facing) {
    mat4 m = lamps.map_from_rel[which];
    float wide = (which == 0 ? lamps.texel.x : which == 1 ? lamps.texel.y : which == 2 ? lamps.texel.z : lamps.texel.w);
    float along = (m * vec4(rel, 1.0)).w;
    float step_off = 1.5 * wide * max(along, NEAR_A_SPOT);
    vec4 s = m * vec4(rel + facing * step_off, 1.0);
    if (!(s.w > NEAR_A_SPOT)) {
        return true;
    }
    vec2 at = s.xy / s.w * 0.5 + 0.5;
    if (any(lessThan(at, vec2(0.0))) || any(greaterThan(at, vec2(1.0)))) {
        return true;
    }
    float depth = which == 0 ? textureLod(map0, at, 0.0).r : which == 1 ? textureLod(map1, at, 0.0).r
        : which == 2 ? textureLod(map2, at, 0.0).r : textureLod(map3, at, 0.0).r;
    float nearest = NEAR_A_SPOT * range / (range - depth * (range - NEAR_A_SPOT));
    return s.w - step_off - 0.002 <= nearest;
}
// The same for the light of that number, if it casts shadows.
bool unhidden(int number, vec3 facing) {
    float range = lamps.rows[3 * number].w;
    for (int which = 0; which < 4; ++which) {
        float held = which == 0 ? lamps.shadowed.x : which == 1 ? lamps.shadowed.y : which == 2 ? lamps.shadowed.z : lamps.shadowed.w;
        if (held == float(number)) {
            return reached(which, range, facing);
        }
    }
    return true;
}
// How much of the sun reaches this point by its further maps: the
// second's word, and over the second's last stretch the third's, which
// fades in its turn to the sun's plain light.
float sun_beyond(vec3 facing) {
    if (f.cells.w < 0.5) {
        return 1.0;
    }
    float far = length(rel);
    vec4 s = f.shadow1_from_rel * vec4(rel + facing * f.shadow1_bias.x, 1.0);
    float lit = s.z - f.shadow1_bias.y <= textureLod(shadow1, s.xy * 0.5 + 0.5, 0.0).r ? 1.0 : 0.0;
    float faded = clamp((far - f.shadow1_bias.w) * f.shadow1_bias.z, 0.0, 1.0);
    if (!(faded > 0.0)) {
        return lit;
    }
    float beyond = 1.0;
    if (f.cells.w > 1.5) {
        vec4 t = f.shadow2_from_rel * vec4(rel + facing * f.shadow2_bias.x, 1.0);
        float last = t.z - f.shadow2_bias.y <= textureLod(shadow2, t.xy * 0.5 + 0.5, 0.0).r ? 1.0 : 0.0;
        beyond = mix(last, 1.0, clamp((far - f.shadow2_bias.w) * f.shadow2_bias.z, 0.0, 1.0));
    }
    return mix(lit, beyond, faded);
}
// The light of the lights of this pixel's cell: for a finish what the
// surface sends on of each, for any other surface what arrives over pi.
// Only a light before the side of the triangle the eye sees.
#ifdef FINISH
vec3 lamplight(vec3 n, vec3 facing, vec3 base, float metallic, float roughness, vec3 to_eye) {
#else
vec3 lamplight(vec3 n, vec3 facing) {
#endif
    vec3 sum = vec3(0.0);
    if (!(f.cells.z > 0.0) || (int(f.forward.w) & 2) != 0) {
        return sum;
    }
    float depth = dot(rel, f.forward.xyz);
    float slice = clamp(floor(24.0 * log(max(depth, 1e-6) / 0.1) / log(10000.0)), 0.0, 23.0);
    vec2 tile = min(floor(gl_FragCoord.xy * f.cells.xy), vec2(15.0, 8.0));
    float row = (tile.x + 16.0 * (tile.y + 9.0 * slice) + 0.5) / 3456.0;
    int count = int(textureLod(sorted, vec2(0.5 / 9.0, row), 0.0).r * 255.0 + 0.5);
    for (int group = 0; group < 8; ++group) {
        if (group * 4 >= count) {
            break;
        }
        vec4 four = textureLod(sorted, vec2((float(group) + 1.5) / 9.0, row), 0.0) * 255.0 + 0.5;
        for (int k = 0; k < 4; ++k) {
            if (group * 4 + k >= count) {
                break;
            }
            int number = int(k == 0 ? four.x : k == 1 ? four.y : k == 2 ? four.z : four.w);
            vec3 arriving;
            vec3 to;
            if (lamp(number, arriving, to) && dot(facing, to) > 0.0 && ((int(f.forward.w) & 4) != 0 || unhidden(number, facing))) {
#ifdef FINISH
                sum += lit_by(base, metallic, roughness, n, to_eye, to) * arriving;
#else
                sum += arriving * (max(dot(n, to), 0.0) / 3.14159265358979);
#endif
            }
        }
    }
    return sum;
}
#endif
#ifndef SURFACE
// For a measurement only (`Renderer::probe`): bits that leave a part of
// this stage out, zero in any frame drawn to be looked at.
bool left_out(int bit) {
    return (int(f.forward.w) & bit) != 0;
}
#endif
layout(location = 0) out vec4 colour;
// x: the placement, counted from one so that zero is the environment.
// y: the bits of the distance from the eye.
layout(location = 2) out uvec2 visibility;
// The colour again as it is shown: clamped, sRGB-encoded, opaque.
layout(location = 1) out vec4 shown;
#ifdef FINISH
// A finish's texture read at the level its footprint asks for: the
// base-two logarithm of the longer of the two changes of the coordinates
// to the next pixel, counted in the image's texels; the image itself
// where that is under one texel or no number (`Levels::level` in the
// reference). The level named is a number from 0 to 12, whatever the
// changes are (no image is longer than 4,096 texels), and the sampler
// holds it to the levels the image has.
vec4 levelled(sampler2D image, vec2 st, vec2 sx, vec2 sy) {
    vec2 size = vec2(textureSize(image, 0));
    float texels = max(length(sx * size), length(sy * size));
    float level = 0.0;
    if (texels > 1.0) {
        level = log2(min(texels, 4096.0));
    }
    return textureLod(image, st, clamp(level, 0.0, 12.0));
}

#endif
void main() {
#ifndef SURFACE
    if (left_out(64)) {
        colour = vec4(d.reflectance, 1.0);
        visibility = uvec2(d.id, 0u);
        shown = vec4(d.reflectance, 1.0);
        return;
    }
#endif
    // The triangle's own normal, turned to face the eye: surfaces have two
    // sides.
    vec3 facing = normalize(cross(dFdx(rel), dFdy(rel)));
    if (dot(facing, rel) > 0.0) {
        facing = -facing;
    }
    // What the surface is lit by: the mesh's normal on that side, or the
    // triangle's own for a mesh without (`lit_normal` in the reference).
    float len = length(lit);
    vec3 n = facing;
    if (len > 0.5 && len < 2.0) {
        n = lit / len;
        if (dot(n, facing) < 0.0) {
            n = -n;
        }
    }
    vec3 light = f.environment.rgb;
    float cosine = dot(n, f.sun_direction.xyz);
#ifdef FINISH
    // How much of the sun's light arrives here; the finish's own normal
    // says below how much of it is sent on.
    float sunlit = 0.0;
    if (f.sun_direction.w > 0.0 && dot(facing, f.sun_direction.xyz) > 0.0) {
#else
    if (f.sun_direction.w > 0.0 && cosine > 0.0 && dot(facing, f.sun_direction.xyz) > 0.0) {
#endif
        vec4 s = f.shadow_from_rel * vec4(rel + facing * f.shadow_bias.x, 1.0);
        float nearest = 1.0;
#ifndef SURFACE
        if (!left_out(1))
#endif
        {
            nearest = textureLod(shadow, s.xy * 0.5 + 0.5, 0.0).r;
        }
        // A map fitted near the eye reaches only so far: over the last of
        // that distance its shadows fade out (z: one over the fade's
        // length, w: where it begins; zeros for a map of everything).
        float faded = clamp((length(rel) - f.shadow_bias.w) * f.shadow_bias.z, 0.0, 1.0);
        // Where the first map fades, the next takes over, and the last
        // of them fades to the sun's plain light. A game's own stage
        // reads the first alone.
        float beyond = 1.0;
#ifndef SURFACE
        if (faded > 0.0 && !left_out(1)) {
            beyond = sun_beyond(facing);
        }
#endif
        float lit_by_sun = mix(s.z - f.shadow_bias.y <= nearest ? 1.0 : 0.0, beyond, faded);
#ifdef FINISH
        sunlit = lit_by_sun;
#else
        light += f.sun_irradiance.rgb * cosine * lit_by_sun;
#endif
    }
#if !defined(FINISH) && !defined(SURFACE)
    light += lamplight(n, facing);
#endif
    vec3 reflectance = d.reflectance;
    uint id = d.id;
#ifdef ROWS
    reflectance *= tint;
    id += instance;
#endif
#ifdef FINISH
#ifdef BARE
    // A finish that names no texture: every texture would read white,
    // so none is read and no level is worked out.
    vec3 colour_here = reflectance;
    float metallic = m.numbers.x;
    float roughness = m.numbers.y;
    float open = 1.0;
    vec3 glowing = m.emissive.rgb;
    float there = m.sheer.x;
#else
    // How the coordinates change to the next pixel across and down.
    vec2 sx = dFdx(st);
    vec2 sy = dFdy(st);
#ifdef CUT
    // A cut-out surface is absent where its alpha, read from the image
    // alone, is under its cutoff (`opacity` in the reference): the same
    // test its shadow is cut by.
    if (m.sheer.x * textureLod(base, st, 0.0).a < m.sheer.y) {
        discard;
    }
#endif
    vec4 based = vec4(1.0);
    if (m.named.w > 0.0 && !left_out(16)) {
        based = levelled(base, st, sx, sy);
    }
    vec3 colour_here = reflectance * based.rgb;
    float there = m.sheer.x * based.a;
    vec4 measured = vec4(1.0);
    if (m.named.x > 0.0 && !left_out(16)) {
        measured = levelled(measures, st, sx, sy);
    }
    float metallic = m.numbers.x * measured.b;
    float roughness = m.numbers.y * measured.g;
    if (m.emissive.w > 0.0 && !left_out(16)) {
        // The triangle's directions of growing u and growing v, from how
        // position and coordinates change across the screen: the pair
        // that explains both changes (`mapped_normal` in the reference).
        vec3 px = dFdx(rel);
        vec3 py = dFdy(rel);
        float det = sx.x * sy.y - sy.x * sx.y;
        vec3 along = (px * sy.y - py * sx.y) / det;
        vec3 down = (py * sx.x - px * sy.x) / det;
        // A texture stretched to a line across the triangle has no frame
        // (`TEXTURE_FRAME` in the reference).
        float la = length(along);
        float ld = length(down);
        bool framed = la > 1e-18 && la < 1e18 && ld > 1e-18 && ld < 1e18 && min(la, ld) > 1e-2 * max(la, ld)
            && length(cross(along, down)) > 1e-2 * la * ld;
        vec3 t = along - n * dot(n, along);
        float tl = length(t);
        if (framed && tl > 1e-18 && tl < 1e18) {
            t /= tl;
            vec3 b = cross(n, t);
            if (dot(b, down) > 0.0) {
                b = -b;
            }
            vec3 bump = levelled(bumps, st, sx, sy).xyz * 2.0 - 1.0;
            vec3 turned = t * (bump.x * m.numbers.z) + b * (bump.y * m.numbers.z) + n * bump.z;
            float turned_len = length(turned);
            if (turned_len > 1e-6 && turned_len < 1e6) {
                n = turned / turned_len;
            }
        }
    }
    float open = 1.0;
    if (m.named.y > 0.0 && !left_out(16)) {
        open = 1.0 + m.numbers.w * (levelled(opening, st, sx, sy).r - 1.0);
    }
    vec3 glowing = m.emissive.rgb;
    if (m.named.z > 0.0 && !left_out(16)) {
        glowing *= levelled(glow, st, sx, sy).rgb;
    }
#endif
    vec3 to_eye = -normalize(rel);
    vec3 sent;
    if (left_out(8)) {
        sent = colour_here * (f.environment.rgb * open + f.sun_irradiance.rgb * (max(dot(n, f.sun_direction.xyz), 0.0) * sunlit));
    } else {
        sent = under_sky(colour_here, metallic, roughness, n, to_eye) * f.environment.rgb * open;
        // The frame's sun is already divided by pi, for the plain surface.
        sent += lit_by(colour_here, metallic, roughness, n, to_eye, f.sun_direction.xyz) * f.sun_irradiance.rgb * (PI * sunlit);
        sent += lamplight(n, facing, colour_here, metallic, roughness, to_eye);
    }
    sent += glowing;
#ifdef SHEER
    // A blended surface: its colour times how much of it is there, for
    // a pipeline that adds what is behind it times the rest.
    vec4 lit = vec4(sent * there, there);
#else
    vec4 lit = vec4(sent, 1.0);
#endif
#elif defined(SURFACE)
    vec4 lit = vec4(surface(Surface(reflectance * textureLod(base, st, 0.0).rgb, n, st, light), o.own), 1.0);
#else
    vec4 lit = vec4(reflectance * textureLod(base, st, 0.0).rgb * light, 1.0);
#endif
    colour = lit;
    visibility = uvec2(id, floatBitsToUint(length(rel)));
    vec3 c = clamp(lit.rgb, 0.0, 1.0);
    vec3 curve = 1.055 * pow(max(c, vec3(1e-6)), vec3(1.0 / 2.4)) - 0.055;
    shown = vec4(mix(12.92 * c, curve, step(vec3(0.0031308), c)), 1.0);
#ifndef SURFACE
    if (left_out(32)) {
        shown = vec4(c, 1.0);
    }
#endif
}
