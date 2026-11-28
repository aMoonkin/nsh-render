//! The deterministic software rasteriser: a draw list in, premultiplied
//! RGBA8 out.
//!
//! Meshes are rasterised with a depth test and either the material's flat
//! color or lambert shading from the frame's directional light. Line
//! segments are drawn after every mesh. Everything here works in `f32` and
//! picks pixel centers at `(x + 0.5, y + 0.5)`, so the same draw list at the
//! same extent produces the same bytes.

use nsh_render_core::PhysicalSize;
use nsh_render_scene::{Draw, DrawId, Frame, Light, Material, Mesh, Shading};

type Mat4 = [[f32; 4]; 4];

/// Vertices at or behind this clip-space `w` are clipped against the near
/// plane before projection, so the perspective divide never sees zero.
const NEAR_W: f32 = 1.0e-5;

/// Rasterises `frame` at `size` into premultiplied RGBA8.
pub(crate) fn rasterize(frame: &Frame, size: PhysicalSize) -> Vec<u8> {
    let width = size.width as usize;
    let height = size.height as usize;
    let mut raster = Raster::new(size, Output::Color(vec![0; width * height * 4]));
    raster.clear(frame.clear_color());
    if width == 0 || height == 0 {
        return raster.into_color();
    }
    let camera = frame.camera();
    let light = frame.light();
    for draw in frame.draws() {
        if let Draw::Mesh {
            mesh,
            material,
            model,
            ..
        } = draw
        {
            raster.mesh(mesh, *material, model, &camera, light, None);
        }
    }
    for draw in frame.draws() {
        if let Draw::Lines {
            lines,
            color,
            model,
        } = draw
        {
            raster.lines(&lines.positions, *color, model, &camera);
        }
    }
    raster.into_color()
}

/// Rasterises the draw list's meshes a second time into a draw-id buffer:
/// one `u32` per texel, holding [`DrawId`] + 1, and 0 where nothing was
/// drawn. The same triangle rasteriser and strict depth test as
/// [`rasterize`], so the id under a position is the surface the colour pass
/// kept there. Lines are not pickable and are never rasterised here.
pub(crate) fn rasterize_ids(frame: &Frame, size: PhysicalSize) -> Vec<u32> {
    let width = size.width as usize;
    let height = size.height as usize;
    let mut raster = Raster::new(size, Output::Ids(vec![0; width * height]));
    raster.clear(frame.clear_color());
    if width == 0 || height == 0 {
        return raster.into_ids();
    }
    let camera = frame.camera();
    let light = frame.light();
    for draw in frame.draws() {
        if let Draw::Mesh {
            id,
            mesh,
            material,
            model,
        } = draw
        {
            raster.mesh(mesh, *material, model, &camera, light, Some(*id));
        }
    }
    // Lines take no id, but they take depth exactly as in the colour pass.
    // The wgpu backend tests the id pass against the colour pass's depth
    // buffer, where a nearer line already hides the mesh behind it; the
    // software id pass mirrors that so both answer the same way.
    for draw in frame.draws() {
        if let Draw::Lines {
            lines,
            color,
            model,
        } = draw
        {
            raster.lines(&lines.positions, *color, model, &camera);
        }
    }
    raster.into_ids()
}

/// What one rasteriser pass fills.
enum Output {
    /// Premultiplied RGBA8, tightly packed.
    Color(Vec<u8>),
    /// One draw id + 1 per texel; 0 means nothing was drawn.
    Ids(Vec<u32>),
}

struct Raster {
    width: usize,
    height: usize,
    output: Output,
    /// Clip-space depth divided by `w`: 0 at the near plane, 1 at the far.
    depth: Vec<f32>,
}

impl Raster {
    fn new(size: PhysicalSize, output: Output) -> Self {
        let width = size.width as usize;
        let height = size.height as usize;
        Self {
            width,
            height,
            output,
            depth: vec![1.0; width * height],
        }
    }

