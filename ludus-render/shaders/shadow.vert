#version 450
// Depth from the sun: the same vertices under the sun's projection, which
// has no perspective (w is one).
layout(push_constant) uniform Draw {
    mat4 clip_from_mesh;
} d;
layout(location = 0) in vec3 position;
void main() {
    gl_Position = d.clip_from_mesh * vec4(position, 1.0);
    // What is nearer the sun than the map's window still shadows what is in
    // it: drawn at the window's near end rather than clipped away.
    gl_Position.z = max(gl_Position.z, 0.0);
}
