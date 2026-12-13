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

use std::{
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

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

    /// Advances the scene's own animation by `dt` seconds.
    ///
    /// The native workers measure their delta inside [`Self::frame`]; the
    /// web runtime has no clock of its own and passes the driven clock's
    /// delta here before each frame, so a scene that animates on the native
    /// targets animates on the web through the same body. The default
    /// advances nothing, for a scene without animation of its own.
    fn advance(&mut self, dt: f32) {
        let _ = dt;
    }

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

/// What a pick asks the backend to report.
///
/// `id` is the draw under a point, or the set of draws a box covers;
/// `depth`, `normal` and `uv` are per-texel surface values a point pick can
/// request alongside it. A backend allocates an auxiliary target only for a
/// channel a frame actually asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct PickChannels {
    /// Resolve the [`DrawId`] under the pick (a box always resolves ids).
    pub id: bool,
    /// The surface's clip-space depth in `0..=1` (0 at the near plane).
    pub depth: bool,
    /// The surface's world-space unit normal.
    pub normal: bool,
    /// The surface's interpolated texture coordinates.
    pub uv: bool,
}

impl PickChannels {
    /// No channel: the pick asks for nothing beyond an answer.
    pub const NONE: Self = Self {
        id: false,
        depth: false,
        normal: false,
        uv: false,
    };

    /// Only the draw under the pick, the vocabulary's original answer.
    pub const ID: Self = Self {
        id: true,
        ..Self::NONE
    };

    /// Every channel a point pick can request.
    pub const ALL: Self = Self {
        id: true,
        depth: true,
        normal: true,
        uv: true,
    };

    /// Nothing requested.
    pub const fn none() -> Self {
        Self::NONE
    }

    /// Only the draw id requested.
    pub const fn id() -> Self {
        Self::ID
    }

    /// The union of two channel sets.
    pub const fn union(self, other: Self) -> Self {
        Self {
            id: self.id || other.id,
            depth: self.depth || other.depth,
            normal: self.normal || other.normal,
            uv: self.uv || other.uv,
        }
    }

    /// Whether any auxiliary channel (depth, normal or uv) is requested.
    pub const fn any_aux(self) -> bool {
        self.depth || self.normal || self.uv
    }

    /// Whether any channel is requested.
    pub const fn any(self) -> bool {
        self.id || self.any_aux()
    }
}

/// The shape a pick asks about.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum PickKind {
    /// A single point, the vocabulary's original pick.
    #[default]
    Point,
    /// A pointer hover: like [`Self::Point`], but a frame keeps at most one
    /// and answers only the latest position.
    Hover,
    /// A rectangle in logical points of the view, selecting every draw whose
    /// surface it covers. `min`/`max` are stored normalized (component-wise
    /// smaller first).
    Box {
        /// The rectangle's top-left corner.
        min: [f32; 2],
        /// The rectangle's bottom-right corner.
        max: [f32; 2],
    },
}

impl PickKind {
    /// Whether this pick selects a rectangle rather than a point.
    pub fn is_box(self) -> bool {
        matches!(self, Self::Box { .. })
    }
}

/// A pick request with its channels and optional camera tag.
///
/// [`Frame::pick`] and [`Frame::pick_hover`] are the common constructors;
/// [`Frame::pick_query`] accepts this struct directly so an application can
/// ask for a single channel set in one call.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PickQuery {
    /// The point or rectangle the pick asks about.
    pub kind: PickKind,
    /// The point of a [`PickKind::Point`]/[`PickKind::Hover`] pick, in
    /// logical points; the (normalized) minimum corner of a box.
    pub position: [f32; 2],
    /// Which values the answer should carry.
    pub channels: PickChannels,
    /// An application-defined camera generation, echoed in the answer. A
    /// scene computing it from its own camera state can use it to discard an
    /// answer it has already moved past.
    pub camera_generation: Option<u64>,
}

impl PickQuery {
    /// A point pick asking for `channels`.
    pub fn point(position: [f32; 2], channels: PickChannels) -> Self {
        Self {
            kind: PickKind::Point,
            position,
            channels,
            camera_generation: None,
        }
    }

    /// A hover pick (coalesced to one per frame) asking for `channels`.
    pub fn hover(position: [f32; 2], channels: PickChannels) -> Self {
        Self {
            kind: PickKind::Hover,
            position,
            channels,
            camera_generation: None,
        }
    }

