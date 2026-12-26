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
} f;
layout(set = 0, binding = 1) uniform sampler2D shadow;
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
layout(location = 0) out vec4 colour;
// x: the placement, counted from one so that zero is the environment.
// y: the bits of the distance from the eye.
layout(location = 2) out uvec2 visibility;
// The colour again as it is shown: clamped, sRGB-encoded, opaque.
layout(location = 1) out vec4 shown;
void main() {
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
    if (f.sun_direction.w > 0.0 && cosine > 0.0 && dot(facing, f.sun_direction.xyz) > 0.0) {
        vec4 s = f.shadow_from_rel * vec4(rel + facing * f.shadow_bias.x, 1.0);
        float nearest = textureLod(shadow, s.xy * 0.5 + 0.5, 0.0).r;
        // A map fitted near the eye reaches only so far: over the last of
        // that distance its shadows fade out (z: one over the fade's
        // length, w: where it begins; zeros for a map of everything).
        float faded = clamp((length(rel) - f.shadow_bias.w) * f.shadow_bias.z, 0.0, 1.0);
        float lit_by_sun = s.z - f.shadow_bias.y <= nearest ? 1.0 : faded;
        light += f.sun_irradiance.rgb * cosine * lit_by_sun;
    }
    vec3 reflectance = d.reflectance;
    uint id = d.id;
#ifdef ROWS
    reflectance *= tint;
    id += instance;
#endif
#ifdef SURFACE
    vec4 lit = vec4(surface(Surface(reflectance * textureLod(base, st, 0.0).rgb, n, st, light), o.own), 1.0);
#else
    vec4 lit = vec4(reflectance * textureLod(base, st, 0.0).rgb * light, 1.0);
#endif
    colour = lit;
    visibility = uvec2(id, floatBitsToUint(length(rel)));
    vec3 c = clamp(lit.rgb, 0.0, 1.0);
    vec3 curve = 1.055 * pow(max(c, vec3(1e-6)), vec3(1.0 / 2.4)) - 0.055;
    shown = vec4(mix(12.92 * c, curve, step(vec3(0.0031308), c)), 1.0);
}
