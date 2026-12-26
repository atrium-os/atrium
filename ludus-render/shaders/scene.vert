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
// The mesh's normal here, or zeros for a mesh that gives none.
layout(location = 8) in vec3 normal;
layout(location = 0) out vec3 rel;
layout(location = 1) out vec2 st;
// The normal in world space, length one, or zeros.
layout(location = 4) out vec3 lit;
// A normal moved by three rows as a normal is: by the cofactors of their
// turning and scaling part (`fresco_3d::render::moved_normal`).
vec3 moved(vec4 r0, vec4 r1, vec4 r2, vec3 n) {
    vec3 c0 = vec3(r0.x, r1.x, r2.x);
    vec3 c1 = vec3(r0.y, r1.y, r2.y);
    vec3 c2 = vec3(r0.z, r1.z, r2.z);
    return n.x * cross(c1, c2) + n.y * cross(c2, c0) + n.z * cross(c0, c1);
}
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
vec3 turn(uint j, vec3 n) {
    return moved(pose.rows[3u * j], pose.rows[3u * j + 1u], pose.rows[3u * j + 2u], n);
}
#endif
void main() {
    st = uv;
    vec4 p = vec4(position, 1.0);
    vec3 n = normal;
#ifdef ROWS
    n = moved(row0, row1, row2, n);
    p = vec4(dot(row0, p), dot(row1, p), dot(row2, p), 1.0);
    tint = row_tint.rgb;
    instance = uint(gl_InstanceIndex);
#endif
#ifdef SKIN
    n = weight.x * turn(joint.x, n) + weight.y * turn(joint.y, n) + weight.z * turn(joint.z, n)
        + weight.w * turn(joint.w, n);
    p = vec4(weight.x * put(joint.x, p) + weight.y * put(joint.y, p) + weight.z * put(joint.z, p)
        + weight.w * put(joint.w, p), 1.0);
#endif
    rel = vec3(dot(d.rel0, p), dot(d.rel1, p), dot(d.rel2, p));
    n = moved(d.rel0, d.rel1, d.rel2, n);
    float len = length(n);
    // No normal where the rows flatten it to nothing or carry it out of
    // range (`MOVED_NORMAL` in the reference); a length that is not a
    // number fails both tests.
    lit = vec3(0.0);
    if (len > 1e-18 && len < 1e18) {
        lit = n / len;
    }
    gl_Position = d.clip_from_mesh * p;
}
