//! The backend-neutral draw vocabulary: what one frame draws, never how.
//!
//! A [`Scene`] is what a render runtime asks the application for: ordered
//! [`SceneUpdate`]s and, once per frame, a description of what to draw. A
//! [`Frame`] is a draw list — triangle meshes with flat or lambert
//! materials, and line segments — plus the clear color, camera and light
//! they share. Nothing here names a rendering API or describes a resource:
//! clipping, rasterisation and shading belong to the backends and may
//! differ between them, while the draw list stays the same.
//!
//! Math crosses the seam as plain arrays in column-major order: a model or
//! view-projection matrix `m` transforms a column vector `m * [x, y, z, 1]`
//! — the layout glam's `to_cols_array_2d` and a shader's `mat4x4` literal
//! both use.

use std::sync::Arc;

use crate::{PhysicalSize, RenderError, SceneUpdate};

/// What a render runtime asks the application for.
///
/// One scene instance runs on one view's render worker. It owns the CPU
/// state; the backend calls [`Self::update`] for ordered business updates
/// and [`Self::frame`] once per frame it decides to draw.
pub trait Scene: 'static {
    /// Applies one ordered business update before the next frame.
    fn update(&mut self, update: SceneUpdate) -> Result<(), RenderError> {
        let _ = update;
        Ok(())
    }

    /// Describes one frame on the view's render thread.
    ///
    /// `frame` arrives empty; every call appends its draws and sets the
    /// clear color, camera and light it needs. Returning an error keeps the
    /// worker alive: the error is reported to the application and the next
    /// frame asks again.
    fn frame(&mut self, view: &View, frame: &mut Frame) -> Result<(), RenderError>;
}

/// The view a frame is drawn for.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct View {
    /// The physical target extent.
    pub size: PhysicalSize,
    /// How many physical texels one logical input point covers.
    pub scale: f32,
}

impl View {
    /// Describes a view of `size` at `scale`.
    pub fn new(size: PhysicalSize, scale: f32) -> Self {
        Self { size, scale }
    }
}

/// A triangle mesh: positions, optional normals and indices.
///
/// Cloning a mesh shares its storage, so a scene can keep one mesh and draw
/// it many times without copying the geometry into every frame.
#[derive(Debug, Clone)]
pub struct Mesh {
    data: Arc<MeshData>,
}

#[derive(Debug)]
struct MeshData {
    positions: Vec<[f32; 3]>,
    normals: Vec<[f32; 3]>,
    indices: Vec<u32>,
}

impl Mesh {
    /// Creates a mesh from positions, normals and triangle indices.
    ///
    /// `normals` is either empty — the backends then shade with each
    /// triangle's geometric normal — or one normal per position. `indices`
    /// indexes `positions` in groups of three; a group with an out-of-range
    /// index is ignored rather than panicking. The debug build asserts the
    /// normals-per-position rule.
    pub fn new(positions: &[[f32; 3]], normals: &[[f32; 3]], indices: &[u32]) -> Self {
        debug_assert!(
            normals.is_empty() || normals.len() == positions.len(),
            "a mesh has either no normals or one per position"
        );
        Self {
            data: Arc::new(MeshData {
                positions: positions.to_vec(),
                normals: normals.to_vec(),
                indices: indices.to_vec(),
            }),
        }
    }

    /// The vertex positions.
    pub fn positions(&self) -> &[[f32; 3]] {
        &self.data.positions
    }

    /// One normal per position, or empty when the mesh has none.
    pub fn normals(&self) -> &[[f32; 3]] {
        &self.data.normals
    }

    /// Triangle indices into [`Self::positions`], three per triangle.
    pub fn indices(&self) -> &[u32] {
        &self.data.indices
    }
}

/// A mesh's surface description.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Material {
    /// The straight (not premultiplied) RGBA base color.
    pub base_color: [f32; 4],
    /// How the base color becomes pixels.
    pub shading: Shading,
}

/// How a material's base color is shaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shading {
    /// The base color, unlit.
    Flat,
    /// The base color lit by the frame's directional light.
    Lambert,
}

/// The directional light [`Shading::Lambert`] uses.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Light {
    /// The direction toward the light, in world space. The backends
    /// normalize it; a zero vector contributes no direct light.
    pub direction: [f32; 3],
    /// The light's color; the alpha channel is ignored.
    pub color: [f32; 4],
    /// The fraction of the base color present without direct light.
    pub ambient: f32,
}

