use super::*;

#[test]
fn a_gpu_readback_frame_is_not_uploaded_and_a_cpu_frame_is() {
    let size = PhysicalSize::new(1, 1);
    let readback = RenderFrame::new(vec![0; 4], size);
    assert!(!readback.is_uploaded());
    let uploaded = RenderFrame::uploaded(vec![0; 4], size);
    assert!(uploaded.is_uploaded());
}

#[test]
fn frame_gate_drops_stale_serials_and_generations() {
    let mut gate = FrameGate::default();
    assert!(gate.accept(1, 1));
    assert!(gate.accept(2, 1));
    // An older serial of the same generation is out of order.
    assert!(!gate.accept(1, 1));
    // A restart bumps the generation; its frames win whatever the serial.
    assert!(gate.accept(3, 2));
    // A late frame from the superseded generation never reaches the
    // presenter, even with a serial higher than anything shown so far.
    assert!(!gate.accept(99, 1));
    assert!(gate.accept(4, 2));
}
