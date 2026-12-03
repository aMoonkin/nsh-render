//! Names shared by `App.tsx`, the scene and its hosts: the native component,
//! the scene's props and commands, the events it emits, and the strings the
//! web host's pointer method takes. Renaming a protocol name is one edit.

/// The component `App.tsx` declares with `nativeComponent` on desktop and
/// the source name the web registry carries on wasm.
#[cfg(any(target_os = "macos", target_os = "windows", target_arch = "wasm32"))]
pub(crate) const COMPONENT: &str = "dcc.viewport";

/// The prop that runs or pauses the turntable.
pub(crate) const PROP_TURNTABLE: &str = "turntable";

/// The prop that picks material shading or normals.
pub(crate) const PROP_SHADING: &str = "shading";

/// The `shading` values: lit material colors, or surface normals.
pub(crate) const SHADING_MATERIAL: &str = "material";
pub(crate) const SHADING_NORMALS: &str = "normals";

/// The command that resets the camera.
pub(crate) const COMMAND_RESET_CAMERA: &str = "resetCamera";

/// Emitted whenever the camera moves.
pub(crate) const EVENT_CAMERA_CHANGE: &str = "cameraChange";

/// The camera event's payload: the orbit angles, distance and target.
pub(crate) const FIELD_YAW: &str = "yaw";
pub(crate) const FIELD_PITCH: &str = "pitch";
pub(crate) const FIELD_DISTANCE: &str = "distance";
pub(crate) const FIELD_TARGET: &str = "target";

/// Emitted when the selection changes.
pub(crate) const EVENT_SELECTION_CHANGED: &str = "selectionChanged";

/// The selection event's payload: the selected document ids.
pub(crate) const FIELD_IDS: &str = "ids";

/// The document id of the demo's one selectable object.
pub(crate) const CUBE: &str = "cube";

/// The web host's pointer phase strings; anything else falls back to `up`.
pub(crate) const PHASE_DOWN: &str = "down";
pub(crate) const PHASE_MOVE: &str = "move";

/// The web host's button strings; anything else falls back to `left`.
pub(crate) const BUTTON_RIGHT: &str = "right";
pub(crate) const BUTTON_MIDDLE: &str = "middle";
