# Upstream `longbridge/nsh` Windows patch specification

> **Status: resolved upstream (`vendor/nsh` synced to `4c813521c`).**
>
> All three upstream PRs have merged into `longbridge/nsh` `main` and the
> `nsh-render` follow-ups have landed:
>
> - **`longbridge/nsh#7853`** (`d22e63f58`): Skips `cxx_guard` C++ compilation
>   off Windows when no MSVC-like compiler is present, unblocking macOS/Linux
>   `--target x86_64-pc-windows-msvc` cross-checks.
> - **`longbridge/nsh#7854`** (`da42659d5`): `Surface::release_surface` and
>   `app_window::release_surface` now call `composed_placed(..., Vec::new(), &[])`
>   when a window is hidden or minimized (delivering `NativeComponent::placed(None)`
>   once), and `Surface::stop` clears stale composed visuals on reload without
>   calling `placed(None)`. On this side, `WindowsHost::placed` forwards visibility
>   transitions to `SourceView::set_visible`, pauses the clock gate, and
>   `ComposedPresenter::hide` clears cached placement state for clean restore.
> - **`longbridge/nsh#7852`** (`e97887929`): Upstream decided to keep
>   `Placement` free of a `scale` field and documented the official prop route
>   instead (`currentWindow().state()?.scaleFactor ?? pixelRatio()`, or
>   `current_window().state()` / `pixel_ratio()` in Rust, redrawing on prop
>   change). On this side, `ts/render-component.ts` automatically forwards that
>   reactive scale on Windows as `displayScale` (`nsh_render_windows::DISPLAY_SCALE_PROP`),
>   `WindowsHost::set_prop` stores it and requests a redraw on change, and
>   `ComposedPresenter::present_frame` prefers it over the `EnumWindows` fallback.
>
> The original specification drafted against `vendor/nsh` `922551c6a` is
> preserved below for historical reference.

This document specifies two additive changes to `crates/nsh-platform-windows`
in `longbridge/nsh`, written as a copy-ready RFC / issue / PR against the
vendored checkout (`vendor/nsh` at commit `922551c6a`). Neither change modifies
`vendor/nsh` in this repository; once upstream accepts them, the
`crates/nsh-render-windows` follow-ups listed below complete per-window DPI
and per-view visibility for Windows renderers.

The changes are independent and can be submitted as one PR or two:

1. **Per-window DPI in `Placement`** — expose the window scale every composed
   placement was already computed with.
2. **Per-view visibility across window minimize/hide** — deliver
   `NativeComponent::placed(None)` when a window releases its surface, and add
   a defaulted `NativeComponent::visibility_changed(bool)` callback.

## Item 1: Per-window DPI in `Placement`

### Problem

`DrawCx::placement` (`crates/nsh-platform-windows/src/render.rs:397-437`)
already converts a view's points into window pixels using the drawing
window's own scale:

```rust
fn placement(&self, m: Mat4, size: (f32, f32), radii: [f32; 4]) -> Option<Placement> {
    let s = self.scale;
    ...
    Some(Placement {
        matrix,
        size: size_px,
        clip,
        radii: radii.map(|r| r * s),
        alpha: self.alpha,
    })
}
```

`Placement` (`crates/nsh-platform-windows/src/compose.rs:78-95`) reports the
matrix, pixel size, clip, corner radii and opacity, but not the scale `s`
that produced them. A component that renders at physical resolution therefore
has to guess its window's DPI. `crates/nsh-render-windows/src/composed.rs`
currently calls `window_scale()` (`composed.rs:98-124`), which walks the
process's top-level windows with `EnumWindows`, picks the first visible one
and calls `GetDpiForWindow`. That is wrong for a component in a secondary
window on another monitor (or an embedded/hidden window), and it adds a
window-enumeration walk to every composed frame (tracked as the `win_scale`
stage in `presenter/stages.rs`).

### Upstream patch

`crates/nsh-platform-windows/src/compose.rs` — add one public field to the
already `#[non_exhaustive]` struct:

```diff
 #[derive(Debug, Clone, Copy, PartialEq)]
 #[non_exhaustive]
 pub struct Placement {
     ...
     /// The opacity it is drawn with (its own and its ancestors').
     pub alpha: f32,
+    /// Pixels per point of the window this placement is expressed in
+    /// (`DrawCx::scale`): the exact factor that converted the view's points
+    /// into `matrix`, `size`, `clip` and `radii` above. A component that
+    /// sizes a physical surface or a GPU worker uses this instead of
+    /// guessing the window's DPI.
+    pub scale: f32,
 }
```

