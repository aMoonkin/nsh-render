//! The DCC viewport scene used by every presentation path: the cube and
//! ground-grid geometry, the orbit camera, input handling, picking and one
//! frame of the backend-neutral draw vocabulary.
//!
//! [`Scene`] implements [`nsh_render::scene::Scene`], so the native render
//! worker and the web presenter draw exactly the same draw list. Picking is
//! a mode chosen at construction: [`Picking::Runtime`] records the click on
//! the next frame and maps the runtime's [`PickResult`] back to the cube,
//! while [`Picking::Local`] keeps the CPU ray-versus-cube test a scene can
//! always implement itself. The native viewports use the runtime id pass;
//! the web host, whose pointer protocol carries deltas rather than
//! positions, uses the local fallback. Both queue the same
//! `selectionChanged` event.

use std::sync::Arc;

#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;

use glam::{Mat4, Vec3, Vec4};
use nsh_render::{
    DrawId, PhysicalSize, PickResult, PointerButton, PointerInput, PointerPhase, RenderError,
    RenderInput, RenderUpdate,
    scene::{self, Frame as DrawFrame, Lines, Material, Mesh, Shading as SceneShading, View},
};
use serde_json::{Value as JsonValue, json};

use crate::protocol::{
    COMMAND_RESET_CAMERA, CUBE, EVENT_CAMERA_CHANGE, EVENT_SELECTION_CHANGED, FIELD_DISTANCE,
    FIELD_IDS, FIELD_PITCH, FIELD_TARGET, FIELD_YAW, PROP_SHADING, PROP_TURNTABLE,
    SHADING_MATERIAL, SHADING_NORMALS,
};

/// The `NSH_RENDER_PICK_AT` diagnostic's environment variable.
pub(crate) const PICK_AT_ENV: &str = "NSH_RENDER_PICK_AT";

/// The document id the diagnostic logs for the cube, the scene's one
/// selectable object.
const CUBE_DOCUMENT_ID: u32 = 1;

/// How far a press may move, in logical points, before it becomes an
/// orbit instead of a click.
const CLICK_DRAG_THRESHOLD: f32 = 4.0;

const CLEAR_COLOR: [f32; 4] = [0.018, 0.023, 0.035, 1.0];
const LIGHT_DIRECTION: [f32; 3] = [0.55, 0.85, 0.45];
const LIGHT_COLOR: [f32; 4] = [1.0, 0.96, 0.9, 1.0];
const AMBIENT: f32 = 0.22;
const CUBE_COLOR: [f32; 4] = [0.84, 0.36, 0.12, 1.0];
const GRID_MAJOR_COLOR: [f32; 4] = [0.22, 0.38, 0.48, 1.0];
const GRID_MINOR_COLOR: [f32; 4] = [0.11, 0.15, 0.19, 1.0];

const FIELD_OF_VIEW: f32 = 45.0;
const NEAR_PLANE: f32 = 0.1;
const FAR_PLANE: f32 = 100.0;

/// The cube's centre and half extent in world space; it is drawn with the
/// identity model matrix, so the ray test uses the same box.
const CUBE_CENTER: Vec3 = Vec3::new(0.0, 1.0, 0.0);
const CUBE_HALF_EXTENT: f32 = 0.9;

/// The pointer interaction in progress. A plain left press stays pending
/// until released in place (a pick) or dragged past [`CLICK_DRAG_THRESHOLD`]
/// (an orbit); the web host, whose synthesized events carry no modifiers,
/// depends on that promotion for its drag orbit.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum PointerGesture {
    /// No interaction: the turntable runs.
    #[default]
    Idle,
    /// A plain left press, not yet resolved.
    PressPending {
        /// The press position, where the pick lands on a click.
        position: [f32; 2],
        /// The distance dragged since the press, in logical points.
        moved: f32,
    },
    /// An orbit drag.
    Orbit,
    /// A pan drag.
    Pan,
}

/// The interaction a button press starts.
enum PressAction {
    Orbit,
    Click([f32; 2]),
    Pan,
}

/// Binds a button press to the interaction it starts. Alt+left orbits, a
/// plain left press waits for a click, and middle or right pans, as DCC
/// viewports usually do; other buttons do nothing.
fn press_binding(pointer: &PointerInput) -> Option<PressAction> {
    match pointer.button {
        Some(PointerButton::Left) if pointer.modifiers.alt => Some(PressAction::Orbit),
        Some(PointerButton::Left) => Some(PressAction::Click(pointer.position)),
        Some(PointerButton::Middle | PointerButton::Right) => Some(PressAction::Pan),
        _ => None,
    }
}

