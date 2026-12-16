use std::collections::HashMap;
use std::sync::Arc;

use egui::epaint::{ClippedPrimitive, ImageData, Mesh, Primitive, Vertex};
use egui::{Color32, ColorImage, Pos2, Rect, TextureId, TexturesDelta};

#[derive(Default)]
pub struct Painter {
    textures: HashMap<TextureId, Arc<ColorImage>>,
}

impl Painter {
    pub fn update_textures(
        &mut self,
        mut delta: TexturesDelta,
    ) -> impl Iterator<Item = TextureId> + use<> {
        for (id, changes) in delta.set.drain() {
            for change in changes {
                let ImageData::Color(image) = change.image;
                if let Some([x, y]) = change.pos {
                    if let Some(texture) = self.textures.get_mut(&id) {
                        let texture = Arc::make_mut(texture);
                        let [width, height] = image.resolution();
                        let stride = texture.resolution()[0];
                        if x + width <= stride && y + height <= texture.resolution()[1] {
                            for row in 0..height {
                                let destination = (y + row) * stride + x;
                                let source = row * width;
                                texture.pixels_mut()[destination..destination + width]
                                    .copy_from_slice(&image.pixels()[source..source + width]);
                            }
                        }
                    }
                } else {
                    self.textures.insert(id, image);
                }
            }
        }
        std::mem::take(&mut delta.free).into_iter()
    }

    pub fn free_textures(&mut self, ids: impl Iterator<Item = TextureId>) {
        for id in ids {
            self.textures.remove(&id);
        }
    }

    pub fn paint(
        &self,
        target: &mut [u32],
        width: usize,
        background: Color32,
        primitives: &[ClippedPrimitive],
        scale: f32,
    ) {
        target.fill(rgb(background.to_array()));
        for primitive in primitives {
            if let Primitive::Mesh(mesh) = &primitive.primitive
                && let Some(texture) = self.textures.get(&mesh.texture_id)
            {
                let clip = pixel_clip(primitive.clip_rect, scale, width, target.len() / width);
                paint_mesh(target, width, clip, mesh, texture, scale);
            }
        }
    }
}

fn pixel_clip(rect: Rect, scale: f32, width: usize, height: usize) -> [usize; 4] {
    [
        (rect.min.x * scale).round().clamp(0.0, width as f32) as usize,
        (rect.min.y * scale).round().clamp(0.0, height as f32) as usize,
        (rect.max.x * scale).round().clamp(0.0, width as f32) as usize,
        (rect.max.y * scale).round().clamp(0.0, height as f32) as usize,
    ]
}

fn paint_mesh(
    target: &mut [u32],
    width: usize,
    clip: [usize; 4],
    mesh: &Mesh,
    texture: &ColorImage,
    scale: f32,
) {
    for indices in mesh.indices.as_chunks::<3>().0 {
        let mut vertices = [
            mesh.vertices[indices[0] as usize],
            mesh.vertices[indices[1] as usize],
            mesh.vertices[indices[2] as usize],
        ];
        for vertex in &mut vertices {
            vertex.pos = (vertex.pos.to_vec2() * scale).to_pos2();
        }
        let mut area = Edge::new(vertices[0].pos, vertices[1].pos).at(vertices[2].pos);
        if area < 0.0 {
            vertices.swap(1, 2);
            area = -area;
        }
        if area <= f32::EPSILON {
            continue;
        }
        paint_triangle(target, width, clip, vertices, texture, 1.0 / area);
    }
}

#[derive(Clone, Copy)]
struct Edge {
    from: Pos2,
    dx: f32,
    dy: f32,
    inclusive: bool,
}

impl Edge {
    fn new(from: Pos2, to: Pos2) -> Self {
        let (dx, dy) = (to.x - from.x, to.y - from.y);
        Self {
            from,
            dx,
            dy,
            inclusive: dy < 0.0 || (dy == 0.0 && dx > 0.0),
        }
    }

