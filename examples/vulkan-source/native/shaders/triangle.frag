// The committed triangle.frag.spv comes from this file:
//   glslangValidator --target-env vulkan1.2 -V triangle.frag -o triangle.frag.spv
#version 450
layout(location = 0) in vec3 v_color;
layout(location = 0) out vec4 out_color;
void main() {
    out_color = vec4(v_color, 1.0);
}
