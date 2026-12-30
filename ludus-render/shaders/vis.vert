#version 450
// Step 1.4 Visibility Buffer vertex shader (vertex-pulling over SSBOs).
//
// Drawn non-indexed (`vertex_count = 3 * num_tris`, `instance_count = N`) so
// every triangle's three vertices compute the exact same `prim_id =
// gl_VertexIndex / 3`, passing `(draw_slot_1based | (instance << 16), prim_id)`
// as a flat `uvec2` to `vis.frag` without requiring hardware `gl_PrimitiveID`.
layout(push_constant) uniform VisDraw {
    mat4 clip_from_mesh;
    uint vis_draw_slot;
    uint stride_floats;
    uint max_verts;
    uint max_rows;
} d;

layout(set = 2, binding = 0) readonly buffer Indices {
    uint data[];
} ib;

layout(set = 2, binding = 1) readonly buffer Vertices {
    float data[];
} vb;

#ifdef ROWS
// 52-byte instance rows (`ROW_BYTES = 52 = 13 floats`): row0, row1, row2, packed_tint.
layout(set = 2, binding = 2) readonly buffer Rows {
    float data[];
} rows;
#endif

layout(location = 0) flat out uvec2 v_vis;
#ifdef CUT
layout(location = 1) out vec2 v_st;
#endif

void main() {
    uint idx = ib.data[uint(gl_VertexIndex)];
    uint bad = uint(d.max_verts == 0u) | uint(idx >= d.max_verts);
#ifdef ROWS
    uint inst_idx = uint(gl_InstanceIndex);
    bad |= uint(d.max_rows == 0u) | uint(inst_idx >= d.max_rows);
#endif
    if (bad != 0u) {
        v_vis = uvec2(0u, 0u);
#ifdef CUT
        v_st = vec2(0.0);
#endif
        gl_Position = vec4(0.0, 0.0, 0.0, 0.0);
        return;
    }
    uint base = idx * d.stride_floats;
    vec4 p = vec4(vb.data[base], vb.data[base + 1u], vb.data[base + 2u], 1.0);
#ifdef CUT
    v_st = vec2(vb.data[base + 3u], vb.data[base + 4u]);
#endif
#ifdef ROWS
    uint rbase = inst_idx * 13u;
    vec4 r0 = vec4(rows.data[rbase + 0u], rows.data[rbase + 1u], rows.data[rbase + 2u], rows.data[rbase + 3u]);
    vec4 r1 = vec4(rows.data[rbase + 4u], rows.data[rbase + 5u], rows.data[rbase + 6u], rows.data[rbase + 7u]);
    vec4 r2 = vec4(rows.data[rbase + 8u], rows.data[rbase + 9u], rows.data[rbase + 10u], rows.data[rbase + 11u]);
    p = vec4(dot(r0, p), dot(r1, p), dot(r2, p), 1.0);
#endif
    uint prim_id = uint(gl_VertexIndex) / 3u;
    uint packed_draw = (d.vis_draw_slot & 0xFFFFu) | (uint(gl_InstanceIndex) << 16u);
    v_vis = uvec2(packed_draw, prim_id);
    gl_Position = d.clip_from_mesh * p;
}
