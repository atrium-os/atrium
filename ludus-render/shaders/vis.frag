#version 450
// Step 1.4 Visibility Buffer fragment shader.
// Writes `(vis_draw_slot | (instance << 16), prim_id)` to MRT0 (`R32G32_UINT`).
#ifdef CUT
layout(set = 1, binding = 0) uniform sampler2D base;
layout(set = 3, binding = 0) uniform Finish {
    vec4 numbers;
    vec4 emissive;
    vec4 sheer;
    vec4 named;
} m;
layout(location = 1) in vec2 v_st;
#endif

layout(location = 0) flat in uvec2 v_vis;
layout(location = 0) out uvec2 out_vis;

void main() {
#ifdef CUT
    if (m.sheer.x * textureLod(base, v_st, 0.0).a < m.sheer.y) {
        discard;
    }
#endif
    out_vis = v_vis;
}
