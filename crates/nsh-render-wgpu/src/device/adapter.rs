//! Adapter identity, selection and device creation.
//!
//! A software (CPU) adapter is refused by default: production hosts must not
//! silently land on one. The diagnostic environment opt-in
//! `NSH_RENDER_ALLOW_SOFTWARE=1` (or `true`, case-insensitive) enables
//! software adapters for the process when a headless host or GPU CI run has
//! no hardware adapter, logging one warning. It never changes
//! [`WgpuOptions::default`]'s strict default.

use nsh_render_core::RenderError;

use crate::capabilities::TargetSupport;
use crate::device::SharedDevice;
use crate::device::options::WgpuOptions;

pub use nsh_render_core::AdapterLuid;

/// The environment variable that opts a process into software adapters.
const ALLOW_SOFTWARE_ENV: &str = "NSH_RENDER_ALLOW_SOFTWARE";

/// Whether `NSH_RENDER_ALLOW_SOFTWARE` enables software adapters. Read once
/// per process; `"1"` or `"true"` (case-insensitive) enables it and logs a
/// single warning.
fn allow_software_from_env() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        let value = std::env::var_os(ALLOW_SOFTWARE_ENV);
        let enabled = parse_allow_software(value.as_deref().and_then(|value| value.to_str()));
        if enabled {
            log::warn!(
                "{ALLOW_SOFTWARE_ENV} is set: allowing a software wgpu adapter for this process"
            );
        }
        enabled
    })
}

/// Parses the software-adapter opt-in: `"1"` or `"true"`, case-insensitive.
fn parse_allow_software(value: Option<&str>) -> bool {
    value.is_some_and(|value| value.eq_ignore_ascii_case("1") || value.eq_ignore_ascii_case("true"))
}

/// Creates the domain's next device on `pin`, if any.
pub(super) fn create_device(
    options: &WgpuOptions,
    pin: Option<AdapterLuid>,
) -> Result<SharedDevice, RenderError> {
    let allow_software_adapter = options.allow_software_adapter || allow_software_from_env();
    let mut effective = options.clone();
    effective.allow_software_adapter = allow_software_adapter;
    let options = &effective;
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
    // The formats the target can render are a property of the adapter, so
    // they are probed before any device is created.
    let support = TargetSupport::probe(&adapter);
    let required_limits = options
        .required_limits
        .clone()
        .using_resolution(adapter.limits());
    // GPU profiling is opportunistic: ask for the timestamp features the
    // adapter really has, and create the device without them when it has
    // none. A missing feature must never fail device creation.
    let timestamp_features = wgpu::Features::TIMESTAMP_QUERY
        | wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS
        | wgpu::Features::TIMESTAMP_QUERY_INSIDE_PASSES;
    let timestamps = timestamp_features & adapter.features();
    let required_features = options.required_features | timestamps;
    if !timestamps.contains(wgpu::Features::TIMESTAMP_QUERY)
        || !timestamps.contains(wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS)
    {
        log::debug!("the adapter does not grant GPU frame timestamps");
    }
    let desc = wgpu::DeviceDescriptor {
        label: Some("nsh-render shared device"),
        required_features,
        required_limits,
        memory_hints: wgpu::MemoryHints::MemoryUsage,
        ..Default::default()
    };
    #[cfg(target_os = "linux")]
    let opened = match open_linux_vulkan_device(&adapter, &desc) {
        Some(pair) => Ok(pair),
        None => pollster::block_on(adapter.request_device(&desc)).map_err(|error| {
            RenderError::unavailable(format!("cannot create a wgpu device: {error}"))
        }),
    };
    #[cfg(not(target_os = "linux"))]
    let opened = pollster::block_on(adapter.request_device(&desc))
        .map_err(|error| RenderError::unavailable(format!("cannot create a wgpu device: {error}")));
    let (device, queue) = opened?;
    // A worker can be in the middle of recording a frame when the device is
    // destroyed (a loss, or the domain's diagnostic). Creating a resource on
    // that dead device then reports an uncaptured validation error — which
    // wgpu's default handler turns into a panic of the worker thread, so the
    // bounded recovery never runs. Log it instead: the frame is abandoned,
    // the loss check after recording restarts the generation, and every
    // unexpected error still reaches the log.
    device.on_uncaptured_error(std::sync::Arc::new(|error| {
        log::error!("wgpu reported an uncaptured error: {error}");
    }));
    let adapter_luid = verify_device_adapter(&device, pin)?;
    Ok(SharedDevice {
        device: std::sync::Arc::new(device),
        queue: std::sync::Arc::new(queue),
        adapter: adapter.get_info(),
        adapter_luid,
        support,
        // Assigned by `acquire`, which owns generation accounting.
        generation: 0,
        #[cfg(target_os = "linux")]
        submit_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
    })
}