    fn into_color(self) -> Vec<u8> {
        match self.output {
            Output::Color(pixels) => pixels,
            Output::Ids(_) => Vec::new(),
        }
    }

    fn into_ids(self) -> Vec<u32> {
        match self.output {
            Output::Ids(ids) => ids,
            Output::Color(_) => Vec::new(),
        }
    }

    fn clear(&mut self, color: [f32; 4]) {
        match &mut self.output {
            Output::Color(pixels) => {
                let stored = store(color);
                for pixel in pixels.as_chunks_mut::<4>().0 {
                    pixel.copy_from_slice(&stored);
                }
            }
            Output::Ids(ids) => ids.fill(0),
        }
        self.depth.fill(1.0);
    }

    fn mesh(
        &mut self,
        mesh: &Mesh,
        material: Material,
        model: &Mat4,
        camera: &Mat4,
        light: Light,
        id: Option<DrawId>,
    ) {
        let positions = mesh.positions();
        let normals = mesh.normals();
        let indices = mesh.indices();
        for triangle in indices.as_chunks::<3>().0 {
            let corners = *triangle;
            let Some([p0, p1, p2]) = corners
                .map(|index| positions.get(index as usize).copied())
                .into_iter()
                .collect::<Option<Vec<_>>>()
                .map(|positions| [positions[0], positions[1], positions[2]])
            else {
                continue;
            };
            let mut polygon = Vec::with_capacity(3);
            for (index, position) in corners.into_iter().zip([p0, p1, p2]) {
                let world = transform_point(model, position);
                // The id pass shades nothing, so only the colour pass has a
                // use for the transformed normal.
                let normal = match normals.get(index as usize) {
                    Some(normal) if id.is_none() => normalize(transform_direction(model, *normal)),
                    // Filled per triangle below from its winding.
                    _ => [0.0; 3],
                };
                polygon.push(ClipVertex {
                    clip: transform_point4(camera, world),
                    world,
                    normal,
                });
            }
            let polygon = clip_near(&polygon);
            if polygon.len() < 3 {
                continue;
            }
            let surface = Surface {
                material,
                light,
                has_normals: !normals.is_empty(),
                id,
            };
            for i in 1..polygon.len() - 1 {
                self.triangle(&polygon[0], &polygon[i], &polygon[i + 1], surface);
            }
        }
    }

    fn triangle(&mut self, a: &ClipVertex, b: &ClipVertex, c: &ClipVertex, surface: Surface) {
        let Surface {
            material,
            light,
            has_normals,
            id,
        } = surface;
        let (Some(a), Some(b), Some(c)) = (self.project(a), self.project(b), self.project(c))
        else {
            return;
        };
        let area = edge(a, b, c.x, c.y);
        if !area.is_finite() || area.abs() < 1.0e-9 {
            return;
        }
        // The geometric normal follows the triangle's winding, matching the
        // convention a mesh's own normals would have.
        let geometric = normalize(cross(sub(b.world, a.world), sub(c.world, a.world)));
        let min_x = a.x.min(b.x).min(c.x).floor().max(0.0) as i32;
        let max_x = a.x.max(b.x).max(c.x).ceil().min((self.width - 1) as f32) as i32;
        let min_y = a.y.min(b.y).min(c.y).floor().max(0.0) as i32;
        let max_y = a.y.max(b.y).max(c.y).ceil().min((self.height - 1) as f32) as i32;
        for y in min_y..=max_y {
            for x in min_x..=max_x {
                let px = x as f32 + 0.5;
                let py = y as f32 + 0.5;
                let wa = edge(b, c, px, py) / area;
                let wb = edge(c, a, px, py) / area;
                let wc = edge(a, b, px, py) / area;
                if wa < 0.0 || wb < 0.0 || wc < 0.0 {
                    continue;
                }
                let depth = wa * a.z + wb * b.z + wc * c.z;
                let index = y as usize * self.width + x as usize;
                // A strict test keeps a tie deterministic: the draw made
                // first wins, matching the documented mesh/line order.
                if depth.partial_cmp(&self.depth[index]) != Some(std::cmp::Ordering::Less) {
                    continue;
                }
                self.depth[index] = depth;
                if let Some(id) = id {
                    self.write_id(index, id);
                    continue;
                }
                let normal = if has_normals {
                    let one_over_w = wa * a.inv_w + wb * b.inv_w + wc * c.inv_w;
                    if one_over_w.abs() < f32::EPSILON {
                        continue;
                    }
                    normalize([
                        (wa * a.normal[0] * a.inv_w
                            + wb * b.normal[0] * b.inv_w
                            + wc * c.normal[0] * c.inv_w)
                            / one_over_w,
                        (wa * a.normal[1] * a.inv_w
                            + wb * b.normal[1] * b.inv_w
                            + wc * c.normal[1] * c.inv_w)
                            / one_over_w,
                        (wa * a.normal[2] * a.inv_w
                            + wb * b.normal[2] * b.inv_w
                            + wc * c.normal[2] * c.inv_w)
                            / one_over_w,
                    ])
                } else {
                    geometric
                };
                self.write_color(index, store(shade(material, normal, light)));
            }
        }
    }