struct Camera {
    yaw: f32,
    pitch: f32,
    distance: f32,
    target: Vec3,
    gesture: PointerGesture,
    eye: Vec3,
}

impl Default for Camera {
    fn default() -> Self {
        let yaw = -0.72;
        let pitch = 0.48;
        let distance = 6.2;
        let target = Vec3::new(0.0, 0.25, 0.0);
        Self {
            yaw,
            pitch,
            distance,
            target,
            gesture: PointerGesture::Idle,
            eye: target + camera_offset(yaw, pitch, distance),
        }
    }
}

impl Camera {
    fn reset(&mut self) {
        *self = Self::default();
    }

    /// Whether a press or drag holds the camera (the turntable pauses).
    fn dragging(&self) -> bool {
        !matches!(self.gesture, PointerGesture::Idle)
    }

    /// Starts the interaction a press binds to; other buttons leave the
    /// current state alone.
    fn press(&mut self, pointer: &PointerInput) {
        match press_binding(pointer) {
            Some(PressAction::Orbit) => self.gesture = PointerGesture::Orbit,
            Some(PressAction::Click(position)) => {
                self.gesture = PointerGesture::PressPending {
                    position,
                    moved: 0.0,
                };
            }
            Some(PressAction::Pan) => self.gesture = PointerGesture::Pan,
            None => {}
        }
    }

    /// Applies one move sample; returns whether the camera changed.
    fn drag(&mut self, delta: [f32; 2]) -> bool {
        let promote = match &mut self.gesture {
            PointerGesture::PressPending { moved, .. } => {
                *moved += delta[0].hypot(delta[1]);
                *moved > CLICK_DRAG_THRESHOLD
            }
            _ => false,
        };
        if promote {
            self.gesture = PointerGesture::Orbit;
        }
        match self.gesture {
            PointerGesture::Orbit => {
                self.yaw -= delta[0] * 0.008;
                self.pitch += delta[1] * 0.008;
                self.update();
                true
            }
            PointerGesture::Pan => {
                self.pan(delta);
                self.update();
                true
            }
            _ => false,
        }
    }

    /// Ends the interaction, returning the click of a press released in
    /// place.
    fn release(&mut self) -> Option<[f32; 2]> {
        let pick = match self.gesture {
            PointerGesture::PressPending { position, .. } => Some(position),
            _ => None,
        };
        self.gesture = PointerGesture::Idle;
        pick
    }

    /// Ends the interaction without a pick.
    fn cancel(&mut self) {
        self.gesture = PointerGesture::Idle;
    }

    fn update(&mut self) {
        self.pitch = self.pitch.clamp(-1.35, 1.35);
        self.distance = self.distance.clamp(2.4, 18.0);
        self.eye = self.target + camera_offset(self.yaw, self.pitch, self.distance);
    }

    /// Pans the target by a view-proportional amount: one logical point
    /// of drag moves the target by a fixed fraction of the distance, so
    /// the pan speed scales with the zoom.
    fn pan(&mut self, delta: [f32; 2]) {
        let scale = self.distance * 0.0015;
        let forward = -camera_offset(self.yaw, self.pitch, 1.0);
        let right = forward.cross(Vec3::Y).normalize();
        let up = right.cross(forward);
        self.target += right * (delta[0] * scale) + up * (-delta[1] * scale);
    }

    /// The view-projection matrix for a target of `size`, column-major.
    fn view_projection(&self, size: PhysicalSize) -> Mat4 {
        let aspect = size.width as f32 / size.height.max(1) as f32;
        let projection =
            Mat4::perspective_rh(FIELD_OF_VIEW.to_radians(), aspect, NEAR_PLANE, FAR_PLANE);
        projection * Mat4::look_at_rh(self.eye, self.target, Vec3::Y)
    }

    fn event(&self) -> JsonValue {
        json!({
            (FIELD_YAW): self.yaw,
            (FIELD_PITCH): self.pitch,
            (FIELD_DISTANCE): self.distance,
            (FIELD_TARGET): [self.target.x, self.target.y, self.target.z],
        })
    }
}