impl Default for Light {
    fn default() -> Self {
        Self {
            direction: [0.0, 1.0, 0.0],
            color: [1.0, 1.0, 1.0, 1.0],
            ambient: 0.0,
        }
    }
}

/// Line segments, as position pairs: `positions[0]`–`positions[1]`,
/// `positions[2]`–`positions[3]`, and so on. An odd trailing position is
/// ignored.
#[derive(Debug, Clone, PartialEq)]
pub struct Lines {
    /// The segment endpoints, two consecutive positions per segment.
    pub positions: Vec<[f32; 3]>,
}

impl Lines {
    /// Creates line segments from position pairs.
    pub fn new(positions: &[[f32; 3]]) -> Self {
        Self {
            positions: positions.to_vec(),
        }
    }
}

/// One entry of a [`Frame`]'s draw list.
#[derive(Debug, Clone)]
pub enum Draw {
    /// A triangle mesh with a material.
    Mesh {
        /// The geometry.
        mesh: Mesh,
        /// The surface description.
        material: Material,
        /// The mesh's model matrix, column-major.
        model: [[f32; 4]; 4],
    },
    /// Line segments with one color.
    Lines {
        /// The segments, as position pairs.
        lines: Lines,
        /// The straight (not premultiplied) RGBA color.
        color: [f32; 4],
        /// The segments' model matrix, column-major.
        model: [[f32; 4]; 4],
    },
}

/// The draw list one frame describes.
///
/// A backend hands the scene an empty frame, then reads back the clear
/// color, camera, light and draws. Meshes are drawn in call order; line
/// segments are drawn after every mesh, in call order, whatever order the
/// calls were made in. The backend resolves depth per pixel.
#[derive(Debug, Clone)]
pub struct Frame {
    clear: [f32; 4],
    camera: [[f32; 4]; 4],
    light: Light,
    draws: Vec<Draw>,
}

impl Default for Frame {
    fn default() -> Self {
        Self {
            clear: [0.0, 0.0, 0.0, 1.0],
            camera: [
                [1.0, 0.0, 0.0, 0.0],
                [0.0, 1.0, 0.0, 0.0],
                [0.0, 0.0, 1.0, 0.0],
                [0.0, 0.0, 0.0, 1.0],
            ],
            light: Light::default(),
            draws: Vec::new(),
        }
    }
}

impl Frame {
    /// An empty frame: opaque black, identity camera, default light.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the color the backend starts the target from. The color is
    /// straight (not premultiplied) RGBA.
    pub fn clear(&mut self, color: [f32; 4]) {
        self.clear = color;
    }

    /// Sets the view-projection matrix, column-major.
    pub fn set_camera(&mut self, view_projection: [[f32; 4]; 4]) {
        self.camera = view_projection;
    }

    /// Sets the directional light lambert shading uses. `direction` points
    /// toward the light; `ambient` is the fraction of the base color present
    /// without direct light.
    pub fn set_light(&mut self, direction: [f32; 3], color: [f32; 4], ambient: f32) {
        self.light = Light {
            direction,
            color,
            ambient,
        };
    }

    /// A triangle mesh with a flat or lambert material.
    pub fn draw(&mut self, mesh: &Mesh, material: &Material, model: [[f32; 4]; 4]) {
        self.draws.push(Draw::Mesh {
            mesh: mesh.clone(),
            material: *material,
            model,
        });
    }

    /// Line segments (the ground grid); drawn after the meshes.
    pub fn draw_lines(&mut self, lines: &Lines, color: [f32; 4], model: [[f32; 4]; 4]) {
        self.draws.push(Draw::Lines {
            lines: lines.clone(),
            color,
            model,
        });
    }

    /// The clear color.
    pub fn clear_color(&self) -> [f32; 4] {
        self.clear
    }

    /// The view-projection matrix.
    pub fn camera(&self) -> [[f32; 4]; 4] {
        self.camera
    }

    /// The directional light.
    pub fn light(&self) -> Light {
        self.light
    }

    /// The draws, in the order they were made.
    pub fn draws(&self) -> &[Draw] {
        &self.draws
    }
}

#[cfg(test)]
mod tests;
