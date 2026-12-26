#version 450
// One particle of an emitter: a quad whose row places it, facing the eye,
// in the space `clip_from_rows` takes to the screen. The row's tint is the
// particle's colour and how much of it there is.
layout(push_constant) uniform Draw {
    mat4 clip_from_rows;
    // x: one for particles that fade towards their edge, zero for squares.
    vec4 shape;
} d;
layout(location = 0) in vec3 position;
layout(location = 1) in vec2 uv;
layout(location = 2) in vec4 row0;
layout(location = 3) in vec4 row1;
layout(location = 4) in vec4 row2;
layout(location = 5) in vec4 row_tint;
layout(location = 0) out vec2 st;
layout(location = 1) flat out vec4 tint;
void main() {
    st = uv;
    tint = row_tint;
    vec4 p = vec4(position, 1.0);
    gl_Position = d.clip_from_rows * vec4(dot(row0, p), dot(row1, p), dot(row2, p), 1.0);
}
