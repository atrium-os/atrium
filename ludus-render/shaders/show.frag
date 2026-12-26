#version 450
// The finished colour as it is shown: clamped, sRGB-encoded, opaque. The
// same encoding as the scene's fragment stage writes for a frame that
// nothing was blended into.
layout(set = 1, binding = 0) uniform sampler2D finished;
layout(location = 0) in vec2 st;
layout(location = 0) out vec4 shown;
void main() {
    vec3 c = clamp(textureLod(finished, st, 0.0).rgb, 0.0, 1.0);
    vec3 curve = 1.055 * pow(max(c, vec3(1e-6)), vec3(1.0 / 2.4)) - 0.055;
    shown = vec4(mix(12.92 * c, curve, step(vec3(0.0031308), c)), 1.0);
}
