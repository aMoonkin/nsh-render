//! A pushing source's outlet credits follow the pool the domain builds.
//!
//! The outlet is created by the platform host before any worker draws, so
//! its credit depth must come from the same option the worker builds its
//! target pool from. This builds a domain at six slots and asserts the
//! outlet the host would hand a pushing source offers six credits.

use std::sync::Arc;

use nsh_render_core::{FrameOutlet, FrameSink, RenderError, Renderer as _, SourceCapabilities};
use nsh_render_runtime::{Runtime as _, RuntimeSource};
use nsh_render_wgpu::{
    WgpuContext, WgpuDeviceDomain, WgpuOptions, WgpuRuntime, WgpuScene, WgpuTarget,
};

/// A scene the credit test never drives: creating the domain is enough, no
/// frame is ever rendered.
struct IdleScene;

impl WgpuScene for IdleScene {
    fn setup(&mut self, _cx: &WgpuContext) -> Result<(), RenderError> {
        Ok(())
    }

    fn render(
        &mut self,
        _cx: &WgpuContext,
        _target: &mut WgpuTarget<'_>,
    ) -> Result<(), RenderError> {
        Ok(())
    }
}

#[test]
fn a_pushing_sources_credits_follow_the_domains_pool_depth() {
    let domain = WgpuDeviceDomain::new(
        WgpuOptions::default()
            .with_slots(6)
            .expect("six slots is in range"),
    );
    assert_eq!(domain.pool_slots(), 6, "the domain builds its pool at six");

    let runtime = WgpuRuntime::<IdleScene>::new(domain);
    assert_eq!(
        runtime.pool_slots(),
        6,
        "the runtime reports the same depth"
    );
    assert!(
        runtime.reports_frame_stats(),
        "the workers emit the authoritative per-frame stats"
    );

    let source = RuntimeSource::new(runtime, SourceCapabilities::default(), || IdleScene);
    assert_eq!(
        source.outlet_credits(),
        6,
        "the renderer tells the host the pool's depth"
    );

    // What a platform host builds for a pushing source.
    let sink: FrameSink = Arc::new(|_delivery| {});
    let outlet = FrameOutlet::with_credits(sink, source.outlet_credits());
    assert_eq!(outlet.credits(), 6, "the outlet offers the pool's depth");
}