/// The optional Linux Vulkan extensions the renderer uses when the adapter
/// advertises them (promoted Vulkan 1.1 dependencies included).
#[cfg(target_os = "linux")]
fn linux_extra_extensions(hal: &wgpu::hal::vulkan::Adapter) -> Vec<&'static std::ffi::CStr> {
    let caps = hal.physical_device_capabilities();
    let api_version = caps
        .properties()
        .api_version
        .min(hal.shared_instance().instance_api_version());
    let mut extra: Vec<&'static std::ffi::CStr> = Vec::new();
    if api_version < ash::vk::API_VERSION_1_1 {
        return extra;
    }
    if caps.supports_extension(ash::khr::external_semaphore_fd::NAME) {
        extra.push(ash::khr::external_semaphore_fd::NAME);
    }
    if caps.supports_extension(ash::ext::queue_family_foreign::NAME) {
        extra.push(ash::ext::queue_family_foreign::NAME);
    }
    if caps.supports_extension(ash::ext::image_drm_format_modifier::NAME) {
        let modifier = ash::ext::image_drm_format_modifier::NAME;
        if api_version >= ash::vk::API_VERSION_1_2 {
            extra.push(modifier);
        } else {
            // Vulkan 1.1 already includes VK_KHR_bind_memory2 and
            // VK_KHR_sampler_ycbcr_conversion; only
            // VK_KHR_image_format_list is not core until 1.2.
            let deps = [ash::khr::image_format_list::NAME];
            if deps.iter().all(|dep| caps.supports_extension(dep)) {
                for dep in deps {
                    extra.push(dep);
                }
                extra.push(modifier);
            }
        }
    }
    extra
}

/// Opens the adapter through `wgpu-hal` with the optional Linux extensions
/// enabled, returning `None` on any non-Vulkan backend or failure so the
/// caller falls back to the default `request_device`.
///
/// The direct HAL path bypasses `wgpu-core`'s feature/limit validation, so
/// this pre-checks the same conditions and returns `None` when they fail,
/// letting `adapter.request_device(&desc)` report the standard error.
#[cfg(target_os = "linux")]
fn open_linux_vulkan_device(
    adapter: &wgpu::Adapter,
    desc: &wgpu::DeviceDescriptor<'_>,
) -> Option<(wgpu::Device, wgpu::Queue)> {
    if !adapter.features().contains(desc.required_features) {
        return None;
    }
    if desc
        .required_features
        .intersects(wgpu::Features::all_experimental_mask())
        && !desc.experimental_features.is_enabled()
    {
        return None;
    }
    if !desc.required_limits.check_limits(&adapter.limits()) {
        return None;
    }
    // SAFETY: the HAL guard is held until the device has been created from
    // the adapter; it only inspects the actual backend type.
    let guard = unsafe { adapter.as_hal::<wgpu::hal::api::Vulkan>() }?;
    let extra = linux_extra_extensions(&guard);
    if extra.is_empty() {
        log::debug!(
            "nsh-render-wgpu: no optional Linux Vulkan extensions available; using wgpu's device"
        );
        return None;
    }
    // SAFETY: every added name comes from the adapter's advertised
    // extensions (with the promoted Vulkan 1.1 dependencies checked), and
    // the callback only adds extensions, never removes them.
    let opened = match unsafe {
        guard.open_with_callback(
            desc.required_features,
            &desc.required_limits,
            &desc.memory_hints,
            Some(Box::new(move |args| {
                for extension in &extra {
                    if !args.extensions.contains(extension) {
                        args.extensions.push(*extension);
                    }
                }
            })),
        )
    } {
        Ok(opened) => opened,
        Err(error) => {
            log::debug!(
                "nsh-render-wgpu: opening the Vulkan device with optional extensions failed: \
                 {error}; falling back to wgpu's device"
            );
            return None;
        }
    };
    // SAFETY: the device was opened from this adapter and the descriptor
    // describes the same required features the HAL device was opened with.
    let created = unsafe { adapter.create_device_from_hal::<wgpu::hal::api::Vulkan>(opened, desc) };
    drop(guard);
    match created {
        Ok(pair) => Some(pair),
        Err(error) => {
            log::debug!(
                "nsh-render-wgpu: opening the Vulkan device with optional extensions failed: \
                 {error}"
            );
            None
        }
    }
}

/// The default adapter selection, without a pin.
fn request_adapter(
    instance: &wgpu::Instance,
    options: &WgpuOptions,
) -> Result<wgpu::Adapter, RenderError> {
    let primary = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: options.power_preference,
        ..Default::default()
    }));
    match primary {
        Ok(adapter) => Ok(adapter),
        Err(error) if options.allow_software_adapter => {
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: options.power_preference,
                force_fallback_adapter: true,
                compatible_surface: None,
            }))
            .map_err(|fallback| {
                RenderError::unavailable(format!(
                    "no wgpu adapter: {error}; software fallback failed: {fallback}"
                ))
            })
        }
        Err(error) => Err(RenderError::unavailable(format!(
            "no wgpu adapter: {error}"
        ))),
    }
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
    // On software-only Windows hosts (such as headless CI VMs running WARP),
    // hardware enumeration may omit the fallback software adapter. Probe it
    // explicitly when software adapters are allowed, still requiring an exact
    // LUID match so a shared texture can never cross adapters.
    if options.allow_software_adapter
        && let Ok(fallback) =
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: options.power_preference,
                force_fallback_adapter: true,
                compatible_surface: None,
            }))
        && windows_adapter_luid(&fallback) == Some(luid)
    {
        return Ok(fallback);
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

#[cfg(test)]
mod tests {
    use super::parse_allow_software;

    #[test]
    fn the_software_adapter_opt_in_accepts_one_or_true_case_insensitively() {
        for value in ["1", "true", "TRUE", "True", "tRuE"] {
            assert!(
                parse_allow_software(Some(value)),
                "{value:?} enables software adapters"
            );
        }
        for value in [
            None,
            Some(""),
            Some("0"),
            Some("false"),
            Some("yes"),
            Some("1 "),
        ] {
            assert!(
                !parse_allow_software(value),
                "{value:?} keeps the strict default"
            );
        }
    }
}
