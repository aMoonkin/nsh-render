//! The GTK widget one viewport renders into: a leaf widget that snapshots
//! its latest `GdkTexture` across its allocation.

use std::cell::{Cell, RefCell};

use nsh_platform_linux::gtk4::{
    self as gtk, gdk, glib, graphene, prelude::*, subclass::prelude::*,
};

type ResizeCallback = Box<dyn Fn(i32, i32, f64)>;

/// What the widget owns: the latest frame's texture and the last allocation
/// reported to the host.
mod imp {
    use super::*;

    pub(crate) struct RenderWidget {
        pub(crate) texture: RefCell<Option<gdk::Texture>>,
        pub(crate) size: Cell<(i32, i32)>,
        pub(crate) last_scale: Cell<f64>,
        pub(crate) on_resize: RefCell<Option<ResizeCallback>>,
        pub(crate) scale_signal:
            RefCell<Option<(glib::WeakRef<gdk::Surface>, glib::SignalHandlerId)>>,
    }

    impl Default for RenderWidget {
        fn default() -> Self {
            Self {
                texture: RefCell::new(None),
                size: Cell::new((0, 0)),
                last_scale: Cell::new(1.0),
                on_resize: RefCell::new(None),
                scale_signal: RefCell::new(None),
            }
        }
    }

    impl RenderWidget {
        /// The surface's scale, fractional scales included, falling back to
        /// the widget's integer scale factor before realization.
        pub(crate) fn current_scale(obj: &super::RenderWidget) -> f64 {
            obj.native()
                .and_then(|native| native.surface())
                .map_or_else(|| f64::from(obj.scale_factor()), |surface| surface.scale())
        }

        fn notify_resize(&self, width: i32, height: i32, scale: f64) {
            let previous = self.size.replace((width, height));
            let previous_scale = self.last_scale.replace(scale);
            if let Some(resized) = &*self.on_resize.borrow()
                && (previous != (width, height) || previous_scale != scale)
            {
                resized(width, height, scale);
            }
        }

        /// Re-reports the allocation when the surface scale changed without
        /// a size allocation (a fractional-scale change, for example).
        pub(crate) fn report_scale(&self) {
            let (width, height) = self.size.get();
            let scale = Self::current_scale(&self.obj());
            self.notify_resize(width, height, scale);
        }

        pub(crate) fn disconnect_scale_signal(&self) {
            if let Some((surface, handler)) = self.scale_signal.borrow_mut().take()
                && let Some(surface) = surface.upgrade()
            {
                surface.disconnect(handler);
            }
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for RenderWidget {
        const NAME: &'static str = "NshRenderLinuxWidget";
        type Type = super::RenderWidget;
        type ParentType = gtk::Widget;
        type Interfaces = (gtk::Accessible,);
    }

    impl ObjectImpl for RenderWidget {}

    impl AccessibleImpl for RenderWidget {}

    impl WidgetImpl for RenderWidget {
        fn measure(&self, _orientation: gtk::Orientation, _for_size: i32) -> (i32, i32, i32, i32) {
            // The NshView places this widget at the frame the core laid out;
            // its own measurement is never used.
            (0, 0, -1, -1)
        }

        fn size_allocate(&self, width: i32, height: i32, _baseline: i32) {
            let scale = Self::current_scale(&self.obj());
            self.notify_resize(width, height, scale);
        }

        fn realize(&self) {
            self.disconnect_scale_signal();
            self.parent_realize();
            let obj = self.obj();
            if let Some(surface) = obj.native().and_then(|native| native.surface()) {
                let weak = obj.downgrade();
                let handler = surface.connect_scale_notify(move |_surface| {
                    if let Some(obj) = weak.upgrade() {
                        obj.imp().report_scale();
                    }
                });
                self.scale_signal
                    .replace(Some((surface.downgrade(), handler)));
            }
        }

        fn unrealize(&self) {
            self.disconnect_scale_signal();
            self.parent_unrealize();
        }

        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let Some(texture) = self.texture.borrow().clone() else {
                return;
            };
            let (width, height) = self.size.get();
            if width <= 0 || height <= 0 {
                return;
            }
            snapshot.append_texture(
                &texture,
                &graphene::Rect::new(0.0, 0.0, width as f32, height as f32),
            );
        }
    }
}

glib::wrapper! {
    pub(crate) struct RenderWidget(ObjectSubclass<imp::RenderWidget>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl RenderWidget {
    pub(crate) fn new() -> Self {
        let widget: Self = glib::Object::new();
        widget.set_hexpand(true);
        widget.set_vexpand(true);
        widget.set_overflow(gtk::Overflow::Hidden);
        widget.set_focusable(true);
        widget.set_focus_on_click(true);
        widget.set_can_target(true);
        widget.connect_scale_factor_notify(|widget| widget.imp().report_scale());
        widget
    }

    /// Shows `texture` on the next snapshot and returns the previous
    /// texture so the caller can drop it after releasing its own borrows.
    pub(crate) fn set_texture(&self, texture: gdk::Texture) -> Option<gdk::Texture> {
        let previous = self.imp().texture.replace(Some(texture));
        self.queue_draw();
        previous
    }

    /// Releases the displayed texture (teardown), returning it so the
    /// caller can drop it after releasing its own borrows.
    pub(crate) fn clear_texture(&self) -> Option<gdk::Texture> {
        let previous = self.imp().texture.replace(None);
        self.queue_draw();
        previous
    }

    /// The texture currently displayed, if any.
    pub(crate) fn texture(&self) -> Option<gdk::Texture> {
        self.imp().texture.borrow().clone()
    }

    /// Registers the callback for each allocation or scale change.
    pub(crate) fn set_on_resize(&self, f: impl Fn(i32, i32, f64) + 'static) {
        self.imp().on_resize.replace(Some(Box::new(f)));
    }

    #[cfg(test)]
    pub(crate) fn has_texture(&self) -> bool {
        self.texture().is_some()
    }
}
