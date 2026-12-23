#version 450
// Depth from the sun: the same vertices under the sun's projection.
layout(push_constant) uniform Draw {
    mat4 clip_from_mesh;
} d;
layout(location = 0) in vec3 position;
void main() {
    gl_Position = d.clip_from_mesh * vec4(position, 1.0);
}
