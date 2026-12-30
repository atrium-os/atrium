#version 450
// A function that returns a struct: "front end: Malformed(type id N not found)".
layout(location = 0) in vec3 c;
layout(location = 0) out vec4 o;
struct Pair { vec3 a; float b; };
Pair made(vec3 x) { return Pair(x * 2.0, x.y); }
void main() { Pair p = made(c); o = vec4(p.a, p.b); }
