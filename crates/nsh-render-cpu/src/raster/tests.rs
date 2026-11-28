use nsh_render_core::PhysicalSize;
use nsh_render_scene::{Frame, Lines, Material, Mesh, Shading};

use super::rasterize;

const IDENTITY: [[f32; 4]; 4] = [
    [1.0, 0.0, 0.0, 0.0],
    [0.0, 1.0, 0.0, 0.0],
    [0.0, 0.0, 1.0, 0.0],
    [0.0, 0.0, 0.0, 1.0],
];

const SIZE: PhysicalSize = PhysicalSize {
    width: 4,
    height: 4,
};

/// One big triangle covering the whole viewport at depth `z`.
fn full_screen(z: f32) -> Mesh {
    Mesh::new(
        &[[-1.0, -1.0, z], [3.0, -1.0, z], [-1.0, 3.0, z]],
        &[],
        &[0, 1, 2],
    )
}

fn full_screen_with_normals(z: f32, normal: [f32; 3]) -> Mesh {
    Mesh::new(
        &[[-1.0, -1.0, z], [3.0, -1.0, z], [-1.0, 3.0, z]],
        &[normal; 3],
        &[0, 1, 2],
    )
}

fn material(base_color: [f32; 4], shading: Shading) -> Material {
    Material {
        base_color,
        shading,
    }
}

fn pixel(pixels: &[u8], x: usize, y: usize) -> [u8; 4] {
    let index = (y * SIZE.width as usize + x) * 4;
    pixels[index..index + 4].try_into().unwrap()
}

fn assert_near(actual: [u8; 4], expected: [u8; 4]) {
    for channel in 0..4 {
        let difference = actual[channel].abs_diff(expected[channel]);
        assert!(
            difference <= 1,
            "channel {channel}: {actual:?} is not within one step of {expected:?}"
        );
    }
}

#[test]
fn flat_shading_writes_the_material_color() {
    let mut frame = Frame::new();
    frame.clear([0.0, 0.0, 0.0, 1.0]);
    frame.draw(
        &full_screen(0.5),
        &material([1.0, 0.25, 0.0, 1.0], Shading::Flat),
        IDENTITY,
    );
    let pixels = rasterize(&frame, SIZE);
    assert_near(pixel(&pixels, 1, 1), [255, 64, 0, 255]);
    assert_near(pixel(&pixels, 2, 3), [255, 64, 0, 255]);
}

#[test]
fn flat_shading_ignores_the_light() {
    let mut frame = Frame::new();
    frame.set_light([0.0, 0.0, -1.0], [0.0, 0.0, 0.0, 1.0], 0.0);
    frame.draw(
        &full_screen(0.5),
        &material([0.2, 0.4, 0.6, 1.0], Shading::Flat),
        IDENTITY,
    );
    let pixels = rasterize(&frame, SIZE);
    assert_near(pixel(&pixels, 0, 0), [51, 102, 153, 255]);
}

#[test]
fn lambert_shading_follows_the_light_and_the_ambient_term() {
    // Facing the light straight on: the whole base color.
    let mut lit = Frame::new();
    lit.set_light([0.0, 0.0, 1.0], [1.0, 1.0, 1.0, 1.0], 0.0);
    lit.draw(
        &full_screen_with_normals(0.5, [0.0, 0.0, 1.0]),
        &material([1.0, 1.0, 1.0, 1.0], Shading::Lambert),
        IDENTITY,
    );
    let pixels = rasterize(&lit, SIZE);
    assert_near(pixel(&pixels, 2, 2), [255, 255, 255, 255]);

    // Facing away: only the ambient fraction remains.
    let mut ambient = Frame::new();
    ambient.set_light([0.0, 0.0, 1.0], [1.0, 1.0, 1.0, 1.0], 0.25);
    ambient.draw(
        &full_screen_with_normals(0.5, [0.0, 0.0, -1.0]),
        &material([1.0, 1.0, 1.0, 1.0], Shading::Lambert),
        IDENTITY,
    );
    let pixels = rasterize(&ambient, SIZE);
    assert_near(pixel(&pixels, 2, 2), [64, 64, 64, 255]);

    // The light color tints the diffuse term.
    let mut tinted = Frame::new();
    tinted.set_light([0.0, 0.0, 1.0], [0.5, 0.0, 0.0, 1.0], 0.0);
    tinted.draw(
        &full_screen_with_normals(0.5, [0.0, 0.0, 1.0]),
        &material([1.0, 1.0, 1.0, 1.0], Shading::Lambert),
        IDENTITY,
    );
    let pixels = rasterize(&tinted, SIZE);
    assert_near(pixel(&pixels, 2, 2), [128, 0, 0, 255]);
}

