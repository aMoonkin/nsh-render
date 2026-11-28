//! The backend-neutral draw vocabulary: what one frame draws, never how.
//!
//! A [`Scene`] is what a render runtime asks the application for: ordered
//! [`RenderUpdate`]s and, once per frame, a description of what to draw. A
//! [`Frame`] is a draw list — triangle meshes with flat or lambert
//! materials, and line segments — plus the clear color, camera and light
//! they share. Nothing here names a rendering API or describes a resource:
//! clipping, rasterisation and shading belong to the backends and may
//! differ between them, while the draw list stays the same.
//!
//! The draw list carries math as plain arrays in column-major order: a model or
//! view-projection matrix `m` transforms a column vector `m * [x, y, z, 1]`
//! — the layout glam's `to_cols_array_2d` and a shader's `mat4x4` literal
//! both use.

use std::sync::Arc;

use nsh_render_core::{JsonValue, PhysicalSize, RenderError, RenderUpdate};

/// What a render runtime asks the application for.
///
/// One scene instance runs on one view's render worker. It owns the CPU
/// state; the backend calls [`Self::update`] for ordered business updates
/// and [`Self::frame`] once per frame it decides to draw.
pub trait Scene: 'static {
    /// Applies one ordered business update before the next frame.
    fn update(&mut self, update: RenderUpdate) -> Result<(), RenderError> {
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

    /// Delivers the runtime's answer to a pick recorded with
    /// [`Frame::pick`].
    ///
    /// Called on the render worker, exactly once per request. The answer is
    /// dropped instead of delivered when the view's device generation
    /// changed since the frame that owed it — the same staleness rule the
    /// presenter applies to frames — so a result always names a draw of a
    /// frame this scene still describes.
    ///
    /// There is deliberately no `RenderEvent` variant for this: the scene
    /// is the consumer of a pick, and turning it into a wire event would
    /// change the host protocol. A scene that wants to tell its application
    /// about the selection queues a business event as it always has.
    /// The default ignores the answer.
    fn picked(&mut self, result: PickResult) {
        let _ = result;
    }

    /// Drains the business events produced since the previous call, in
    /// order.
    ///
    /// The draw vocabulary has no event channel: it says what to draw, not
    /// that a click selected an object or that the camera moved. A scene
    /// queues its events here; the backend drains the queue after each
    /// update and frame and hands every event to the worker's event sink.
    /// The default produces no events, so a purely drawn scene writes
    /// nothing.
    fn take_events(&mut self) -> Vec<(Arc<str>, JsonValue)> {
        Vec::new()
    }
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

/// One draw in a frame's draw list. Ids are dense, from 0, and valid for
/// that frame only.
///
/// [`Frame::draw`] assigns the id; [`Frame::draw_lines`] does not, because
/// line segments are not pickable. A scene that wants to pick an object
/// remembers the id the frame handed it and compares it with the
/// [`PickResult`] it receives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DrawId(pub u32);

/// The id a frame assigned to one of its picks.
///
/// Ids come from a per-view monotonic counter the worker seeds into each
/// frame, so an id names one pick of one view for as long as the scene
/// cares to correlate — unlike a [`DrawId`], it stays valid beyond its
/// frame. The scene never allocates one: [`Frame::pick`] returns it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PickId(pub u64);

/// A pick the frame owes, in logical points of the view.
///
/// A scene records one with [`Frame::pick`]; the runtime answers it once on
/// the render worker through [`Scene::picked`]. `position` is in the same
/// logical points [`View`] reports, so a backend converts it with the view's
/// [`View::scale`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pick {
    /// The id [`Frame::pick`] assigned, echoed back in the [`PickResult`].
    pub id: PickId,
    /// The position in logical points of the view.
    pub position: [f32; 2],
}

/// What the runtime found under a pick's position.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PickResult {
    /// The pick's id, echoed unchanged.
    pub id: PickId,
    /// The position the pick asked about, in logical points.
    pub position: [f32; 2],
    /// `None`: nothing under the position, or the view could not draw a
    /// frame.
    pub draw: Option<DrawId>,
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
        /// The id [`Frame::draw`] assigned to this mesh.
        id: DrawId,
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
/// color, camera, light, draws and picks. Meshes are drawn in call order;
/// line segments are drawn after every mesh, in call order, whatever order
/// the calls were made in. The backend resolves depth per pixel.
///
/// [`Frame::draw`] returns the mesh's [`DrawId`], dense from 0 in draw
/// order. [`Frame::pick`] records a pick this frame owes and returns the
/// [`PickId`] it assigned; the backend answers it through [`Scene::picked`]
/// once the frame is rendered, and renders an id pass only for a frame that
/// owes at least one pick.
#[derive(Debug, Clone)]
pub struct Frame {
    clear: [f32; 4],
    camera: [[f32; 4]; 4],
    light: Light,
    draws: Vec<Draw>,
    next_draw_id: u32,
    picks: Vec<Pick>,
    /// The id the next [`Frame::pick`] assigns. A worker seeds it from its
    /// per-view counter with [`Frame::seed_pick_ids`], so ids stay unique
    /// across the view's frames; a frame no worker drives (a test's) starts
    /// at 0.
    next_pick_id: u64,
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
            next_draw_id: 0,
            picks: Vec::new(),
            next_pick_id: 0,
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

    /// A triangle mesh with a flat or lambert material. Returns the
    /// [`DrawId`] assigned to it: dense from 0 in draw order, valid for this
    /// frame only.
    pub fn draw(&mut self, mesh: &Mesh, material: &Material, model: [[f32; 4]; 4]) -> DrawId {
        let id = DrawId(self.next_draw_id);
        self.next_draw_id += 1;
        self.draws.push(Draw::Mesh {
            id,
            mesh: mesh.clone(),
            material: *material,
            model,
        });
        id
    }

    /// Line segments (the ground grid); drawn after the meshes. Lines are
    /// not pickable, so they take no [`DrawId`].
    pub fn draw_lines(&mut self, lines: &Lines, color: [f32; 4], model: [[f32; 4]; 4]) {
        self.draws.push(Draw::Lines {
            lines: lines.clone(),
            color,
            model,
        });
    }

    /// Records a pick this frame owes: which draw is under `position`, in
    /// logical points of the view. Returns the id the frame assigned;
    /// [`Scene::picked`] echoes it in the answer, so a scene correlating
    /// overlapping picks matches on it — and never allocates an id itself.
    ///
    /// The runtime answers every recorded pick exactly once through
    /// [`Scene::picked`], on the render worker. A frame that records no
    /// pick renders no id pass.
    pub fn pick(&mut self, position: [f32; 2]) -> PickId {
        let id = PickId(self.next_pick_id);
        self.next_pick_id += 1;
        self.picks.push(Pick { id, position });
        id
    }

    /// Seeds the counter [`Self::pick`] draws ids from.
    ///
    /// The worker owns one monotonic counter per view and seeds each frame
    /// from it before the scene runs, then advances it by the frame's
    /// [`picks().len()`](Self::picks) once the scene has described the
    /// frame. [`Frame::new`] leaves the counter at 0, which is what a frame
    /// without a worker (a test's) uses.
    ///
    /// Hidden from the documentation: backends and the runtime call it, an
    /// application never does.
    #[doc(hidden)]
    pub fn seed_pick_ids(&mut self, next: u64) {
        self.next_pick_id = next;
    }

    /// The picks this frame owes, in the order they were recorded.
    pub fn picks(&self) -> &[Pick] {
        &self.picks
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
