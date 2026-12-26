#version 450
// Depth from the sun: the same vertices under the sun's projection.
layout(push_constant) uniform Draw {
    mat4 clip_from_mesh;
} d;
layout(location = 0) in vec3 position;
#ifdef ROWS
layout(location = 2) in vec4 row0;
layout(location = 3) in vec4 row1;
layout(location = 4) in vec4 row2;
#endif
void main() {
    vec4 p = vec4(position, 1.0);
#ifdef ROWS
    p = vec4(dot(row0, p), dot(row1, p), dot(row2, p), 1.0);
#endif
    gl_Position = d.clip_from_mesh * p;
}