/// The camera's offset from its target for a yaw, pitch and distance.
fn camera_offset(yaw: f32, pitch: f32, distance: f32) -> Vec3 {
    Vec3::new(
        distance * pitch.cos() * yaw.cos(),
        distance * pitch.sin(),
        distance * pitch.cos() * yaw.sin(),
    )
}

/// How the scene shades its meshes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Shading {
    /// Lit material colors.
    #[default]
    Material,
    /// Flat surface color, unlit.
    Normals,
}

impl Shading {
    /// Parses the `shading` prop's value; `None` for an unknown mode.
    fn from_name(name: &str) -> Option<Self> {
        match name {
            SHADING_MATERIAL => Some(Self::Material),
            SHADING_NORMALS => Some(Self::Normals),
            _ => None,
        }
    }

    /// The vocabulary's shading mode for this prop value.
    ///
    /// `Normals` is the historical name of the mode: the vocabulary shades a
    /// surface from its geometry, it does not paint normal vectors.
    fn neutral(self) -> SceneShading {
        match self {
            Self::Material => SceneShading::Lambert,
            Self::Normals => SceneShading::Flat,
        }
    }
}

/// The scene's per-view settings: how meshes are shaded, and whether the
/// turntable runs.
struct ViewSettings {
    shading: Shading,
    turntable: bool,
}

impl Default for ViewSettings {
    fn default() -> Self {
        Self {
            shading: Shading::default(),
            turntable: true,
        }
    }
}

/// How the scene turns a click into a selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Picking {
    /// Record a pick on the next frame and map the runtime's answer to the
    /// cube: the backend renders an id pass and reads one texel back.
    ///
    /// Only the macOS and Windows hosts register a component, so the other
    /// targets never construct this variant.
    #[cfg_attr(not(any(target_os = "macos", target_os = "windows")), allow(dead_code))]
    Runtime,
    /// Ray-test the cube on the CPU with the last frame's view. The
    /// fallback a scene can always implement itself, and the only one the
    /// web host can use: its pointer protocol carries deltas, not
    /// positions.
    Local,
}

impl Picking {
    fn label(self) -> &'static str {
        match self {
            Self::Runtime => "runtime (GPU id pass)",
            Self::Local => "local (CPU ray test)",
        }
    }
}

/// The scene: its CPU state and the draw list it describes each frame.
///
/// It owns the camera, view settings, input semantics, the picking mode,
/// the diagnostic probe and the events the host forwards. All of it
/// survives a device restart; there are no GPU resources here, because the
/// neutral vocabulary's renderer belongs to the backend.
pub(crate) struct Scene {
    camera: Camera,
    view: ViewSettings,
    picking: Picking,
    cube: Mesh,
    grid_minor: Lines,
    grid_major: Lines,
    /// The id the latest frame handed the cube, valid for that frame only.
    cube_draw: Option<DrawId>,
    /// The view of the last frame, in which local pointer positions are
    /// resolved.
    last_view: Option<View>,
    /// Frame-to-frame time for the turntable; native only, because
    /// `std::time::Instant` has no implementation on wasm32 and the web
    /// host takes its time from the animation frame instead.
    #[cfg(not(target_arch = "wasm32"))]
    last_frame: Option<Instant>,
    /// Whether the cube is selected.
    selected: bool,
    /// The latest resolved click in logical points, for a host without a
    /// ray test of its own (the web placeholder selection).
    click: Option<[f32; 2]>,
    /// A local-mode click waiting for a view to test against.
    pending_pick: Option<[f32; 2]>,
    /// Runtime-mode clicks waiting for the next frame to record them.
    pending_runtime_picks: Vec<[f32; 2]>,
    /// The runtime picks waiting for an answer: the request id and the cube
    /// id of the frame that recorded the request.
    awaiting_runtime: Vec<(u64, Option<DrawId>)>,
    /// The next runtime request id.
    next_request_id: u64,
    /// The `NSH_RENDER_PICK_AT` position waiting for the first frame.
    pick_at: Option<[f32; 2]>,
    /// Business events waiting for the host, in order.
    events: Vec<(Arc<str>, JsonValue)>,
}