    fn write_color(&mut self, index: usize, stored: [u8; 4]) {
        if let Output::Color(pixels) = &mut self.output {
            pixels[index * 4..index * 4 + 4].copy_from_slice(&stored);
        }
    }

    fn write_id(&mut self, index: usize, id: DrawId) {
        if let Output::Ids(ids) = &mut self.output {
            // 0 means "nothing here", so a draw id of 0 is stored as 1.
            ids[index] = id.0 + 1;
        }
    }

    fn project(&self, vertex: &ClipVertex) -> Option<ScreenVertex> {
        let w = vertex.clip[3];
        if w < NEAR_W {
            return None;
        }
        let inv_w = 1.0 / w;
        let x = (vertex.clip[0] * inv_w * 0.5 + 0.5) * self.width as f32;
        let y = (0.5 - vertex.clip[1] * inv_w * 0.5) * self.height as f32;
        let z = vertex.clip[2] * inv_w;
        if !x.is_finite() || !y.is_finite() || !z.is_finite() {
            return None;
        }
        Some(ScreenVertex {
            x,
            y,
            z,
            inv_w,
            world: vertex.world,
            normal: vertex.normal,
        })
    }

    fn lines(&mut self, positions: &[[f32; 3]], color: [f32; 4], model: &Mat4, camera: &Mat4) {
        // Lines are not pickable, so the id pass leaves the id buffer alone;
        // it still writes their depth, as the colour pass's depth buffer
        // does, so a line in front of a mesh hides it from a pick.
        let stored = store(color);
        for pair in positions.as_chunks::<2>().0 {
            let a = transform_point4(camera, transform_point(model, pair[0]));
            let b = transform_point4(camera, transform_point(model, pair[1]));
            let Some((a, b)) = clip_segment_near(a, b) else {
                continue;
            };
            let (a, b) = (
                project_segment(a, self.width, self.height),
                project_segment(b, self.width, self.height),
            );
            let (Some(a), Some(b)) = (a, b) else {
                continue;
            };
            let Some((a, b)) = clip_segment_2d(a, b, self.width, self.height) else {
                continue;
            };
            let dx = b.x - a.x;
            let dy = b.y - a.y;
            let steps = dx.abs().max(dy.abs()).ceil().max(1.0) as usize;
            for step in 0..=steps {
                let t = step as f32 / steps as f32;
                let x = (a.x + dx * t).round();
                let y = (a.y + dy * t).round();
                if x < 0.0 || y < 0.0 || x >= self.width as f32 || y >= self.height as f32 {
                    continue;
                }
                let depth = a.z + (b.z - a.z) * t;
                let index = y as usize * self.width + x as usize;
                if depth < self.depth[index] {
                    self.depth[index] = depth;
                    self.write_color(index, stored);
                }
            }
        }
    }
}

