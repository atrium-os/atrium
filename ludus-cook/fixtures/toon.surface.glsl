// A toon ramp: the arriving light in steps. own[0].x is how many steps
// there are between dark and a light of own[0].y; own[1].rgb tints the
// darkest step.
vec3 surface(Surface s, vec4 own[4]) {
    float brightness = dot(s.light, vec3(0.2126, 0.7152, 0.0722));
    float steps = max(own[0].x, 1.0);
    float level = min(floor(brightness / own[0].y * steps), steps) / steps;
    return s.base * mix(own[1].rgb, vec3(own[0].y), level);
}