impl Scene {
    pub(crate) fn new(picking: Picking) -> Self {
        log::info!("dcc viewport: {} picking", picking.label());
        Self {
            camera: Camera::default(),
            view: ViewSettings::default(),
            picking,
            cube: cube_mesh(),
            grid_minor: grid_lines(false),
            grid_major: grid_lines(true),
            cube_draw: None,
            last_view: None,
            #[cfg(not(target_arch = "wasm32"))]
            last_frame: None,
            selected: false,
            click: None,
            pending_pick: None,
            pending_runtime_picks: Vec::new(),
            awaiting_runtime: Vec::new(),
            next_request_id: 0,
            pick_at: pick_at_from_env(),
            events: Vec::new(),
        }
    }

    /// The camera's yaw, pitch and distance for status displays.
    #[cfg(target_arch = "wasm32")]
    pub(crate) fn camera(&self) -> (f32, f32, f32) {
        (self.camera.yaw, self.camera.pitch, self.camera.distance)
    }

    /// Takes the latest click without a ray test. The web host's pointer
    /// protocol carries deltas rather than positions, so it keeps its
    /// placeholder selection instead of picking through the scene.
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    pub(crate) fn take_click(&mut self) -> Option<[f32; 2]> {
        self.click.take()
    }

    /// Drains the events produced since the previous call, in order.
    pub(crate) fn take_events(&mut self) -> Vec<(Arc<str>, JsonValue)> {
        std::mem::take(&mut self.events)
    }

    /// Advances the turntable by `dt` seconds, unless a drag holds the
    /// camera. The web host passes the animation frame's delta; the native
    /// path measures it in [`Self::frame`].
    pub(crate) fn advance(&mut self, dt: f32) {
        if self.view.turntable && !self.camera.dragging() {
            use std::f32::consts::PI;
            self.camera.yaw = (self.camera.yaw + dt * 0.32).rem_euclid(2.0 * PI);
            self.camera.update();
        }
    }

    /// Applies one ordered update and resolves any click it completed.
    fn apply(&mut self, update: RenderUpdate) {
        match update {
            RenderUpdate::Prop { name, value } => match &*name {
                PROP_TURNTABLE => {
                    self.view.turntable =
                        value.as_ref().and_then(JsonValue::as_bool).unwrap_or(true)
                }
                PROP_SHADING => {
                    self.view.shading = value
                        .as_ref()
                        .and_then(JsonValue::as_str)
                        .and_then(Shading::from_name)
                        .unwrap_or_default();
                }
                _ => {}
            },
            RenderUpdate::Command { name, .. } if &*name == COMMAND_RESET_CAMERA => {
                self.camera.reset();
                self.emit(EVENT_CAMERA_CHANGE, self.camera.event());
            }
            RenderUpdate::Input(RenderInput::Pointer(pointer)) => self.on_pointer(&pointer),
            RenderUpdate::Input(RenderInput::Scroll { delta, .. }) => {
                self.camera.distance *= (-delta[1] * 0.012).exp();
                self.camera.update();
                self.emit(EVENT_CAMERA_CHANGE, self.camera.event());
            }
            RenderUpdate::Input(RenderInput::Pinch { magnification, .. }) => {
                // A pinch zooms like a precise scroll: the magnification
                // ratio maps to an exponential distance change.
                self.camera.distance *= (-magnification * 4.0).exp();
                self.camera.update();
                self.emit(EVENT_CAMERA_CHANGE, self.camera.event());
            }
            _ => {}
        }
        self.resolve_pending_pick();
    }

    /// Dispatches one pointer sample to the interaction it belongs to.
    fn on_pointer(&mut self, pointer: &PointerInput) {
        match pointer.phase {
            PointerPhase::Down => self.camera.press(pointer),
            PointerPhase::Move => {
                if self.camera.drag(pointer.delta) {
                    self.emit(EVENT_CAMERA_CHANGE, self.camera.event());
                }
            }
            PointerPhase::Up => {
                if let Some(position) = self.camera.release() {
                    self.click = Some(position);
                    match self.picking {
                        Picking::Runtime => self.pending_runtime_picks.push(position),
                        Picking::Local => self.pending_pick = Some(position),
                    }
                }
            }
            PointerPhase::Cancel => self.camera.cancel(),
            _ => {}
        }
    }

