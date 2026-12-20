//! The neutral scene vocabulary renders the same picture on wgpu and on the
//! software backend.
//!
//! Both runtimes drive the exact same `nsh_render_scene` draw list
//! (the phase-B cube-on-a-grid fixture, shared by path with the software
//! golden test) through their real host interface. The images are compared per
//! pixel within a tolerance: the two rasterisers differ at triangle edges
//! and on line coverage, so this is not a hash equality test.

use std::{
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};

use nsh_render_core::{EventSink, FrameOutlet, FrameSink, RenderEvent};
use nsh_render_cpu::CpuRuntime;
use nsh_render_runtime::{RenderOptions, Runtime as _, ViewHandle};
use nsh_render_wgpu::{NeutralScene, WgpuDeviceDomain, WgpuOptions, WgpuRuntime};

#[path = "../../nsh-render-cpu/tests/support/scene.rs"]
mod fixture;

use fixture::{CubeOnGrid, SIZE};

/// The per-channel tolerance between the two rasterisers.
const TOLERANCE: u8 = 24;

/// The fraction of pixels that must be within tolerance.
const REQUIRED_COVERAGE: f64 = 0.90;

#[test]
fn the_neutral_scene_renders_the_same_on_both_backends() {
    let software = render_on_cpu();
    let Some(wgpu) = render_on_wgpu() else {
        println!("skipped: the presented DMA-BUF memory is not CPU-mappable");
        return;
    };
    assert_eq!(
        software.len(),
        (SIZE.width * SIZE.height * 4) as usize,
        "the software frame is complete"
    );
    assert_eq!(
        wgpu.len(),
        software.len(),
        "both backends deliver the same extent"
    );

    let total = software.len() / 4;
    let mut within = 0_usize;
    let mut difference_sum = 0_u64;
    let mut worst = 0_u8;
    let mut worst_at = (0_usize, 0_usize);
    for (index, (software, wgpu)) in software
        .as_chunks::<4>()
        .0
        .iter()
        .zip(wgpu.as_chunks::<4>().0)
        .enumerate()
    {
        let difference = (0..4)
            .map(|channel| software[channel].abs_diff(wgpu[channel]))
            .max()
            .unwrap_or(0);
        if difference <= TOLERANCE {
            within += 1;
        }
        if difference > worst {
            worst = difference;
            worst_at = (index % SIZE.width as usize, index / SIZE.width as usize);
        }
        difference_sum += u64::from(difference);
    }
    let coverage = within as f64 / total as f64;
    let mean = difference_sum as f64 / total as f64;
    eprintln!(
        "parity: {:.2}% of pixels within {TOLERANCE}, mean {mean:.3}, worst {worst} at {worst_at:?}",
        coverage * 100.0,
    );
    assert!(
        coverage >= REQUIRED_COVERAGE,
        "only {coverage:.4} of pixels agree within {TOLERANCE} (mean {mean:.3}, \
         worst {worst} at {worst_at:?})",
    );
    assert!(
        mean <= 8.0,
        "the backends differ by {mean:.3} on average (worst {worst} at {worst_at:?})"
    );
}

/// Renders the fixture through the real wgpu runtime and reads the pixels
/// of the presented frame.
fn render_on_wgpu() -> Option<Vec<u8>> {
    let domain = WgpuDeviceDomain::new(WgpuOptions {
        allow_software_adapter: true,
        ..Default::default()
    });
    let runtime = WgpuRuntime::<NeutralScene<CubeOnGrid>>::neutral(domain.clone());
    let (tx, rx) = mpsc::channel();
    let frames: FrameSink = Arc::new(move |delivery| {
        let _ = tx.send(read_pixels(delivery));
    });
    let errors = Arc::new(Mutex::new(Vec::new()));
    let events: EventSink = {
        let errors = errors.clone();
        Arc::new(move |event| {
            if let RenderEvent::Error(error) = event {
                errors
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .push(error);
            }
        })
    };
    let handle = runtime.spawn(
        NeutralScene::new(CubeOnGrid::new()),
        FrameOutlet::new(frames),
        events,
    );
    handle.resize(SIZE);
    handle.set_scale_factor(1.0);
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut now = 0.0_f64;
    let pixels = loop {
        now += 1.0 / 60.0;
        domain.tick(now, 1.0 / 60.0);
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(Ok(Some(pixels))) => break pixels,
            Ok(Ok(None)) => {
                handle.shutdown();
                return None;
            }
            Ok(Err(error)) => panic!("the wgpu backend delivered no usable frame: {error}"),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if Instant::now() >= deadline {
                    let errors = errors.lock().unwrap_or_else(|poison| poison.into_inner());
                    panic!("no wgpu frame within 20 s; errors: {errors:?}");
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                panic!("the wgpu worker stopped without a frame")
            }
        }
    };
    handle.shutdown();
    let errors = errors.lock().unwrap_or_else(|poison| poison.into_inner());
    assert!(errors.is_empty(), "the wgpu worker reported {errors:?}");
    Some(pixels)
}

