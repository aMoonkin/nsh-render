// The neutral scene vocabulary's shader: one vertex path for meshes, one
// for lines, and one fragment entry per shading mode.
//
// Math is column-major and the clip-space z convention matches the
// vocabulary's (0 at the near plane, 1 at the far plane).
//
// Every draw's model matrix, colour and id live in one read-only storage
// array. A draw call selects its records with `first_instance`, and
// `instance_index` is the absolute slot in that array, so a frame's
// consecutive draws of one mesh become a single instanced draw.

struct Globals {
    view_proj: mat4x4f,
    // xyz: the direction toward the light; w: the ambient fraction.
    light_dir: vec4f,
    light_color: vec4f,
};

struct PerDraw {
    model: mat4x4f,
    // The material's base color, or a line set's color, in straight RGBA.
    color: vec4f,
    // x: the draw's id + 1 in the id pass (0 means "not pickable"); yzw:
    // padding so the struct keeps a 16-byte alignment.
    id: vec4u,
};

@group(0) @binding(0) var<uniform> globals: Globals;
@group(1) @binding(0) var<storage, read> draws: array<PerDraw>;

struct VertexInput {
    @location(0) position: vec3f,
    @location(1) normal: vec3f,
    @location(2) uv: vec2f,
};

struct VertexOutput {
    // `@invariant` makes the id pass's `Equal` depth test see exactly the
    // depth the colour pass wrote, as Metal (and other drivers) require.
    @invariant @builtin(position) position: vec4f,
    @location(0) normal: vec3f,
    @location(1) color: vec4f,
    @location(2) @interpolate(flat) id: u32,
    @location(3) uv: vec2f,
};

@vertex
fn vertex(
    input: VertexInput,
    @builtin(instance_index) instance: u32,
) -> VertexOutput {
    let draw = draws[instance];
    var out: VertexOutput;
    let world = draw.model * vec4f(input.position, 1.0);
    out.position = globals.view_proj * world;
    out.normal = (draw.model * vec4f(input.normal, 0.0)).xyz;
    out.color = draw.color;
    out.id = draw.id.x;
    out.uv = input.uv;
    return out;
}

struct LineInput {
    @location(0) position: vec3f,
};

@vertex
fn vertex_line(
    input: LineInput,
    @builtin(instance_index) instance: u32,
) -> VertexOutput {
    let draw = draws[instance];
    var out: VertexOutput;
    out.position = globals.view_proj * draw.model * vec4f(input.position, 1.0);
    out.normal = vec3f(0.0);
    out.color = draw.color;
    out.id = draw.id.x;
    out.uv = vec2f(0.0);
    return out;
}

@fragment
fn fragment_flat(input: VertexOutput) -> @location(0) vec4f {
    return vec4f(input.color.rgb * input.color.a, input.color.a);
}

// The id pass writes the draw's id + 1 into an R32Uint target after the
// colour pass has decided which surface wins each texel; zero is "nothing
// was drawn here".
@fragment
fn fragment_id(input: VertexOutput) -> @location(0) u32 {
    return input.id;
}

// The auxiliary pick passes run at one sample against the colour pass's
// resolved depth, so exactly the surface the colour pass kept writes a
// value. Each writes one channel of the pick vocabulary.
@fragment
fn fragment_normal(input: VertexOutput) -> @location(0) vec4f {
    return vec4f(normalize(input.normal) * 0.5 + vec3f(0.5), 1.0);
}

@fragment
fn fragment_uv(input: VertexOutput) -> @location(0) vec4f {
    return vec4f(input.uv, 0.0, 0.0);
}

@fragment
fn fragment_depth(input: VertexOutput) -> @location(0) vec4f {
    return vec4f(input.position.z, 0.0, 0.0, 0.0);
}

@fragment
fn fragment_lambert(input: VertexOutput) -> @location(0) vec4f {
    let normal = normalize(input.normal);
    let direction = normalize(globals.light_dir.xyz);
    let diffuse = max(dot(normal, direction), 0.0);
    let ambient = clamp(globals.light_dir.w, 0.0, 1.0);
    let lit = clamp(
        input.color.rgb
            * (ambient + max(globals.light_color.rgb, vec3f(0.0)) * diffuse),
        vec3f(0.0),
        vec3f(1.0),
    );
    return vec4f(lit * input.color.a, input.color.a);
}
