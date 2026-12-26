#version 450
// Depth from the sun: the same vertices under the sun's projection.
layout(push_constant) uniform Draw {
    mat4 clip_from_mesh;
#ifdef CUT
    // x: how much of a cut-out's surface is there; y: its cutoff.
    vec4 sheer;
#endif
} d;
layout(location = 0) in vec3 position;
#ifdef CUT
layout(location = 1) in vec2 uv;
layout(location = 0) out vec2 st;
#endif
#ifdef ROWS
layout(location = 2) in vec4 row0;
layout(location = 3) in vec4 row1;
layout(location = 4) in vec4 row2;
#endif
#ifdef SKIN
// A skinned vertex: up to four joints move it, by weights that sum to one.
// Three rows a joint take a mesh position to where that joint puts it.
layout(location = 6) in uvec4 joint;
layout(location = 7) in vec4 weight;
layout(set = 2, binding = 0) uniform Pose {
    vec4 rows[768];
} pose;
vec3 put(uint j, vec4 p) {
    return vec3(dot(pose.rows[3u * j], p), dot(pose.rows[3u * j + 1u], p), dot(pose.rows[3u * j + 2u], p));
}
#endif
void main() {
    vec4 p = vec4(position, 1.0);
#ifdef ROWS
    p = vec4(dot(row0, p), dot(row1, p), dot(row2, p), 1.0);
#endif
#ifdef SKIN
    p = vec4(weight.x * put(joint.x, p) + weight.y * put(joint.y, p) + weight.z * put(joint.z, p)
        + weight.w * put(joint.w, p), 1.0);
#endif
    gl_Position = d.clip_from_mesh * p;
#ifdef CUT
    st = uv;
#endif
}