#[test]
fn the_depth_test_keeps_the_nearest_fragment_in_both_draw_orders() {
    let far = material([1.0, 0.0, 0.0, 1.0], Shading::Flat);
    let near = material([0.0, 0.0, 1.0, 1.0], Shading::Flat);
    for near_first in [false, true] {
        let mut frame = Frame::new();
        if near_first {
            frame.draw(&full_screen(0.2), &near, IDENTITY);
            frame.draw(&full_screen(0.8), &far, IDENTITY);
        } else {
            frame.draw(&full_screen(0.8), &far, IDENTITY);
            frame.draw(&full_screen(0.2), &near, IDENTITY);
        }
        let pixels = rasterize(&frame, SIZE);
        // The nearer blue fragment must win in both orders.
        assert_near(pixel(&pixels, 2, 2), [0, 0, 255, 255]);
    }
}

#[test]
fn meshes_are_drawn_before_lines_whatever_the_call_order() {
    let mut frame = Frame::new();
    let lines = Lines::new(&[[-1.0, 0.0, 0.5], [1.0, 0.0, 0.5]]);
    // The line is called first, but equal depth plus the documented order
    // means the mesh, drawn first, keeps the texel.
    frame.draw_lines(&lines, [0.0, 1.0, 0.0, 1.0], IDENTITY);
    frame.draw(
        &full_screen(0.5),
        &material([1.0, 0.0, 0.0, 1.0], Shading::Flat),
        IDENTITY,
    );
    let pixels = rasterize(&frame, SIZE);
    assert_near(pixel(&pixels, 1, 2), [255, 0, 0, 255]);

    // A line nearer than the mesh still draws over it.
    let mut frame = Frame::new();
    frame.draw(
        &full_screen(0.6),
        &material([1.0, 0.0, 0.0, 1.0], Shading::Flat),
        IDENTITY,
    );
    let lines = Lines::new(&[[-1.0, 0.0, 0.4], [1.0, 0.0, 0.4]]);
    frame.draw_lines(&lines, [0.0, 1.0, 0.0, 1.0], IDENTITY);
    let pixels = rasterize(&frame, SIZE);
    assert_near(pixel(&pixels, 1, 2), [0, 255, 0, 255]);
}

#[test]
fn the_clear_color_and_materials_are_premultiplied() {
    let mut frame = Frame::new();
    frame.clear([0.5, 0.0, 0.0, 0.5]);
    let pixels = rasterize(&frame, SIZE);
    // Half alpha premultiplies the color: 0.25 red, 0.5 alpha.
    assert_near(pixel(&pixels, 0, 0), [64, 0, 0, 128]);

    let mut frame = Frame::new();
    frame.draw(
        &full_screen(0.5),
        &material([1.0, 0.0, 0.0, 0.5], Shading::Flat),
        IDENTITY,
    );
    let pixels = rasterize(&frame, SIZE);
    assert_near(pixel(&pixels, 2, 2), [128, 0, 0, 128]);
}

#[test]
fn a_zero_sized_target_renders_an_empty_frame() {
    let mut frame = Frame::new();
    frame.draw(
        &full_screen(0.5),
        &material([1.0, 0.0, 0.0, 1.0], Shading::Flat),
        IDENTITY,
    );
    assert!(rasterize(&frame, PhysicalSize::new(0, 5)).is_empty());
    assert!(rasterize(&frame, PhysicalSize::new(5, 0)).is_empty());
}
