#version 450
// One placement of one mesh. `clip_from_mesh` carries the camera; the `rel`
// rows map a mesh position to world space relative to the eye, which is the
// space the fragment stage lights in.
layout(push_constant) uniform Draw {
    mat4 clip_from_mesh;
    vec4 rel0;
    vec4 rel1;
    vec4 rel2;
    vec3 reflectance;
    uint id;
} d;
layout(location = 0) in vec3 position;
layout(location = 1) in vec2 uv;
layout(location = 0) out vec3 rel;
layout(location = 1) out vec2 st;
#ifdef ROWS
// One instance of a batch: its rows place the mesh in the batch's space,
// which the draw's constants then treat as they treat a mesh's.
layout(location = 2) in vec4 row0;
layout(location = 3) in vec4 row1;
layout(location = 4) in vec4 row2;
layout(location = 5) in vec4 row_tint;
layout(location = 2) flat out vec3 tint;
layout(location = 3) flat out uint instance;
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
    st = uv;
    vec4 p = vec4(position, 1.0);
#ifdef ROWS
    p = vec4(dot(row0, p), dot(row1, p), dot(row2, p), 1.0);
    tint = row_tint.rgb;
    instance = uint(gl_InstanceIndex);
#endif
#ifdef SKIN
    p = vec4(weight.x * put(joint.x, p) + weight.y * put(joint.y, p) + weight.z * put(joint.z, p)
        + weight.w * put(joint.w, p), 1.0);
#endif
    rel = vec3(dot(d.rel0, p), dot(d.rel1, p), dot(d.rel2, p));
    gl_Position = d.clip_from_mesh * p;
}