    /// Tests a resolved click against the cube with the last known view and
    /// emits the selection. A click before the first frame waits for it.
    fn resolve_pending_pick(&mut self) {
        let Some(position) = self.pending_pick.take() else {
            return;
        };
        let Some(view) = self.last_view else {
            self.pending_pick = Some(position);
            return;
        };
        self.selected = self.ray_hits_cube(&view, position);
        self.emit_selection();
    }

    /// Records every waiting runtime click as a pick on this frame, which
    /// is also the frame whose cube id an answer is compared with.
    fn record_runtime_picks(&mut self, frame: &mut DrawFrame) {
        for position in std::mem::take(&mut self.pending_runtime_picks) {
            let request_id = self.next_request_id;
            self.next_request_id += 1;
            frame.pick(request_id, position);
            self.awaiting_runtime.push((request_id, self.cube_draw));
        }
    }

    /// Maps the runtime's answer to the selection: a pick on the cube id of
    /// the frame that owed it selects the cube, anything else clears the
    /// selection.
    fn apply_pick_result(&mut self, result: PickResult) {
        let Some(index) = self
            .awaiting_runtime
            .iter()
            .position(|(request_id, _)| *request_id == result.request_id)
        else {
            return;
        };
        let (_, cube) = self.awaiting_runtime.remove(index);
        self.selected = result.draw.is_some() && result.draw == cube;
        self.emit_selection();
    }

    fn emit_selection(&mut self) {
        let ids: &[&str] = if self.selected { &[CUBE] } else { &[] };
        self.emit(EVENT_SELECTION_CHANGED, json!({ (FIELD_IDS): ids }));
    }

    /// The diagnostic: tests `NSH_RENDER_PICK_AT`'s normalized position on
    /// the first frame and logs the id the ray test would pick.
    fn run_pick_at(&mut self) {
        let Some([x, y]) = self.pick_at else {
            return;
        };
        let Some(view) = self.last_view else {
            return;
        };
        self.pick_at = None;
        let [width, height] = logical_size(view);
        let position = [x * width, y * height];
        let id = if self.ray_hits_cube(&view, position) {
            CUBE_DOCUMENT_ID
        } else {
            0
        };
        log::info!("{PICK_AT_ENV} picked id {id} at {position:?}");
    }

    /// Whether the camera ray through a logical viewport position hits the
    /// cube. This is the local picking mode: the fallback the web host uses
    /// and the `NSH_RENDER_PICK_AT` diagnostic exercises.
    fn ray_hits_cube(&self, view: &View, position: [f32; 2]) -> bool {
        let [width, height] = logical_size(*view);
        if width <= 0.0 || height <= 0.0 {
            return false;
        }
        let ndc = [
            2.0 * position[0] / width - 1.0,
            1.0 - 2.0 * position[1] / height,
        ];
        let inverse = self.camera.view_projection(view.size).inverse();
        let near = inverse * Vec4::new(ndc[0], ndc[1], 0.0, 1.0);
        let far = inverse * Vec4::new(ndc[0], ndc[1], 1.0, 1.0);
        if near.w == 0.0 || far.w == 0.0 {
            return false;
        }
        let origin = near.truncate() / near.w;
        let direction = (far.truncate() / far.w - origin).normalize();
        ray_hits_box(origin, direction)
    }

    fn emit(&mut self, name: &'static str, data: JsonValue) {
        self.events.push((Arc::from(name), data));
    }
}

impl Default for Scene {
    fn default() -> Self {
        Self::new(Picking::Local)
    }
}

impl scene::Scene for Scene {
    fn update(&mut self, update: RenderUpdate) -> Result<(), RenderError> {
        self.apply(update);
        Ok(())
    }

    fn frame(&mut self, view: &View, frame: &mut DrawFrame) -> Result<(), RenderError> {
        // The native path has no clock in the seam; the web host supplies
        // its animation frame's delta before calling this.
        #[cfg(not(target_arch = "wasm32"))]
        {
            let now = Instant::now();
            let dt = self.last_frame.replace(now).map_or(0.0, |previous| {
                now.duration_since(previous).as_secs_f32().min(0.1)
            });
            self.advance(dt);
        }
        self.last_view = Some(*view);
        frame.clear(CLEAR_COLOR);
        frame.set_camera(self.camera.view_projection(view.size).to_cols_array_2d());
        frame.set_light(LIGHT_DIRECTION, LIGHT_COLOR, AMBIENT);
        let model = Mat4::IDENTITY.to_cols_array_2d();
        // Remember this frame's id: it is what a runtime answer compares
        // against, and it is only valid for this frame.
        self.cube_draw = Some(frame.draw(
            &self.cube,
            &Material {
                base_color: CUBE_COLOR,
                shading: self.view.shading.neutral(),
            },
            model,
        ));
        frame.draw_lines(&self.grid_minor, GRID_MINOR_COLOR, model);
        frame.draw_lines(&self.grid_major, GRID_MAJOR_COLOR, model);
        match self.picking {
            Picking::Runtime => self.record_runtime_picks(frame),
            Picking::Local => self.resolve_pending_pick(),
        }
        self.run_pick_at();
        Ok(())
    }

