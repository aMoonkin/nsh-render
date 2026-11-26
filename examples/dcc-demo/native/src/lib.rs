//! Native registration for the TSX DCC example. Layout and controls live in
//! `App.tsx`; this crate owns only scenes and rendering resources.

mod hosts;
mod protocol;
mod scene;

use nsh_core::prelude::*;
#[cfg(not(target_arch = "wasm32"))]
use nsh_render::backend::{TargetPreference, WgpuDeviceDomain, WgpuOptions};
#[cfg(target_os = "windows")]
use nsh_render::wgpu;

/// The crate's UI set, which `App.tsx` imports as `dcc-demo/native`. On
/// native platforms it registers nothing to render: the viewport is
/// declared with `nativeComponent("dcc.viewport")` below. On the web there
/// are no native components, so the set exports the `WebHost` class, which
/// renders the same scene through WebGPU and `<Canvas>`.
#[native_module("dcc-demo/native")]
fn native(registry: &mut Registry) {
    registry.class::<hosts::WebHost>();
}

/// Registers the viewport on every generated macOS AppView. Both viewport
/// elements share this domain's Device/Queue and typed GPU resource cache.
#[native_components(macos)]
fn components(components: &nsh_platform_macos::Components) {
    // Requesting 4x MSAA exercises the negotiation path in a real app: MSAA
    // is not implemented yet, so the domain grants 1x and each viewport
    // reports the downgrade once as `targetChanged` (shown in STATUS).
    let domain = WgpuDeviceDomain::new(WgpuOptions {
        target: TargetPreference {
            sample_count: 4,
            ..Default::default()
        },
        ..Default::default()
    });
    nsh_render::native::register_wgpu(
        components,
        protocol::COMPONENT,
        domain,
        hosts::NativeHost::default,
    );
}

/// Registers the viewport on every generated Windows AppView: the same
/// scene and the same options as the macOS registration, presented as
/// Direct2D bitmaps.
#[cfg(target_os = "windows")]
#[native_components(windows)]
fn components(components: &nsh_platform_windows::Components) {
    // The same 4x MSAA request as on macOS: granted as 1x and reported
    // once per viewport as `targetChanged`.
    let domain = WgpuDeviceDomain::new(WgpuOptions {
        // The host composes with Direct3D 11 and Direct2D: only a D3D12
        // device can share textures with it, so the domain never falls
        // back to Vulkan here.
        backends: wgpu::Backends::DX12,
        target: TargetPreference {
            sample_count: 4,
            ..Default::default()
        },
        ..Default::default()
    });
    nsh_render::native::register_wgpu(
        components,
        protocol::COMPONENT,
        domain,
        hosts::NativeHost::default,
    );
}
