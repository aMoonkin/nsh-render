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
fn meshes_get_unique_stable_ids_and_clones_share_them() {
    let positions = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]];
    let first = Mesh::new(&positions, &[], &[0, 1, 2]);
    // Equal geometry is still a distinct mesh: identity is the
    // construction, not the content, so a backend never has to hash.
    let second = Mesh::new(&positions, &[], &[0, 1, 2]);
    assert_ne!(first.id(), second.id());
    assert_eq!(first.id(), first.clone().id());
    // Drawing a clone hands the same identity to the frame.
    let mut frame = Frame::new();
    frame.draw(
        &first,
        &Material {
            base_color: [1.0; 4],
            shading: Shading::Flat,
        },
        identity(),
    );
    match &frame.draws()[0] {
        Draw::Mesh { mesh, .. } => assert_eq!(mesh.id(), first.id()),
        Draw::Lines { .. } => panic!("a mesh draw stays a mesh"),
    }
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

#[test]
fn draw_hands_out_dense_ids_in_draw_order_and_lines_take_none() {
    let mut frame = Frame::new();
    let mesh = Mesh::new(&[[0.0; 3]; 3], &[], &[0, 1, 2]);
    let material = Material {
        base_color: [1.0, 1.0, 1.0, 1.0],
        shading: Shading::Flat,
    };
    let model = identity();
    let lines = Lines::new(&[[0.0; 3], [1.0; 3]]);

    let first = frame.draw(&mesh, &material, model);
    frame.draw_lines(&lines, [1.0; 4], model);
    let second = frame.draw(&mesh, &material, model);
    let third = frame.draw(&mesh, &material, model);

    assert_eq!((first, second, third), (DrawId(0), DrawId(1), DrawId(2)));
    let ids: Vec<DrawId> = frame
        .draws()
        .iter()
        .filter_map(|draw| match draw {
            Draw::Mesh { id, .. } => Some(*id),
            Draw::Lines { .. } => None,
        })
        .collect();
    assert_eq!(ids, [first, second, third], "each mesh carries its id");
}

#[test]
fn draw_instanced_records_dense_ids_and_returns_their_range() {
    let mut frame = Frame::new();
    let mesh = Mesh::new(&[[0.0; 3]; 3], &[], &[0, 1, 2]);
    let material = Material {
        base_color: [1.0; 4],
        shading: Shading::Flat,
    };
    let first = identity();
    let models = [first, first, first];

    let range = frame.draw_instanced(&mesh, &material, &models);
    assert_eq!(range, DrawId(0)..DrawId(3));
    assert_eq!(
        usize::try_from(range.end.0 - range.start.0).unwrap(),
        models.len()
    );
    // A second call continues the dense sequence, including past a line
    // set, exactly like repeated `draw` calls.
    frame.draw_lines(&Lines::new(&[[0.0; 3], [1.0; 3]]), [0.0; 4], first);
    let next = frame.draw_instanced(&mesh, &material, &[first]);
    assert_eq!(next, DrawId(3)..DrawId(4));

    let ids: Vec<DrawId> = frame
        .draws()
        .iter()
        .filter_map(|draw| match draw {
            Draw::Mesh { id, .. } => Some(*id),
            Draw::Lines { .. } => None,
        })
        .collect();
    assert_eq!(ids, [DrawId(0), DrawId(1), DrawId(2), DrawId(3)]);

    let empty = Frame::new().draw_instanced(&mesh, &material, &[]);
    assert_eq!(empty, DrawId(0)..DrawId(0));
}