    fn picked(&mut self, result: PickResult) {
        self.apply_pick_result(result);
    }
}

/// The business events a host forwards on the scene's behalf.
#[cfg(not(target_arch = "wasm32"))]
impl nsh_render::backend::SceneEvents for Scene {
    fn take_events(&mut self) -> Vec<(Arc<str>, JsonValue)> {
        Scene::take_events(self)
    }
}

/// The viewport's size in logical points: pointer positions are reported in
/// them, and the physical target may be scaled.
fn logical_size(view: View) -> [f32; 2] {
    let scale = if view.scale > 0.0 { view.scale } else { 1.0 };
    [
        view.size.width as f32 / scale,
        view.size.height as f32 / scale,
    ]
}

/// A slab test of the ray against the cube's world-space box.
fn ray_hits_box(origin: Vec3, direction: Vec3) -> bool {
    let min = CUBE_CENTER - Vec3::splat(CUBE_HALF_EXTENT);
    let max = CUBE_CENTER + Vec3::splat(CUBE_HALF_EXTENT);
    let mut t_min = 0.0_f32;
    let mut t_max = f32::INFINITY;
    for axis in 0..3 {
        let start = origin[axis];
        let step = direction[axis];
        if step.abs() < f32::EPSILON {
            if start < min[axis] || start > max[axis] {
                return false;
            }
            continue;
        }
        let mut near = (min[axis] - start) / step;
        let mut far = (max[axis] - start) / step;
        if near > far {
            std::mem::swap(&mut near, &mut far);
        }
        t_min = t_min.max(near);
        t_max = t_max.min(far);
        if t_min > t_max {
            return false;
        }
    }
    true
}

/// Reads the diagnostic's two normalized coordinates, if set and valid.
fn pick_at_from_env() -> Option<[f32; 2]> {
    let value = std::env::var_os(PICK_AT_ENV)?;
    let text = value.to_str()?;
    let Some((x, y)) = text.split_once(',') else {
        log::warn!("ignoring {PICK_AT_ENV}={text:?}: expected `x,y`");
        return None;
    };
    match (x.trim().parse::<f32>(), y.trim().parse::<f32>()) {
        (Ok(x), Ok(y)) if (0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y) => Some([x, y]),
        _ => {
            log::warn!("ignoring {PICK_AT_ENV}={text:?}: expected two numbers in 0..1");
            None
        }
    }
}

/// The cube: six faces centred at [`CUBE_CENTER`] with half extent
/// [`CUBE_HALF_EXTENT`], one normal per position and two triangles per face.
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
    let mut indices = Vec::new();
    for (normal, tangent, bitangent) in faces {
        let base = positions.len() as u32;
        for (u, v) in [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
            let position = CUBE_CENTER
                + Vec3::from(normal) * CUBE_HALF_EXTENT
                + Vec3::from(tangent) * (u * CUBE_HALF_EXTENT)
                + Vec3::from(bitangent) * (v * CUBE_HALF_EXTENT);
            positions.push(position.into());
            normals.push(normal);
        }
        indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
    }
    Mesh::new(&positions, &normals, &indices)
}

/// The ground grid's segments: the two central axes when `major`, the other
/// lines otherwise.
fn grid_lines(major: bool) -> Lines {
    let mut positions = Vec::new();
    for i in -10_i32..=10 {
        if (i == 0) != major {
            continue;
        }
        let at = i as f32;
        positions.push([-10.0, 0.0, at]);
        positions.push([10.0, 0.0, at]);
        positions.push([at, 0.0, -10.0]);
        positions.push([at, 0.0, 10.0]);
    }
    Lines::new(&positions)
}

#[cfg(test)]
mod tests;
