#version 450
layout(push_constant) uniform Draw {
    mat4 clip_from_mesh;
    vec4 rel0;
    vec4 rel1;
    vec4 rel2;
    vec3 colour;
    uint id;
} d;
layout(location = 0) in vec3 rel;
layout(location = 0) out vec4 colour;
// x: the placement, counted from one so that zero is the environment.
// y: the bits of the distance from the eye.
layout(location = 1) out uvec2 visibility;
void main() {
    colour = vec4(d.colour, 1.0);
    visibility = uvec2(d.id, floatBitsToUint(length(rel)));
}
