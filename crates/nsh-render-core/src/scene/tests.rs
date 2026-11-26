use std::sync::Arc;

use super::*;

fn identity() -> [[f32; 4]; 4] {
    Frame::new().camera()
}

#[test]
fn a_mesh_keeps_its_geometry_and_clones_share_it() {
    let positions = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]];
    let normals = [[0.0, 0.0, 1.0]; 3];
    let indices = [0, 1, 2];
    let mesh = Mesh::new(&positions, &normals, &indices);
    assert_eq!(mesh.positions(), positions);
    assert_eq!(mesh.normals(), normals);
    assert_eq!(mesh.indices(), indices);
    // A frame's draw list owns a cheap clone, not a copy of the geometry.
    let clone = mesh.clone();
    assert!(Arc::ptr_eq(&mesh.data, &clone.data));
}

#[test]
fn a_mesh_may_have_no_normals() {
    let mesh = Mesh::new(&[[0.0; 3]; 3], &[], &[0, 1, 2]);
    assert!(mesh.normals().is_empty());
}

#[test]
fn lines_keep_their_position_pairs() {
    let positions = [[0.0, 0.0, 0.0], [1.0, 0.0, 1.0]];
    assert_eq!(Lines::new(&positions).positions, positions);
}

#[test]
fn a_frame_starts_empty_with_an_identity_camera() {
    let frame = Frame::new();
    assert_eq!(frame.clear_color(), [0.0, 0.0, 0.0, 1.0]);
    assert_eq!(frame.camera(), identity());
    assert_eq!(frame.light(), Light::default());
    assert!(frame.draws().is_empty());
}

#[test]
fn frame_state_and_draws_are_kept_in_call_order() {
    let mut frame = Frame::new();
    frame.clear([0.1, 0.2, 0.3, 0.4]);
    let camera = [[2.0, 0.0, 0.0, 0.0], [0.0; 4], [0.0; 4], [0.0; 4]];
    frame.set_camera(camera);
    frame.set_light([1.0, 2.0, 3.0], [0.5, 0.5, 0.5, 1.0], 0.25);
    assert_eq!(frame.clear_color(), [0.1, 0.2, 0.3, 0.4]);
    assert_eq!(frame.camera(), camera);
    assert_eq!(frame.light().direction, [1.0, 2.0, 3.0]);
    assert_eq!(frame.light().ambient, 0.25);

    let mesh = Mesh::new(&[[0.0; 3]; 3], &[], &[0, 1, 2]);
    let flat = Material {
        base_color: [1.0, 0.0, 0.0, 1.0],
        shading: Shading::Flat,
    };
    let lambert = Material {
        base_color: [0.0, 1.0, 0.0, 1.0],
        shading: Shading::Lambert,
    };
    let model = identity();
    frame.draw(&mesh, &flat, model);
    frame.draw_lines(
        &Lines::new(&[[0.0; 3], [1.0; 3]]),
        [0.0, 0.0, 1.0, 1.0],
        model,
    );
    frame.draw(&mesh, &lambert, model);

    assert_eq!(frame.draws().len(), 3);
    match &frame.draws()[0] {
        Draw::Mesh {
            material: stored, ..
        } => assert_eq!(*stored, flat),
        Draw::Lines { .. } => panic!("the first draw is a mesh"),
    }
    match &frame.draws()[1] {
        Draw::Lines { color, .. } => assert_eq!(*color, [0.0, 0.0, 1.0, 1.0]),
        Draw::Mesh { .. } => panic!("the second draw is a line set"),
    }
    match &frame.draws()[2] {
        Draw::Mesh {
            material: stored, ..
        } => assert_eq!(*stored, lambert),
        Draw::Lines { .. } => panic!("the third draw is a mesh"),
    }
}
