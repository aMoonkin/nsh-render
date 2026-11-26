//! Adapter identity, selection and device creation.

use nsh_render_core::RenderError;

use crate::device::SharedDevice;
use crate::device::options::WgpuOptions;

/// A Windows display adapter's Locally Unique Identifier: the per-boot
/// identity DXGI, D3D11 and D3D12 all agree on. A presenter that shares GPU
/// objects with the host (a D3D12 texture the host's D3D11 device opens by
/// its NT handle) only works when both devices run on the same adapter, so
/// the host's LUID pins the domain's adapter selection: no match is an
/// error, never a silent move to another GPU.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct AdapterLuid {
    /// The high 32 bits of the LUID (the Win32 `LUID::HighPart`, as bits).
    pub high: u32,
    /// The low 32 bits of the LUID (the Win32 `LUID::LowPart`).
    pub low: u32,
}

impl AdapterLuid {
    /// A LUID from its two halves; the signed Win32 `HighPart` is passed as
    /// its bit pattern (`as u32`).
    pub fn new(high: u32, low: u32) -> Self {
        Self { high, low }
    }
}

/// Creates the domain's next device on `pin`, if any.
pub(super) fn create_device(
    options: &WgpuOptions,
    pin: Option<AdapterLuid>,
) -> Result<SharedDevice, RenderError> {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: options.backends,
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    });
    let adapter = select_adapter(&instance, options, pin)?;
    if !options.allow_software_adapter && adapter.get_info().device_type == wgpu::DeviceType::Cpu {
        return Err(RenderError::unavailable(
            "only a software wgpu adapter is available",
        ));
    }
    let required_limits = options
        .required_limits
        .clone()
        .using_resolution(adapter.limits());
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        label: Some("nsh-render shared device"),
        required_features: options.required_features,
        required_limits,
        memory_hints: wgpu::MemoryHints::MemoryUsage,
        ..Default::default()
    }))
    .map_err(|error| RenderError::unavailable(format!("cannot create a wgpu device: {error}")))?;
    let adapter_luid = verify_device_adapter(&device, pin)?;
    Ok(SharedDevice {
        device: std::sync::Arc::new(device),
        queue: std::sync::Arc::new(queue),
        adapter: adapter.get_info(),
        adapter_luid,
        // Assigned by `acquire`, which owns generation accounting.
        generation: 0,
    })
}

/// The default adapter selection, without a pin.
fn request_adapter(
    instance: &wgpu::Instance,
    options: &WgpuOptions,
) -> Result<wgpu::Adapter, RenderError> {
    pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: options.power_preference,
        ..Default::default()
    }))
    .map_err(|error| RenderError::unavailable(format!("no wgpu adapter: {error}")))
}

/// Picks the adapter for a new device. Without a pin this is wgpu's usual
/// selection. With one the adapters of the configured backends are
/// enumerated and the one whose DXGI LUID matches exactly is taken; no
/// match is an error — never a silent move to another GPU, which a
/// cross-API shared texture could never reach.
#[cfg(target_os = "windows")]
fn select_adapter(
    instance: &wgpu::Instance,
    options: &WgpuOptions,
    pin: Option<AdapterLuid>,
) -> Result<wgpu::Adapter, RenderError> {
    let Some(luid) = pin else {
        return request_adapter(instance, options);
    };
    for adapter in pollster::block_on(instance.enumerate_adapters(options.backends)) {
        if windows_adapter_luid(&adapter) == Some(luid) {
            return Ok(adapter);
        }
    }
    Err(RenderError::unavailable(format!(
        "no wgpu adapter matches the host adapter's LUID {luid:?}"
    )))
}

/// Off Windows an adapter LUID means nothing (only the Windows presenter
/// ever sets one): log once and take the default path, so a cross-platform
/// application can pass its Windows pin unconditionally.
#[cfg(not(target_os = "windows"))]
fn select_adapter(
    instance: &wgpu::Instance,
    options: &WgpuOptions,
    pin: Option<AdapterLuid>,
) -> Result<wgpu::Adapter, RenderError> {
    if pin.is_some() {
        static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            log::warn!("an adapter LUID pin is honored only on Windows; using the default adapter");
        }
    }
    request_adapter(instance, options)
}

/// The DXGI LUID of a wgpu adapter, if it is a D3D12 one. Only a D3D12
/// adapter can match a pin: a Vulkan device cannot share an NT handle with
/// the host's D3D11 device.
#[cfg(target_os = "windows")]
fn windows_adapter_luid(adapter: &wgpu::Adapter) -> Option<AdapterLuid> {
    // SAFETY: the HAL guard lives until the LUID (a plain value) is read.
    let hal = unsafe { adapter.as_hal::<wgpu::hal::api::Dx12>() }?;
    // `DxgiAdapter` derefs to `IDXGIAdapter3`, whose parent chain has
    // `GetDesc1`.
    // SAFETY: a COM call on the live adapter.
    let desc = unsafe { hal.raw_adapter().GetDesc1() }.ok()?;
    Some(AdapterLuid::new(
        desc.AdapterLuid.HighPart as u32,
        desc.AdapterLuid.LowPart,
    ))
}

/// The LUID of the adapter a freshly created device landed on, and a check
/// that it is the pinned one: a D3D12 device created from a matched adapter
/// must agree, and a disagreement means the selection did not hold.
#[cfg(target_os = "windows")]
fn verify_device_adapter(
    device: &wgpu::Device,
    pin: Option<AdapterLuid>,
) -> Result<Option<AdapterLuid>, RenderError> {
    // SAFETY: the HAL guard lives until the LUID (a plain value) is read.
    let luid = unsafe { device.as_hal::<wgpu::hal::api::Dx12>() }.map(|hal| {
        // SAFETY: a plain getter on the live device.
        let luid = unsafe { hal.raw_device().GetAdapterLuid() };
        AdapterLuid::new(luid.HighPart as u32, luid.LowPart)
    });
    if let (Some(pinned), Some(actual)) = (pin, luid)
        && pinned != actual
    {
        return Err(RenderError::unavailable(format!(
            "the device landed on adapter {actual:?}, not the pinned {pinned:?}"
        )));
    }
    Ok(luid)
}

/// Off Windows there is no adapter LUID to report or verify.
#[cfg(not(target_os = "windows"))]
fn verify_device_adapter(
    _device: &wgpu::Device,
    _pin: Option<AdapterLuid>,
) -> Result<Option<AdapterLuid>, RenderError> {
    Ok(None)
}