    fn at(self, point: Pos2) -> f32 {
        self.dx * (point.y - self.from.y) - self.dy * (point.x - self.from.x)
    }

    fn contains(self, distance: f32) -> bool {
        distance > 0.0 || (distance == 0.0 && self.inclusive)
    }
}

fn paint_triangle(
    target: &mut [u32],
    width: usize,
    [left, top, right, bottom]: [usize; 4],
    [a, b, c]: [Vertex; 3],
    texture: &ColorImage,
    inverse_area: f32,
) {
    let x0 = left.max(a.pos.x.min(b.pos.x).min(c.pos.x).floor() as usize);
    let x1 = right.min(a.pos.x.max(b.pos.x).max(c.pos.x).ceil() as usize);
    let y0 = top.max(a.pos.y.min(b.pos.y).min(c.pos.y).floor() as usize);
    let y1 = bottom.min(a.pos.y.max(b.pos.y).max(c.pos.y).ceil() as usize);
    if x0 >= x1 || y0 >= y1 {
        return;
    }

    let edges = [
        Edge::new(b.pos, c.pos),
        Edge::new(c.pos, a.pos),
        Edge::new(a.pos, b.pos),
    ];
    let colors = [a.color.to_array(), b.color.to_array(), c.color.to_array()];
    let flat_color = (a.color == b.color && b.color == c.color).then_some(colors[0]);
    let flat_sample = (a.uv == b.uv && b.uv == c.uv).then(|| sample(texture, a.uv));

    for y in y0..y1 {
        let row = &mut target[y * width + x0..y * width + x1];
        let first = egui::pos2(x0 as f32 + 0.5, y as f32 + 0.5);
        let mut distance = edges.map(|edge| edge.at(first));
        for pixel in row {
            if edges[0].contains(distance[0])
                && edges[1].contains(distance[1])
                && edges[2].contains(distance[2])
            {
                let weights = distance.map(|value| value * inverse_area);
                let color = flat_color.unwrap_or_else(|| {
                    std::array::from_fn(|i| {
                        (colors[0][i] as f32 * weights[0]
                            + colors[1][i] as f32 * weights[1]
                            + colors[2][i] as f32 * weights[2])
                            .round() as u8
                    })
                });
                let texel = flat_sample.unwrap_or_else(|| {
                    sample(
                        texture,
                        egui::pos2(
                            a.uv.x * weights[0] + b.uv.x * weights[1] + c.uv.x * weights[2],
                            a.uv.y * weights[0] + b.uv.y * weights[1] + c.uv.y * weights[2],
                        ),
                    )
                });
                let color = if texel == [255; 4] {
                    color
                } else {
                    std::array::from_fn(|i| mul_color(color[i], texel[i]))
                };
                *pixel = blend(color, *pixel);
            }
            for i in 0..3 {
                distance[i] -= edges[i].dy;
            }
        }
    }
}

fn sample(texture: &ColorImage, uv: Pos2) -> [u8; 4] {
    let [width, height] = texture.resolution();
    let x = ((uv.x * width as f32) as usize).min(width - 1);
    let y = ((uv.y * height as f32) as usize).min(height - 1);
    texture.pixels()[y * width + x].to_array()
}

fn mul_color(first: u8, second: u8) -> u8 {
    ((u16::from(first) * u16::from(second) + 127) / 255) as u8
}

fn rgb([red, green, blue, _]: [u8; 4]) -> u32 {
    (u32::from(red) << 16) | (u32::from(green) << 8) | u32::from(blue)
}

fn blend([red, green, blue, alpha]: [u8; 4], destination: u32) -> u32 {
    if alpha == 255 {
        return rgb([red, green, blue, alpha]);
    }
    let remaining = 255 - alpha;
    rgb([
        red.saturating_add(mul_color((destination >> 16) as u8, remaining)),
        green.saturating_add(mul_color((destination >> 8) as u8, remaining)),
        blue.saturating_add(mul_color(destination as u8, remaining)),
        255,
    ])
}
