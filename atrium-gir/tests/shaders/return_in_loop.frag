#version 450
// The GIR builder refused this before loops could have several exits
// ("block BlockId(9) reached on two structured paths"). The construct is a return from inside a
// loop in a function that is called; scene.frag's `unhidden` has it.
//   glslangValidator -V --target-env vulkan1.0 -o return-in-loop.frag.spv return-in-loop.frag
layout(location = 0) in vec4 a;
layout(location = 0) out vec4 o;
float f(float x) {
    for (int i = 0; i < 4; ++i) {
        if (a[i] > x) {
            return a[i] * 2.0;
        }
    }
    return 1.0;
}
void main() {
    o = vec4(f(a.x));
}