#[test]
fn clear_for_reuse_forgets_the_frame_and_keeps_its_capacity() {
    let mut frame = Frame::new();
    frame.clear([0.2, 0.3, 0.4, 0.5]);
    frame.set_light([1.0, 0.0, 0.0], [1.0; 4], 0.5);
    let mesh = Mesh::new(&[[0.0; 3]; 3], &[], &[0, 1, 2]);
    let material = Material {
        base_color: [1.0; 4],
        shading: Shading::Flat,
    };
    frame.draw(&mesh, &material, identity());
    frame.draw_lines(&Lines::new(&[[0.0; 3], [1.0; 3]]), [0.0; 4], identity());
    frame.pick([1.0, 2.0]);
    let draws_capacity = frame.draws.capacity();
    let picks_capacity = frame.picks.capacity();

    frame.clear_for_reuse();

    assert_eq!(frame.clear_color(), [0.0, 0.0, 0.0, 1.0]);
    assert_eq!(frame.camera(), identity());
    assert_eq!(frame.light(), Light::default());
    assert!(frame.draws().is_empty());
    assert!(frame.picks().is_empty());
    // The allocation is reused, not returned: that is the point.
    assert_eq!(frame.draws.capacity(), draws_capacity);
    assert_eq!(frame.picks.capacity(), picks_capacity);
    // Both id sequences restart, and the pick counter can be re-seeded.
    assert_eq!(frame.draw(&mesh, &material, identity()), DrawId(0));
    assert_eq!(frame.pick([0.0, 0.0]), PickId(0));
}

#[test]
fn picks_carry_the_id_the_frame_assigned() {
    let mut frame = Frame::new();
    assert!(frame.picks().is_empty());
    let first = frame.pick([10.0, 20.0]);
    let second = frame.pick([30.0, 40.0]);
    assert_eq!((first, second), (PickId(0), PickId(1)));
    assert_eq!(
        frame.picks(),
        [
            Pick {
                id: first,
                position: [10.0, 20.0],
                kind: PickKind::Point,
                channels: PickChannels::ID,
                camera_generation: None,
            },
            Pick {
                id: second,
                position: [30.0, 40.0],
                kind: PickKind::Point,
                channels: PickChannels::ID,
                camera_generation: None,
            },
        ]
    );
}

#[test]
fn a_worker_seeds_the_pick_counter_so_ids_stay_unique_across_frames() {
    let mut frame = Frame::new();
    frame.seed_pick_ids(40);
    assert_eq!(frame.pick([1.0, 2.0]), PickId(40));
    assert_eq!(frame.pick([3.0, 4.0]), PickId(41));
    // The worker advances its counter by the frame's picks: the next frame
    // of the same view continues where this one ended.
    let mut next = Frame::new();
    next.seed_pick_ids(40 + frame.picks().len() as u64);
    assert_eq!(next.pick([5.0, 6.0]), PickId(42));
}

#[test]
fn hover_picks_coalesce_to_one_and_keep_their_id() {
    let mut frame = Frame::new();
    let first = frame.pick_hover([1.0, 2.0]);
    let again = frame.pick_hover([9.0, 8.0]);
    assert_eq!(first, again, "the frame reuses the one hover's id");
    let picks = frame.picks();
    assert_eq!(picks.len(), 1, "at most one hover per frame");
    assert_eq!(picks[0].position, [9.0, 8.0], "the latest position wins");
    assert_eq!(picks[0].kind, PickKind::Hover);
    // A point pick is a separate request and still gets its own id.
    assert_eq!(frame.pick([0.0, 0.0]), PickId(1));
    assert_eq!(frame.picks().len(), 2);
}

#[test]
fn box_picks_normalize_their_corners_and_ask_for_ids() {
    let mut frame = Frame::new();
    let id = frame.pick_box([40.0, 30.0], [10.0, 20.0]);
    assert_eq!(id, PickId(0));
    let pick = &frame.picks()[0];
    assert_eq!(
        pick.kind,
        PickKind::Box {
            min: [10.0, 20.0],
            max: [40.0, 30.0]
        }
    );
    assert_eq!(pick.position, [10.0, 20.0]);
    assert!(pick.channels.id, "a box resolves ids");
}

#[test]
fn a_query_carries_its_channels_camera_tag_and_kind() {
    let mut frame = Frame::new();
    let query = PickQuery {
        kind: PickKind::Point,
        position: [12.0, 34.0],
        channels: PickChannels::ALL,
        camera_generation: Some(7),
    };
    let id = frame.pick_query(query);
    let pick = &frame.picks()[0];
    assert_eq!(pick.id, id);
    assert_eq!(pick.channels, PickChannels::ALL);
    assert_eq!(pick.camera_generation, Some(7));
    assert_eq!(pick.kind, PickKind::Point);
    // A hover query coalesces like `pick_hover`.
    let hover = PickQuery::hover([1.0, 1.0], PickChannels::ALL);
    let first = frame.pick_query(hover);
    let second = frame.pick_query(hover.with_camera_generation(9));
    assert_eq!(first, second);
    let hover = frame
        .picks()
        .iter()
        .find(|pick| pick.kind == PickKind::Hover)
        .expect("the hover is recorded");
    assert_eq!(hover.camera_generation, Some(9));
}