    /// A box pick covering the rectangle between `min` and `max`.
    pub fn boxed(min: [f32; 2], max: [f32; 2]) -> Self {
        let (min, max) = normalize_box(min, max);
        Self {
            kind: PickKind::Box { min, max },
            position: min,
            // A box always resolves ids; the other channels do not apply.
            channels: PickChannels::ID,
            camera_generation: None,
        }
    }

    /// Sets the application's camera generation tag.
    pub fn with_camera_generation(mut self, generation: u64) -> Self {
        self.camera_generation = Some(generation);
        self
    }
}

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
    /// The position in logical points of the view; the normalized minimum
    /// corner of a box.
    pub position: [f32; 2],
    /// The shape the pick asks about.
    pub kind: PickKind,
    /// Which values the answer should carry.
    pub channels: PickChannels,
    /// The application's camera tag, echoed unchanged.
    pub camera_generation: Option<u64>,
}

/// What the runtime found under a pick's position.
///
/// A point pick fills `draw` and, for the channels it requested, `depth`,
/// `normal` and `uv`; a box pick leaves `draw` `None` and fills `draws` with
/// every draw the rectangle covers, deduplicated and sorted ascending.
#[derive(Debug, Clone, PartialEq)]
pub struct PickResult {
    /// The pick's id, echoed unchanged.
    pub id: PickId,
    /// The position the pick asked about, in logical points; the normalized
    /// minimum corner of a box.
    pub position: [f32; 2],
    /// The shape the pick asked about, echoed unchanged.
    pub kind: PickKind,
    /// `None`: nothing under the position, the position is outside the view,
    /// the view could not draw a frame, or the pick asked for no `id`.
    pub draw: Option<DrawId>,
    /// A box pick's selected draws, deduplicated and sorted ascending. Empty
    /// for a point pick.
    pub draws: Vec<DrawId>,
    /// The surface's clip-space depth (`0..=1`), when requested and a surface
    /// was there.
    pub depth: Option<f32>,
    /// The surface's world-space unit normal, when requested and a surface
    /// was there.
    pub normal: Option<[f32; 3]>,
    /// The surface's interpolated texture coordinates, when requested and a
    /// surface was there. A mesh without UVs answers `[0.0, 0.0]`.
    pub uv: Option<[f32; 2]>,
    /// The camera generation the pick carried, echoed unchanged.
    pub camera_generation: Option<u64>,
}

impl PickResult {
    /// An empty answer for `pick`: no draw, no auxiliary values.
    pub fn for_pick(pick: &Pick) -> Self {
        Self {
            id: pick.id,
            position: pick.position,
            kind: pick.kind,
            draw: None,
            draws: Vec::new(),
            depth: None,
            normal: None,
            uv: None,
            camera_generation: pick.camera_generation,
        }
    }

    /// The same answer with `draw` set.
    pub fn with_draw(mut self, draw: DrawId) -> Self {
        self.draw = Some(draw);
        self
    }
}

/// The id the next [`Mesh`] construction receives. Ids are process-wide,
/// strictly increasing and never reused, so a backend can key an upload
/// cache on one without hashing the geometry.
static NEXT_MESH_ID: AtomicU64 = AtomicU64::new(1);

/// A triangle mesh: positions, optional normals and indices.
///
/// Cloning a mesh shares its storage, so a scene can keep one mesh and draw
/// it many times without copying the geometry into every frame. Every mesh
/// carries an identity assigned when it is created; clones share it.
#[derive(Debug, Clone)]
pub struct Mesh {
    data: Arc<MeshData>,
}

#[derive(Debug)]
struct MeshData {
    id: u64,
    positions: Vec<[f32; 3]>,
    normals: Vec<[f32; 3]>,
    uvs: Vec<[f32; 2]>,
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
    ///
    /// The mesh has no texture coordinates; [`Self::with_uvs`] adds them.
    pub fn new(positions: &[[f32; 3]], normals: &[[f32; 3]], indices: &[u32]) -> Self {
        Self::with_uvs(positions, normals, &[], indices)
    }