/// What a mesh's fragments produce: shaded colour, or the draw's id.
#[derive(Clone, Copy)]
struct Surface {
    material: Material,
    light: Light,
    has_normals: bool,
    /// `Some` in the id pass; `None` in the colour pass.
    id: Option<DrawId>,
}

#[derive(Clone, Copy)]
struct ClipVertex {
    clip: [f32; 4],
    world: [f32; 3],
    normal: [f32; 3],
}

#[derive(Clone, Copy)]
struct ScreenVertex {
    x: f32,
    y: f32,
    z: f32,
    inv_w: f32,
    world: [f32; 3],
    normal: [f32; 3],
}

/// Clips a polygon against `w >= NEAR_W` (Sutherland–Hodgman on one plane).
fn clip_near(polygon: &[ClipVertex]) -> Vec<ClipVertex> {
    let mut out = Vec::with_capacity(polygon.len() + 1);
    for index in 0..polygon.len() {
        let a = &polygon[index];
        let b = &polygon[(index + 1) % polygon.len()];
        let a_in = a.clip[3] >= NEAR_W;
        let b_in = b.clip[3] >= NEAR_W;
        if a_in {
            out.push(*a);
        }
        if a_in != b_in {
            let t = (NEAR_W - a.clip[3]) / (b.clip[3] - a.clip[3]);
            out.push(lerp_vertex(a, b, t));
        }
    }
    out
}

fn lerp_vertex(a: &ClipVertex, b: &ClipVertex, t: f32) -> ClipVertex {
    ClipVertex {
        clip: lerp4(a.clip, b.clip, t),
        world: lerp3(a.world, b.world, t),
        normal: lerp3(a.normal, b.normal, t),
    }
}

/// Clips a line segment against the near plane, returning the visible part.
fn clip_segment_near(a: [f32; 4], b: [f32; 4]) -> Option<([f32; 4], [f32; 4])> {
    let a_in = a[3] >= NEAR_W;
    let b_in = b[3] >= NEAR_W;
    match (a_in, b_in) {
        (false, false) => None,
        (true, true) => Some((a, b)),
        _ => {
            let t = (NEAR_W - a[3]) / (b[3] - a[3]);
            let clipped = lerp4(a, b, t);
            if a_in {
                Some((a, clipped))
            } else {
                Some((clipped, b))
            }
        }
    }
}

fn project_segment(vertex: [f32; 4], width: usize, height: usize) -> Option<ScreenVertex> {
    let w = vertex[3];
    if w < NEAR_W {
        return None;
    }
    let inv_w = 1.0 / w;
    let x = (vertex[0] * inv_w * 0.5 + 0.5) * width as f32;
    let y = (0.5 - vertex[1] * inv_w * 0.5) * height as f32;
    let z = vertex[2] * inv_w;
    if !x.is_finite() || !y.is_finite() || !z.is_finite() {
        return None;
    }
    Some(ScreenVertex {
        x,
        y,
        z,
        inv_w,
        world: [0.0; 3],
        normal: [0.0; 3],
    })
}

/// Liang–Barsky clipping of a screen-space segment to the viewport.
fn clip_segment_2d(
    a: ScreenVertex,
    b: ScreenVertex,
    width: usize,
    height: usize,
) -> Option<(ScreenVertex, ScreenVertex)> {
    let dx = b.x - a.x;
    let dy = b.y - a.y;
    let mut t0 = 0.0_f32;
    let mut t1 = 1.0_f32;
    let edges = [
        (-dx, a.x),
        (dx, width as f32 - a.x),
        (-dy, a.y),
        (dy, height as f32 - a.y),
    ];
    for (p, q) in edges {
        if p == 0.0 {
            if q < 0.0 {
                return None;
            }
        } else {
            let r = q / p;
            if p < 0.0 {
                if r > t1 {
                    return None;
                }
                t0 = t0.max(r);
            } else {
                if r < t0 {
                    return None;
                }
                t1 = t1.min(r);
            }
        }
    }
    if t0 > t1 {
        return None;
    }
    let at = |t: f32| ScreenVertex {
        x: a.x + dx * t,
        y: a.y + dy * t,
        z: a.z + (b.z - a.z) * t,
        inv_w: a.inv_w,
        world: a.world,
        normal: a.normal,
    };
    Some((at(t0), at(t1)))
}

