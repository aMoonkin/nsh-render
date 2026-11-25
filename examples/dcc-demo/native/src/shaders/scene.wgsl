struct Camera {
    view_proj: mat4x4f,
    eye: vec4f,
    params: vec4f,
};
@group(0) @binding(0) var<uniform> camera: Camera;

struct VertexInput {
    @location(0) position: vec3f,
    @location(1) normal: vec3f,
    @location(2) color: vec4f,
};
struct VertexOutput {
    @builtin(position) position: vec4f,
    @location(0) world_position: vec3f,
    @location(1) normal: vec3f,
    @location(2) color: vec4f,
};

@vertex
fn vertex(input: VertexInput) -> VertexOutput {
    var out: VertexOutput;
    out.position = camera.view_proj * vec4f(input.position, 1.0);
    out.world_position = input.position;
    out.normal = normalize(input.normal);
    out.color = input.color;
    return out;
}

@fragment
fn fragment(input: VertexOutput) -> @location(0) vec4f {
    let light = normalize(vec3f(0.55, 0.85, 0.45));
    let diffuse = max(dot(normalize(input.normal), light), 0.0);
    let view = normalize(camera.eye.xyz - input.world_position);
    let half_vector = normalize(light + view);
    let specular = pow(max(dot(normalize(input.normal), half_vector), 0.0), 48.0);
    let lit = input.color.rgb * (0.22 + 0.72 * diffuse) + vec3f(specular * 0.22);
    let normal_color = normalize(input.normal) * 0.5 + vec3f(0.5);
    let shaded = mix(lit, normal_color, camera.params.x);
    return vec4f(shaded, input.color.a);
}

@fragment
fn fragment_id(input: VertexOutput) -> @location(0) u32 {
    // The document id of the demo's one selectable object, the cube. When a
    // second Piece arrives, replace this constant with a per-object id
    // lookup from a Piece table.
    return 1u;
}