#[test]
fn channel_sets_union_and_predicate() {
    assert!(!PickChannels::NONE.any());
    assert!(PickChannels::ID.any());
    assert!(!PickChannels::ID.any_aux());
    let set = PickChannels {
        depth: true,
        uv: true,
        ..PickChannels::NONE
    };
    assert!(set.any_aux());
    assert!(!set.id);
    assert_eq!(
        set.union(PickChannels::ID),
        PickChannels {
            id: true,
            depth: true,
            normal: false,
            uv: true,
        }
    );
    assert_eq!(set.union(PickChannels::ALL), PickChannels::ALL);
}

#[test]
fn a_mesh_can_carry_uvs_and_defaults_to_none() {
    let positions = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]];
    let uvs = [[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]];
    let mesh = Mesh::with_uvs(&positions, &[], &uvs, &[0, 1, 2]);
    assert_eq!(mesh.uvs(), uvs);
    assert!(Mesh::new(&positions, &[], &[0, 1, 2]).uvs().is_empty());
}

#[test]
fn point_and_box_texel_helpers_clamp_to_the_view() {
    let size = nsh_render_core::PhysicalSize::new(320, 200);
    assert_eq!(texel_for_pick(size, 1.0, [0.0, 0.0]), Some([0, 0]));
    assert_eq!(texel_for_pick(size, 2.0, [10.5, 5.0]), Some([21, 10]));
    assert_eq!(texel_for_pick(size, 1.0, [-1.0, 0.0]), None);
    assert_eq!(texel_for_pick(size, 1.0, [320.0, 0.0]), None);
    assert_eq!(texel_for_pick(size, 1.0, [0.0, 200.0]), None);

    let rect = rect_for_pick_box(size, 1.0, [8.0, 8.0], [72.0, 56.0]).expect("a visible box");
    assert_eq!(rect.origin, [8, 8]);
    assert_eq!(rect.size, nsh_render_core::PhysicalSize::new(64, 48));
    // Normalized corners and viewport clamping. A rectangle whose padded
    // rows would exceed the readback ceiling is clamped by height, keeping
    // its origin and width.
    let rect = rect_for_pick_box(size, 1.0, [400.0, -20.0], [-10.0, 500.0]).expect("clamped");
    assert_eq!(rect.origin, [0, 0]);
    assert_eq!(rect.size, nsh_render_core::PhysicalSize::new(320, 51));
    assert_eq!(
        rect_for_pick_box(size, 1.0, [10.0, 10.0], [10.0, 40.0]),
        None
    );
    assert_eq!(
        rect_for_pick_box(
            nsh_render_core::PhysicalSize::new(0, 0),
            1.0,
            [0.0; 2],
            [1.0; 2]
        ),
        None
    );
}

#[test]
fn a_selection_coordinator_supersedes_older_viewports() {
    let mut coordinator = SelectionCoordinator::new();
    let first = coordinator.begin(1);
    assert!(coordinator.is_current(first));
    assert!(coordinator.resolve(first));
    assert_eq!(coordinator.winner(), Some(first));

    // A newer interaction from another viewport wins; the first answer is
    // now stale and must not overwrite it.
    let second = coordinator.begin(2);
    assert!(!coordinator.is_current(first));
    assert!(!coordinator.resolve(first));
    assert_eq!(
        coordinator.winner(),
        Some(first),
        "a stale resolve changes nothing"
    );
    assert!(coordinator.resolve(second));
    assert_eq!(coordinator.winner(), Some(second));
    assert_eq!(coordinator.current(), Some(second));
    let third = coordinator.begin(1);
    assert!(
        third.generation > second.generation,
        "generations are monotonic"
    );
}
