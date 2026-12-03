use super::*;

#[test]
fn render_stats_defaults_to_an_empty_iosurface_pool() {
    let stats = RenderStats::default();
    assert_eq!(stats.present_mode, PresentMode::IoSurface);
    assert_eq!(stats.generation, 0);
    assert_eq!(stats.target, PhysicalSize::default());
    assert_eq!(stats.target_bytes, 0);
    assert_eq!(stats.pool_slots, 0);
    assert_eq!(stats.pool_in_flight, 0);
    assert_eq!(stats.readback_bytes, 0);
    assert_eq!(stats.render_scale, 1.0);
    for timing in [
        stats.update_ms,
        stats.update_ms_max,
        stats.encode_ms,
        stats.encode_ms_max,
        stats.present_ms,
        stats.present_ms_max,
        stats.slot_cycle_ms,
        stats.slot_cycle_ms_max,
    ] {
        assert_eq!(timing, 0.0);
    }
}

#[test]
fn render_stats_stays_a_plain_copy_value() {
    let stats = RenderStats {
        present_mode: PresentMode::Readback,
        generation: 2,
        target: PhysicalSize::new(64, 64),
        target_bytes: 64 * 64 * 4,
        pool_slots: 3,
        pool_in_flight: 2,
        readback_bytes: 64 * 64 * 4,
        present_ms: 1.5,
        ..RenderStats::default()
    };
    let copied = stats;
    assert_eq!(copied, stats);
    assert_eq!(copied.present_mode, PresentMode::Readback);
    assert_eq!(copied.target, PhysicalSize::new(64, 64));
}
