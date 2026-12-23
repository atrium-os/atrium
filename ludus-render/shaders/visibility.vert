#version 450
// One placement of one mesh. `clip_from_mesh` carries the camera; the `rel`
// rows map a mesh position to world space relative to the eye, so the
// fragment stage can report the distance a primary ray would have travelled.
layout(push_constant) uniform Draw {
    mat4 clip_from_mesh;
    vec4 rel0;
    vec4 rel1;
    vec4 rel2;
    vec3 colour;
    uint id;
} d;
layout(location = 0) in vec3 position;
layout(location = 0) out vec3 rel;
void main() {
    vec4 p = vec4(position, 1.0);
    rel = vec3(dot(d.rel0, p), dot(d.rel1, p), dot(d.rel2, p));
    gl_Position = d.clip_from_mesh * p;
}