`crates/nsh-platform-windows/src/render.rs` — populate it from the `s`
already in scope at line 398:

```diff
         Some(Placement {
             matrix,
             size: size_px,
             clip,
             radii: radii.map(|r| r * s),
             alpha: self.alpha,
+            scale: s,
         })
```

`crates/nsh-platform-windows/src/compose.rs` tests — add `scale: 1.0` to the
two by-value literals (`card()` around line 779 and
`places_bounds_at_the_translation` around line 877); the `..card()` literal
at line 861 inherits it unchanged. Only these three test literals exist
in-crate (in addition to `render.rs:430`;
`rg "Placement \{" crates/nsh-platform-windows/src` lists them). Because
`Placement` is
`#[non_exhaustive]`, out-of-crate callers cannot construct it literally, so
the field addition is source-compatible. Suggested assertions:

```rust
#[test]
fn a_placement_carries_the_scale_it_was_computed_with() {
    let p = Placement {
        scale: 1.25,
        ..card()
    };
    assert_eq!(p.scale, 1.25);
    assert_eq!(card().scale, 1.0);
}
```

### `nsh-render-windows` follow-up (already designed; applied after upstream)

`crates/nsh-render-windows/src/composed.rs` uses `at.scale` directly and
deletes the `EnumWindows` fallback and every import only it or `window_scale`
used (`HWND`, `LPARAM` and `BOOL` included):

```diff
-    windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, WAIT_OBJECT_0},
+    windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0},
@@
-    windows::Win32::System::Threading::{GetCurrentProcessId, WaitForSingleObject},
-    windows::Win32::UI::HiDpi::GetDpiForWindow,
-    windows::Win32::UI::WindowsAndMessaging::{
-        EnumWindows, GetWindowThreadProcessId, IsWindowVisible,
-    },
+    windows::Win32::System::Threading::WaitForSingleObject,
@@
-    windows::core::{BOOL, Error as WindowsError, IUnknown, Interface},
+    windows::core::{Error as WindowsError, IUnknown, Interface},
```

Delete `pub(crate) fn window_scale() -> f32` (currently lines 98-124 of
`composed.rs`) and replace its call in `ComposedPresenter::present_frame`:

```diff
         let scale_at = Instant::now();
-        let display_scale = window_scale();
+        // `Placement::scale` is the exact pixels-per-point factor DrawCx
+        // already applied to this window's placement, including the
+        // monitor's DPI — never another window's.
+        let display_scale = if at.scale.is_finite() && at.scale > 0.0 {
+            at.scale
+        } else {
+            1.0
+        };
```

`crates/nsh-render-windows/src/presenter/stages.rs:135` describes the `scale`
stage as "`window_scale`'s `EnumWindows` walk"; the follow-up updates that
comment (or removes the `scale` stage / `win_scale` CSV field, which stays
cheap but then measures only a field read — keep the field if the benchmark
CSV format is expected to remain stable). The drawn path in
`crates/nsh-render-windows/src/host.rs::draw` already reads the window's DPI
from its Direct2D context (`ID2D1DeviceContext::GetDpi`) and needs no change.

## Item 2: Per-view visibility across window minimize/hide

### Problem

On Windows a composed component (`NativeComponent::composed() == true`, which
includes the `nsh-render-windows` presenter) learns where its view was placed
through `NativeComponent::placed(Option<Placement>)`
(`crates/nsh-platform-windows/src/native.rs:189-191`). When a window is
minimized or hidden, `Surface::release_surface`
(`crates/nsh-platform-windows/src/surface.rs:1259-1281`) and
`app_window::release_surface`
(`crates/nsh-platform-windows/src/app_window.rs:825-847`) drop swap chains
and detach composition layers, but never clear the window's `composed` list.
No new frame paints while the window is hidden, so `placed(None)` is never
delivered: the component's visual stays in the composition tree and its
source believes the viewport is still visible.

Non-composed components (`composed() == false`, drawn into the window)
receive no placement at all, so they have no way to pause background work
when their window becomes unpaintable.

### Upstream patch

#### 1. Clearing composed placements on surface release

`crates/nsh-platform-windows/src/surface.rs` — in `Surface::release_surface`:

```diff
         swap.take();
         drop(swap);
         if let Some(base) = self.base.borrow().as_ref() {
             base.release_surfaces();
         }
-        if let Some(c) = self.composition() {
-            c.release_surfaces();
-        }
+        let composition = self.composition();
+        if let Some(c) = &composition {
+            c.release_surfaces();
+        }
+        // The window is no longer showing its composed items: deliver
+        // `placed(None)` to each composed component and take its visual out
+        // of the composition tree. The next paint places them again.
+        self.composed_placed(composition.as_deref(), Vec::new(), &[]);
         cancel_retry(self.hwnd(), &self.retry_count, &self.retry_armed);
```

