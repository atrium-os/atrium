// The physical pass fills the prefix and the first width*height pixels.
layout(std430, set=0, binding=0) buffer PhysicalFrame {
    uvec4 counts;
    vec4 view[4];
    vec4 environment; // w is the retained operation's gain.
    vec4 geometry[512];
    vec4 pixels[];    // source/output plane followed by the intermediate.
};
