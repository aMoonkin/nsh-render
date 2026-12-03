//! The phase-B proof scene, shared by the software golden test and the
//! wgpu/software parity test so both backends render exactly the same draw
//! list. Not an integration test target: it lives one directory below
//! `tests/` and is included with `#[path]`.

use nsh_render_core::{PhysicalSize, RenderError};
use nsh_render_scene::{Frame, Lines, Material, Mesh, Scene, Shading, View};

pub const SIZE: PhysicalSize = PhysicalSize {
    width: 320,
    height: 200,
};

const IDENTITY: [[f32; 4]; 4] = [
    [1.0, 0.0, 0.0, 0.0],
    [0.0, 1.0, 0.0, 0.0],
    [0.0, 0.0, 1.0, 0.0],
    [0.0, 0.0, 0.0, 1.0],
];

/// A lambert cube standing on a line grid.
pub struct CubeOnGrid {
    cube: Mesh,
    grid: Lines,
}

impl CubeOnGrid {
    /// The scene at its fixed camera, light and geometry.
    pub fn new() -> Self {
        Self {
            cube: cube_mesh(),
            grid: grid_lines(),
        }
    }
}

impl Default for CubeOnGrid {
    fn default() -> Self {
        Self::new()
    }
}

impl Scene for CubeOnGrid {
    fn frame(&mut self, view: &View, frame: &mut Frame) -> Result<(), RenderError> {
        let aspect = view.size.width as f32 / view.size.height.max(1) as f32;
        let eye = [4.14, 3.11, -3.63];
        let target = [0.0, 0.25, 0.0];
        let view_projection = multiply(
            &perspective_rh(45.0_f32.to_radians(), aspect, 0.1, 100.0),
            &look_at_rh(eye, target, [0.0, 1.0, 0.0]),
        );
        frame.clear([0.02, 0.03, 0.05, 1.0]);
        frame.set_camera(view_projection);
        frame.set_light([0.55, 0.85, 0.45], [1.0, 0.96, 0.9, 1.0], 0.22);
        frame.draw(
            &self.cube,
            &Material {
                base_color: [0.84, 0.36, 0.12, 1.0],
                shading: Shading::Lambert,
            },
            IDENTITY,
        );
        frame.draw_lines(&self.grid, [0.22, 0.30, 0.38, 1.0], IDENTITY);
        Ok(())
    }
}

/// The six faces of a cube centred at `(0, 1, 0)` with half-extent 0.9,
/// one normal and one UV per position and two triangles per face.
fn cube_mesh() -> Mesh {
    let faces: [([f32; 3], [f32; 3], [f32; 3]); 6] = [
        ([0.0, 0.0, 1.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]),
        ([0.0, 0.0, -1.0], [-1.0, 0.0, 0.0], [0.0, 1.0, 0.0]),
        ([1.0, 0.0, 0.0], [0.0, 0.0, -1.0], [0.0, 1.0, 0.0]),
        ([-1.0, 0.0, 0.0], [0.0, 0.0, 1.0], [0.0, 1.0, 0.0]),
        ([0.0, 1.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, -1.0]),
        ([0.0, -1.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]),
    ];
    let mut positions = Vec::new();
    let mut normals = Vec::new();
    let mut uvs = Vec::new();
    let mut indices = Vec::new();
    for (normal, tangent, bitangent) in faces {
        let base = positions.len() as u32;
        for (u, v) in [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
            positions.push([
                normal[0] * 0.9 + tangent[0] * (u * 0.9) + bitangent[0] * (v * 0.9),
                1.0 + normal[1] * 0.9 + tangent[1] * (u * 0.9) + bitangent[1] * (v * 0.9),
                normal[2] * 0.9 + tangent[2] * (u * 0.9) + bitangent[2] * (v * 0.9),
            ]);
            normals.push(normal);
            uvs.push([(u + 1.0) * 0.5, (v + 1.0) * 0.5]);
        }
        indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
    }
    Mesh::with_uvs(&positions, &normals, &uvs, &indices)
}

/// A `-10..=10` grid of unit lines on the ground plane.
fn grid_lines() -> Lines {
    let mut positions = Vec::new();
    for i in -10_i32..=10 {
        let at = i as f32;
        positions.push([-10.0, 0.0, at]);
        positions.push([10.0, 0.0, at]);
        positions.push([at, 0.0, -10.0]);
        positions.push([at, 0.0, 10.0]);
    }
    Lines::new(&positions)
}

/// Column-major `a * b`.
fn multiply(a: &[[f32; 4]; 4], b: &[[f32; 4]; 4]) -> [[f32; 4]; 4] {
    let mut out = [[0.0; 4]; 4];
    for column in 0..4 {
        for row in 0..4 {
            out[column][row] = (0..4).map(|k| a[k][row] * b[column][k]).sum::<f32>();
        }
    }
    out
}

/// A right-handed perspective with clip-space `z` in `0..=1`, column-major.
fn perspective_rh(fov_y: f32, aspect: f32, near: f32, far: f32) -> [[f32; 4]; 4] {
    let f = 1.0 / (fov_y * 0.5).tan();
    [
        [f / aspect, 0.0, 0.0, 0.0],
        [0.0, f, 0.0, 0.0],
        [0.0, 0.0, far / (near - far), -1.0],
        [0.0, 0.0, (near * far) / (near - far), 0.0],
    ]
}

/// A right-handed look-at, column-major.
fn look_at_rh(eye: [f32; 3], target: [f32; 3], up: [f32; 3]) -> [[f32; 4]; 4] {
    let forward = normalize(sub(target, eye));
    let side = normalize(cross(forward, up));
    let up = cross(side, forward);
    [
        [side[0], up[0], -forward[0], 0.0],
        [side[1], up[1], -forward[1], 0.0],
        [side[2], up[2], -forward[2], 0.0],
        [-dot(side, eye), -dot(up, eye), dot(forward, eye), 1.0],
    ]
}

fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn normalize(v: [f32; 3]) -> [f32; 3] {
    let length = dot(v, v).sqrt();
    [v[0] / length, v[1] / length, v[2] / length]
}
