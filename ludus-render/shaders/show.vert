#version 450
// The show pass's one triangle, which covers the screen: its positions are
// already the screen's, and its texture coordinates the colour target's.
layout(location = 0) in vec3 position;
layout(location = 1) in vec2 uv;
layout(location = 0) out vec2 st;
void main() {
    st = uv;
    gl_Position = vec4(position, 1.0);
}