/// Renders the fixture through the software runtime.
fn render_on_cpu() -> Vec<u8> {
    let runtime = CpuRuntime::new(RenderOptions::default());
    let (tx, rx) = mpsc::channel();
    let frames: FrameSink = Arc::new(move |delivery| {
        let _ = tx.send(read_pixels(delivery));
    });
    let events: EventSink = Arc::new(|_| {});
    let handle = runtime.spawn(CubeOnGrid::new(), FrameOutlet::new(frames), events);
    handle.resize(SIZE);
    handle.set_scale_factor(1.0);
    runtime.tick(0.0, 1.0 / 60.0);
    let pixels = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the CPU worker delivers a frame")
        .expect("the CPU worker delivers readback pixels")
        .expect("a CPU frame is always readable");
    handle.shutdown();
    pixels
}

fn read_pixels(delivery: nsh_render_core::FrameDelivery) -> Result<Option<Vec<u8>>, String> {
    match delivery.frame {
        nsh_render_core::Frame::Readback(frame) => Ok(Some(frame.pixels)),
        #[cfg(target_vendor = "apple")]
        nsh_render_core::Frame::Surface(surface) => Ok(Some(copy_iosurface(&surface))),
        #[cfg(target_os = "linux")]
        nsh_render_core::Frame::DmaBuf(frame) => copy_dmabuf(&frame),
        _ => Err("the worker delivered a frame without CPU-readable pixels".to_owned()),
    }
}

/// Copies a presented linear DMA-BUF frame into tightly packed RGBA8 by
/// mapping its exported plane.
#[cfg(target_os = "linux")]
fn copy_dmabuf(frame: &nsh_render_core::DmaBufFrame) -> Result<Option<Vec<u8>>, String> {
    use std::os::fd::AsRawFd;

    let plane = frame
        .planes()
        .first()
        .ok_or("a DMA-BUF frame carries at least one plane")?;
    let size = frame.size();
    let width = size.width as usize;
    let height = size.height as usize;
    let stride = plane.stride() as usize;
    let offset = plane.offset() as usize;
    let length = offset + stride * (height - 1) + width * 4;
    // SAFETY: the frame owns its exported plane descriptor for the
    // duration of the sink call and the linear image covers `length` bytes.
    let mapped = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            length,
            libc::PROT_READ,
            libc::MAP_SHARED,
            plane.fd().as_raw_fd(),
            0,
        )
    };
    if mapped == libc::MAP_FAILED {
        let error = std::io::Error::last_os_error();
        if matches!(
            error.raw_os_error(),
            Some(libc::EINVAL | libc::EACCES | libc::ENODEV)
        ) {
            return Ok(None);
        }
        return Err(format!("cannot map the DMA-BUF plane: {error}"));
    }
    dmabuf_sync(
        plane.fd().as_raw_fd(),
        DMA_BUF_SYNC_START | DMA_BUF_SYNC_READ,
    );
    // SAFETY: `mmap` returned a valid readable mapping of `length` bytes.
    let bytes = unsafe { std::slice::from_raw_parts(mapped.cast::<u8>(), length) };
    let mut pixels = vec![0_u8; width * height * 4];
    for y in 0..height {
        let source = &bytes[offset + y * stride..offset + y * stride + width * 4];
        let target = &mut pixels[y * width * 4..(y + 1) * width * 4];
        match frame.format() {
            nsh_render_core::FrameFormat::Bgra8 => {
                for (source, target) in source
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(target.as_chunks_mut::<4>().0)
                {
                    target[0] = source[2];
                    target[1] = source[1];
                    target[2] = source[0];
                    target[3] = source[3];
                }
            }
            _ => target.copy_from_slice(source),
        }
    }
    dmabuf_sync(plane.fd().as_raw_fd(), DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ);
    // SAFETY: unmaps the mapping created above with the same pointer and length.
    unsafe { libc::munmap(mapped, length) };
    Ok(Some(pixels))
}