/// Lambert shading, or the flat material color, in straight RGBA.
fn shade(material: Material, normal: [f32; 3], light: Light) -> [f32; 4] {
    match material.shading {
        Shading::Flat => material.base_color,
        Shading::Lambert => {
            let normal = normalize(normal);
            let direction = normalize(light.direction);
            let diffuse = dot(normal, direction).max(0.0);
            let ambient = light.ambient.clamp(0.0, 1.0);
            let mut color = material.base_color;
            for (channel, slot) in color.iter_mut().enumerate().take(3) {
                let lit = material.base_color[channel]
                    * (ambient + light.color[channel].max(0.0) * diffuse);
                *slot = lit.clamp(0.0, 1.0);
            }
            color
        }
    }
}

/// Premultiplies a straight RGBA color and quantises it to bytes.
fn store(color: [f32; 4]) -> [u8; 4] {
    let alpha = color[3].clamp(0.0, 1.0);
    [
        quantize(color[0] * alpha),
        quantize(color[1] * alpha),
        quantize(color[2] * alpha),
        quantize(alpha),
    ]
}

fn quantize(value: f32) -> u8 {
    (value.clamp(0.0, 1.0) * 255.0).round() as u8
}

/// The signed area of the triangle `(a, b, p)` in screen space.
fn edge(a: ScreenVertex, b: ScreenVertex, px: f32, py: f32) -> f32 {
    (b.x - a.x) * (py - a.y) - (b.y - a.y) * (px - a.x)
}

fn transform_point(matrix: &Mat4, position: [f32; 3]) -> [f32; 3] {
    let p = transform(matrix, [position[0], position[1], position[2], 1.0]);
    let w = p[3];
    [p[0] / w, p[1] / w, p[2] / w]
}

fn transform_point4(matrix: &Mat4, position: [f32; 3]) -> [f32; 4] {
    transform(matrix, [position[0], position[1], position[2], 1.0])
}

/// Transforms a direction by the matrix's upper-left 3×3: correct for an
/// affine model matrix whose rotation (or uniform scale) carries normals.
fn transform_direction(matrix: &Mat4, direction: [f32; 3]) -> [f32; 3] {
    [
        matrix[0][0] * direction[0] + matrix[1][0] * direction[1] + matrix[2][0] * direction[2],
        matrix[0][1] * direction[0] + matrix[1][1] * direction[1] + matrix[2][1] * direction[2],
        matrix[0][2] * direction[0] + matrix[1][2] * direction[1] + matrix[2][2] * direction[2],
    ]
}

/// Column-major matrix × column vector.
fn transform(matrix: &Mat4, vector: [f32; 4]) -> [f32; 4] {
    let mut out = [0.0; 4];
    for row in 0..4 {
        out[row] = matrix[0][row] * vector[0]
            + matrix[1][row] * vector[1]
            + matrix[2][row] * vector[2]
            + matrix[3][row] * vector[3];
    }
    out
}

fn lerp4(a: [f32; 4], b: [f32; 4], t: f32) -> [f32; 4] {
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
        a[3] + (b[3] - a[3]) * t,
    ]
}

fn lerp3(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn normalize(v: [f32; 3]) -> [f32; 3] {
    let length = dot(v, v).sqrt();
    if length > 0.0 {
        [v[0] / length, v[1] / length, v[2] / length]
    } else {
        [0.0; 3]
    }
}

#[cfg(test)]
mod tests;