    /// Creates a mesh from positions, normals, texture coordinates and
    /// triangle indices.
    ///
    /// `uvs` is either empty — every vertex then answers `[0.0, 0.0]` for a
    /// UV pick — or one `[u, v]` per position. The debug build asserts the
    /// per-position rule, like `normals`.
    pub fn with_uvs(
        positions: &[[f32; 3]],
        normals: &[[f32; 3]],
        uvs: &[[f32; 2]],
        indices: &[u32],
    ) -> Self {
        debug_assert!(
            normals.is_empty() || normals.len() == positions.len(),
            "a mesh has either no normals or one per position"
        );
        debug_assert!(
            uvs.is_empty() || uvs.len() == positions.len(),
            "a mesh has either no uvs or one per position"
        );
        Self {
            data: Arc::new(MeshData {
                id: NEXT_MESH_ID.fetch_add(1, Ordering::Relaxed),
                positions: positions.to_vec(),
                normals: normals.to_vec(),
                uvs: uvs.to_vec(),
                indices: indices.to_vec(),
            }),
        }
    }

    /// This mesh's identity, assigned at construction.
    ///
    /// Ids are process-wide and distinct per construction: two meshes with
    /// equal geometry get different ids, while clones of one mesh share
    /// theirs. A backend uses it as an O(1) upload-cache key instead of
    /// hashing every vertex.
    pub fn id(&self) -> u64 {
        self.data.id
    }

    /// The vertex positions.
    pub fn positions(&self) -> &[[f32; 3]] {
        &self.data.positions
    }

    /// One normal per position, or empty when the mesh has none.
    pub fn normals(&self) -> &[[f32; 3]] {
        &self.data.normals
    }