#[cfg(target_os = "linux")]
const DMA_BUF_SYNC_READ: u64 = 1 << 0;
#[cfg(target_os = "linux")]
const DMA_BUF_SYNC_START: u64 = 0 << 2;
#[cfg(target_os = "linux")]
const DMA_BUF_SYNC_END: u64 = 1 << 2;
/// `DMA_BUF_IOCTL_SYNC` (`_IOW('b', 0, struct dma_buf_sync)`).
#[cfg(target_os = "linux")]
const DMA_BUF_IOCTL_SYNC: libc::Ioctl = 0x4008_6200 as libc::Ioctl;

#[cfg(target_os = "linux")]
#[repr(C)]
struct DmaBufSync {
    flags: u64,
}

#[cfg(target_os = "linux")]
fn dmabuf_sync(fd: std::os::fd::RawFd, flags: u64) {
    let sync = DmaBufSync { flags };
    loop {
        // SAFETY: `fd` is a live DMA-BUF descriptor and `sync` is a fully
        // initialised request for DMA_BUF_IOCTL_SYNC.
        let result = unsafe { libc::ioctl(fd, DMA_BUF_IOCTL_SYNC, &sync) };
        if result == 0 {
            return;
        }
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        eprintln!("DMA_BUF_IOCTL_SYNC failed: {error}");
        return;
    }
}

/// Copies a presented IOSurface frame into RGBA8. The frame is only alive
/// for the present call, so this runs inside the frame sink.
#[cfg(target_vendor = "apple")]
fn copy_iosurface(surface: &nsh_render_core::SharedSurface) -> Vec<u8> {
    use objc2_io_surface::{IOSurfaceLockOptions, IOSurfaceRef};

    // SAFETY: the renderer keeps the surface alive across the present call
    // the sink runs in.
    let surface = unsafe { surface.as_ptr().cast::<IOSurfaceRef>().as_ref() };
    let options = IOSurfaceLockOptions::ReadOnly;
    let mut seed = 0_u32;
    // SAFETY: a live surface, locked read-only for the copy.
    let locked = unsafe { surface.lock(options, &mut seed) };
    assert_eq!(locked, 0, "IOSurface lock failed with {locked}");
    let row = surface.bytes_per_row();
    let base = surface.base_address().as_ptr().cast::<u8>();
    let width = surface.width();
    let height = surface.height();
    let mut pixels = vec![0_u8; width * height * 4];
    for y in 0..height {
        // SAFETY: the lock guarantees `row` readable bytes per row.
        let source = unsafe { std::slice::from_raw_parts(base.add(y * row), width * 4) };
        let target = &mut pixels[y * width * 4..(y + 1) * width * 4];
        for (source, target) in source
            .as_chunks::<4>()
            .0
            .iter()
            .zip(target.as_chunks_mut::<4>().0)
        {
            // The surface is BGRA8Unorm; the vocabulary's frames are RGBA8.
            target[0] = source[2];
            target[1] = source[1];
            target[2] = source[0];
            target[3] = source[3];
        }
    }
    // SAFETY: matching unlock of the lock taken above.
    let unlocked = unsafe { surface.unlock(options, &mut seed) };
    assert_eq!(unlocked, 0, "IOSurface unlock failed with {unlocked}");
    pixels
}
