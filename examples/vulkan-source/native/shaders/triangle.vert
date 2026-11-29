// The committed triangle.vert.spv comes from this file:
//   glslangValidator --target-env vulkan1.2 -V triangle.vert -o triangle.vert.spv
#version 450
layout(push_constant) uniform Push {
    float angle;
} push;
layout(location = 0) in vec2 position;
layout(location = 1) in vec3 color;
layout(location = 0) out vec3 v_color;
void main() {
    float c = cos(push.angle);
    float s = sin(push.angle);
    vec2 p = vec2(c * position.x - s * position.y, s * position.x + c * position.y);
    gl_Position = vec4(p, 0.0, 1.0);
    v_color = color;
}