    /// One `[u, v]` per position, or empty when the mesh has none.
    pub fn uvs(&self) -> &[[f32; 2]] {
        &self.data.uvs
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

/// The identity view-projection matrix, column-major.
const IDENTITY: [[f32; 4]; 4] = [
    [1.0, 0.0, 0.0, 0.0],
    [0.0, 1.0, 0.0, 0.0],
    [0.0, 0.0, 1.0, 0.0],
    [0.0, 0.0, 0.0, 1.0],
];

impl Default for Frame {
    fn default() -> Self {
        Self {
            clear: [0.0, 0.0, 0.0, 1.0],
            camera: IDENTITY,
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

    /// Empties the frame for reuse, keeping the draw list's and the pick
    /// list's allocations.
    ///
    /// A worker keeps one [`Frame`] per view and calls this before every
    /// [`Scene::frame`], so describing a frame allocates only when the
    /// lists grow. The result is the same empty frame [`Frame::new`]
    /// returns: the clear color, camera, light, draws, picks and both id
    /// counters are reset.
    pub fn clear_for_reuse(&mut self) {
        self.clear = [0.0, 0.0, 0.0, 1.0];
        self.camera = IDENTITY;
        self.light = Light::default();
        self.draws.clear();
        self.picks.clear();
        self.next_draw_id = 0;
        self.next_pick_id = 0;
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

    /// One mesh drawn with `models.len()` different model matrices.
    ///
    /// Every model becomes its own draw in the list, in `models` order, so
    /// ids stay dense and sequential exactly as if [`Self::draw`] had been
    /// called for each: the returned range names all of them, and
    /// `range.len()` is `models.len()`. Backends that can instance a
    /// consecutive run of one mesh and shading collapse them into one draw
    /// call; a backend that cannot still renders each in order.
    ///
    /// An empty `models` records no draw and returns `n..n`.
    pub fn draw_instanced(
        &mut self,
        mesh: &Mesh,
        material: &Material,
        models: &[[[f32; 4]; 4]],
    ) -> Range<DrawId> {
        let start = DrawId(self.next_draw_id);
        self.draws.reserve(models.len());
        for model in models {
            self.draw(mesh, material, *model);
        }
        start..DrawId(self.next_draw_id)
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
    /// pick renders no id pass. This is [`PickChannels::ID`]; use
    /// [`Self::pick_query`] for auxiliary depth/normal/UV values.
    pub fn pick(&mut self, position: [f32; 2]) -> PickId {
        self.record_pick(PickQuery::point(position, PickChannels::ID))
    }

    /// Records this frame's hover pick: a point pick at `position` that the
    /// frame keeps at most one of.
    ///
    /// Calling it again in the same frame updates the existing hover's
    /// position and returns the same [`PickId`], so a coalesced pointer
    /// still gets exactly one answer. Hover answers carry no auxiliary
    /// channels; [`Self::pick_query`] with [`PickKind::Hover`] requests
    /// more.
    pub fn pick_hover(&mut self, position: [f32; 2]) -> PickId {
        self.record_pick(PickQuery::hover(position, PickChannels::ID))
    }

    /// Records a box pick covering the rectangle between `min` and `max`, in
    /// logical points of the view. The answer fills
    /// [`PickResult::draws`] with every draw the rectangle covers,
    /// deduplicated and sorted ascending.
    ///
    /// The corners are normalized, so either order works.
    pub fn pick_box(&mut self, min: [f32; 2], max: [f32; 2]) -> PickId {
        self.record_pick(PickQuery::boxed(min, max))
    }

    /// Records a pick described by `query`: its kind, channels and optional
    /// camera generation tag.
    ///
    /// A [`PickKind::Hover`] query coalesces with the frame's existing hover
    /// exactly as [`Self::pick_hover`] does. A box ignores the auxiliary
    /// channels — it always resolves ids — and its answer carries the
    /// rectangle's draws.
    pub fn pick_query(&mut self, query: PickQuery) -> PickId {
        self.record_pick(query)
    }

    /// The one place a pick enters the list: normalizes hover coalescing and
    /// box corners, assigns the id and stores the request.
    fn record_pick(&mut self, mut query: PickQuery) -> PickId {
        if let PickKind::Box { min, max } = query.kind {
            let (min, max) = normalize_box(min, max);
            query.kind = PickKind::Box { min, max };
            query.position = min;
            query.channels.id = true;
        }
        // A hover pick is a state, not an event: the frame keeps one, and a
        // second call updates it in place so its id is still answered once.
        if query.kind == PickKind::Hover
            && let Some(pick) = self
                .picks
                .iter_mut()
                .find(|pick| pick.kind == PickKind::Hover)
        {
            pick.position = query.position;
            pick.channels = query.channels;
            pick.camera_generation = query.camera_generation;
            return pick.id;
        }
        let id = PickId(self.next_pick_id);
        self.next_pick_id += 1;
        self.picks.push(Pick {
            id,
            position: query.position,
            kind: query.kind,
            channels: query.channels,
            camera_generation: query.camera_generation,
        });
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

/// A rectangle of physical texels a box pick covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PickRect {
    /// The rectangle's top-left texel.
    pub origin: [u32; 2],
    /// The rectangle's extent in texels; never empty.
    pub size: PhysicalSize,
}

/// The most texels a box pick may read back. A larger rectangle is clamped to
/// this area (keeping its origin), so a full-viewport drag cannot ask a
/// backend to copy an unbounded region.
pub const MAX_PICK_TEXELS: u64 = 16_384;

/// The byte ceiling a box pick's id copy respects, matching the hosting
/// contract's readback bound. A rectangle whose staged rows would exceed it is
/// clamped by height.
pub const MAX_PICK_READBACK_BYTES: u64 = 64 * 1024;

/// The row alignment a backend's texture-to-buffer copy uses. The rectangle
/// helper applies it when clamping so the two backends agree on the covered
/// texels.
pub const PICK_ROW_ALIGNMENT: u64 = 256;

/// Normalizes a box's corners component-wise (smaller first).
pub fn normalize_box(min: [f32; 2], max: [f32; 2]) -> ([f32; 2], [f32; 2]) {
    (
        [min[0].min(max[0]), min[1].min(max[1])],
        [min[0].max(max[0]), min[1].max(max[1])],
    )
}

/// The physical texel a point pick asks about, or `None` when the position
/// falls outside the view or the view is empty.
///
/// The conversion is the same one every backend uses: multiply by the view's
/// scale and floor, so the logical position names the texel that contains it.
pub fn texel_for_pick(size: PhysicalSize, scale: f32, position: [f32; 2]) -> Option<[u32; 2]> {
    if size.is_empty() {
        return None;
    }
    let scale = if scale > 0.0 { scale } else { 1.0 };
    let x = (position[0] * scale).floor();
    let y = (position[1] * scale).floor();
    if !(x >= 0.0 && y >= 0.0 && x < size.width as f32 && y < size.height as f32) {
        return None;
    }
    Some([x as u32, y as u32])
}

/// The physical rectangle a box pick covers, clamped to the view and to the
/// readback bounds, or `None` when the rectangle covers no texel.
///
/// `min` and `max` are in logical points and may be given in either order.
/// The rectangle is half-open: it covers texels whose index is in
/// `floor(min * scale)..ceil(max * scale)`.
pub fn rect_for_pick_box(
    size: PhysicalSize,
    scale: f32,
    min: [f32; 2],
    max: [f32; 2],
) -> Option<PickRect> {
    if size.is_empty() {
        return None;
    }
    let scale = if scale > 0.0 { scale } else { 1.0 };
    let (min, max) = normalize_box(min, max);
    let width = size.width as f32;
    let height = size.height as f32;
    let x0 = (min[0] * scale).floor().clamp(0.0, width) as u32;
    let y0 = (min[1] * scale).floor().clamp(0.0, height) as u32;
    let x1 = (max[0] * scale).ceil().clamp(0.0, width) as u32;
    let y1 = (max[1] * scale).ceil().clamp(0.0, height) as u32;
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let mut rect_width = u64::from(x1 - x0);
    let mut rect_height = u64::from(y1 - y0);
    // Bound the staged copy: at most MAX_PICK_TEXELS texels, and no more
    // padded rows than the readback byte ceiling allows. The origin is kept
    // and trailing texels are dropped, so the clamp is deterministic across
    // backends.
    rect_width = rect_width.min(MAX_PICK_TEXELS);
    rect_height = rect_height.min(MAX_PICK_TEXELS);
    if rect_width * rect_height > MAX_PICK_TEXELS {
        rect_height = (MAX_PICK_TEXELS / rect_width).max(1);
    }
    let row_bytes = (rect_width * 4).next_multiple_of(PICK_ROW_ALIGNMENT);
    if row_bytes * rect_height > MAX_PICK_READBACK_BYTES {
        rect_height = (MAX_PICK_READBACK_BYTES / row_bytes).max(1);
    }
    Some(PickRect {
        origin: [x0, y0],
        size: PhysicalSize::new(rect_width as u32, rect_height as u32),
    })
}

/// A selection's ticket: one viewport's one interaction.
///
/// [`SelectionCoordinator::begin`] mints one; the application hands it to the
/// pick it records and checks [`SelectionCoordinator::resolve`] when the
/// answer arrives, so a stale answer cannot overwrite a newer selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SelectionToken {
    /// The viewport that began the selection.
    pub viewport: u64,
    /// The coordinator's monotonic generation at the time.
    pub generation: u64,
}

/// Arbitrates selections that compete across viewports.
///
/// A multi-viewport application records picks from several views. The newest
/// interaction wins: calling [`Self::begin`] supersedes every older
/// in-flight selection, and [`Self::resolve`] accepts only the token that is
/// still current. The helper is deliberately outside the render path — it is
/// plain CPU state the application keeps beside its scenes.
#[derive(Debug, Clone, Copy, Default)]
pub struct SelectionCoordinator {
    next_generation: u64,
    current: Option<SelectionToken>,
    winner: Option<SelectionToken>,
}

impl SelectionCoordinator {
    /// A coordinator with no selection in flight.
    pub fn new() -> Self {
        Self::default()
    }

    /// Starts a selection from `viewport`, superseding any older one.
    pub fn begin(&mut self, viewport: u64) -> SelectionToken {
        self.next_generation = self.next_generation.wrapping_add(1);
        let token = SelectionToken {
            viewport,
            generation: self.next_generation,
        };
        self.current = Some(token);
        token
    }

    /// Whether `token` is still the newest selection.
    pub fn is_current(&self, token: SelectionToken) -> bool {
        self.current == Some(token)
    }

    /// The selection still in flight, if any.
    pub fn current(&self) -> Option<SelectionToken> {
        self.current
    }

    /// Accepts `token` if it is the newest selection, records it as the
    /// winner and returns `true`; a superseded token returns `false` and
    /// changes nothing.
    pub fn resolve(&mut self, token: SelectionToken) -> bool {
        if !self.is_current(token) {
            return false;
        }
        self.winner = Some(token);
        true
    }

    /// The token of the last selection [`Self::resolve`] accepted.
    pub fn winner(&self) -> Option<SelectionToken> {
        self.winner
    }
}

#[cfg(test)]
mod tests;