`composed_placed` (`surface.rs:2098-2125`) replaces the window's `composed`
list with the empty list, so every old item's
`Hosted::compose_at_in(owner, None)` runs; `ComponentItem::compose_at_in`
(`native.rs:1028-1042`) calls `component.placed(None)`. Passing the
composition also calls `Composition::arrange(&[], &[])`, which removes the
visuals from the root and commits, so no stale component visual remains while
the window is hidden. On restore the next frame's `composed_placed` supplies
the placements again and delivers `placed(Some(..))`.

`crates/nsh-platform-windows/src/app_window.rs` — the same clear in
`release_surface(window)`, using the window's own composition:

```diff
     swap.take();
     drop(swap);
+    let native_composition = window.web.borrow().upgrade();
     if let Some(c) = window.composition.as_ref() {
         c.release_surfaces();
     }
-    if let Some(web) = window.web.borrow().upgrade() {
+    if let Some(web) = native_composition.as_ref() {
         web.release_surfaces();
     }
+    crate::surface::composed_placed(
+        window.hwnd,
+        &window.composed,
+        native_composition.as_deref(),
+        Vec::new(),
+        &[],
+    );
     crate::surface::cancel_retry(window.hwnd, &window.retry_count, &window.retry_armed);
```

The `WM_SIZE` minimize path and hidden/shown handlers already call
`release_surface` / `visibility_changed`; `destroy` clears `window.composed`
before releasing, so a closing window's component is not asked to hide after
it is gone.

#### 2. `NativeComponent::visibility_changed` and `ComponentItem::visible`

`crates/nsh-platform-windows/src/native.rs` — add a defaulted callback right
after `placed` on `NativeComponent` (`native.rs:140-253`):

```diff
     fn placed(&mut self, at: Option<crate::Placement>) {
         let _ = at;
     }

+    /// The window showing this component became visible and paintable
+    /// (`true`) or hidden/minimized (`false`). Unlike [`Self::placed`],
+    /// which only composed components receive, this reports the window's
+    /// own visibility so any component can pause background work while its
+    /// window is hidden. Called once per transition; components start
+    /// visible.
+    fn visibility_changed(&mut self, visible: bool) {
+        let _ = visible;
+    }
+
     /// Prop `name` changed (`None`: removed). Every prop the app set comes
     /// right after the component is made.
     fn set_prop(&mut self, name: &str, value: Option<&JsonValue>);
```

`ComponentItem` (`native.rs:837-867`) gains a visibility cell:

```diff
     placement: Placement,
     /// The component brings a visual ([`NativeComponent::composed`]).
     composes: Cell<bool>,
+    /// Whether the component was last told its window is visible
+    /// ([`NativeComponent::visibility_changed`]). Components start visible,
+    /// so the first visible notification is silent.
+    visible: Cell<bool>,
```

Initialize `visible: Cell::new(true)` in all three `ComponentItem` literals:
the production constructor in `native::create` (`native.rs:569-581`) and the
test helpers at `native.rs:1633` and `native.rs:1798`.

Add the transition helper on `ComponentItem`:

```rust
impl ComponentItem {
    /// Tells the component whether its window is visible and paintable,
    /// once per transition. Repeated hide/show notifications are idempotent.
    ///
    /// Leaves the recorded state untouched when the component has not been
    /// installed yet or is borrowed by app code right now (a prop/command
    /// callback may re-enter the surface): the component is brought in line
    /// when it is installed (`native::component`) or on the next transition.
    pub(crate) fn set_visible(&self, visible: bool) {
        if self.visible.get() == visible {
            return;
        }
        let Ok(mut slot) = self.component.try_borrow_mut() else {
            return;
        };
        let Some(mut component) = slot.take() else {
            return;
        };
        drop(slot);
        self.visible.set(visible);
        component.visibility_changed(visible);
        *self.component.borrow_mut() = Some(component);
    }
}
```

A component constructed while its window is already hidden starts visible,
so `native::component` (`native.rs:648-677`) must catch it up from
`item.visible` before installing it:

```diff
-    let made = factory(ComponentContext {
+    let mut made = factory(ComponentContext {
         id: view.id(),
         control,
         surface: surface.key(),
         ui: surface.ui_thread(),
     });
@@
     item.composes.set(made.composed());
+    // A component made while its window is hidden starts visible; tell it
+    // the hide it missed before installing it.
+    if !item.visible.get() {
+        made.visibility_changed(false);
+    }
     *item.component.borrow_mut() = Some(made);
```

