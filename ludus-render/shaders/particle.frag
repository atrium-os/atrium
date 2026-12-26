#version 450
// A particle's colour: its tint times its texture, multiplied by how much
// of it there is, which is also its alpha. The pipeline blends it into the
// colour and keeps the other two targets as they are.
layout(set = 1, binding = 0) uniform sampler2D base;
layout(location = 0) in vec2 st;
layout(location = 1) flat in vec4 tint;
layout(location = 0) out vec4 colour;
layout(location = 1) out vec4 shown;
layout(location = 2) out uvec2 visibility;
void main() {
    vec4 texel = textureLod(base, st, 0.0);
    float amount = tint.a * texel.a;
    colour = vec4(tint.rgb * texel.rgb * amount, amount);
    shown = vec4(0.0);
    visibility = uvec2(0u);
}