Add a crate helper in `native.rs` that routes a window's paintability to the
components hosted in that window:

```rust
/// Reports `owner`'s paintable state to every component whose view shows
/// in it. Called after the surface/window visibility state changes; the
/// `ComponentItem::visible` cell keeps repeated calls idempotent.
pub(crate) fn visibility_changed(surface: &Surface, owner: HWND, visible: bool) {
    let Ok(hosts) = surface.native.hosts.try_borrow() else {
        return;
    };
    let items: Vec<Rc<ComponentItem>> = hosts
        .values()
        .filter_map(Host::component)
        .collect();
    drop(hosts);
    for item in items {
        let in_owner = item
            .view
            .upgrade()
            .or_else(|| view_of(surface, item.id))
            .is_some_and(|view| crate::app_window::hwnd_showing(surface, &view) == owner);
        if in_owner {
            item.set_visible(visible);
        }
    }
}
```

Wire it at the two places that already compute a window's paintability:

- `crates/nsh-platform-windows/src/surface.rs` —
  `Surface::visibility_changed` (`surface.rs:1303`) computes
  `let paintable = crate::window::is_paintable(hwnd);`; call
  `crate::native::visibility_changed(self, hwnd, paintable);` after the
  `release_surface`/`request_paint` branch so the hide ordering is
  `placed(None)` then `visibility_changed(false)`.
- `crates/nsh-platform-windows/src/app_window.rs` — `sync_visibility`
  (`app_window.rs:793-820`) already loops every opened app window and reads
  `is_paintable(w.hwnd)`. While borrowing `surface.windows`, collect
  `(w.hwnd, paintable)` for each opened window. After `drop(windows)`, run
  the existing `for window in to_release { release_surface(&window); }` and
  `for window in to_invalidate { invalidate(&window); }` loops first, then
  call `crate::native::visibility_changed(surface, hwnd, paintable)` for
  each collected window. Running those loops first guarantees
  `placed(None)` (from `release_surface`) always precedes
  `visibility_changed(false)` on secondary windows too. (Do not call it
  while `surface.windows` is borrowed: `hwnd_showing` reads that list.)

Suggested upstream tests: add `visible: Cell::new(true)` to the `native.rs`
test helper (`item` at line 1633) and a test component recording
`visibility_changed` calls that asserts `set_visible(true)` on a fresh item is
silent, `set_visible(false)` calls once, repeated `false` is silent, and
`set_visible(true)` calls once; in `surface.rs` add a test that
`release_surface` on a hidden window delivers `placed(None)` to a composed
component and clears its visual from the composition; update the `Placement`
test literals from Item 1.

### What is already wired on the `nsh-render-windows` side

No changes to `vendor/nsh` are made in this repository. On this side,
`crates/nsh-render-windows/src/host.rs` already implements the consumer half:

- `WindowsHost::placed(&mut self, at: Option<Placement>)` treats
  `Some(at)` as visible and `None` as hidden. It forwards visibility
  transitions to the attached view through
  `SourceView::set_visible(visible)` only when `reported_visible` changes
  (a `Cell<bool>` initialized `true`, matching a fresh view's visible
  default; `report_visibility` is idempotent, and `ensure_worker` applies an
  earlier hide to a view attached afterwards via `sync_visibility`).
- `WindowsHost::placed` refreshes the domain clock's `last_draw` timestamp
  only when `at.is_some()`, so a hidden/minimized composed viewport stops
  keeping the clock thread ticking.
- `ComposedPresenter::present` receives `Some(at)` and `ComposedPresenter::hide`
  receives `None`. Once upstream Item 2 clears composed placements in
  `release_surface`, minimize/hide delivers `placed(None)` and restore's next
  paint delivers `placed(Some(..))`; the wgpu worker's `WgpuHandle::set_visible`
  then stops ticks and rendering for that view while its siblings continue.
- Once upstream Item 1 lands, `crates/nsh-render-windows/src/composed.rs`
  replaces `window_scale()` with `at.scale` as shown above, removing the
  per-frame `EnumWindows` walk and honoring each window's own monitor DPI.

When upstream also accepts the `NativeComponent::visibility_changed` callback,
`WindowsHost` can implement it (forwarding the same `reported_visible`
transition) for completeness; the composed `placed(None)` path already covers
the presenter's per-view hide, while the callback enables non-composed
native components to pause background work as well.
