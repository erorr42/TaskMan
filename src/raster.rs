//! Рисует сетки egui процессором в обычный буфер пикселей, без видеодрайвера.
//!
//! Перерисовывается только область, где кадр отличается от предыдущего.

use std::collections::HashMap;

use egui::epaint::{ClippedPrimitive, ImageData, Mesh, Primitive, Vertex, textures::TexturesDelta};
use egui::{Color32, Pos2, TextureId};

struct Texture {
    width: usize,
    height: usize,
    pixels: Vec<Color32>,
}

/// Прямоугольник в пикселях, правая и нижняя границы не входят.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Area {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
}

impl Area {
    const EMPTY: Self = Self { x0: 0, y0: 0, x1: 0, y1: 0 };

    pub fn is_empty(self) -> bool {
        self.x0 >= self.x1 || self.y0 >= self.y1
    }

    fn intersect(self, o: Self) -> Self {
        Self {
            x0: self.x0.max(o.x0),
            y0: self.y0.max(o.y0),
            x1: self.x1.min(o.x1),
            y1: self.y1.min(o.y1),
        }
    }

    fn union(self, o: Self) -> Self {
        if self.is_empty() {
            return o;
        }
        if o.is_empty() {
            return self;
        }
        Self {
            x0: self.x0.min(o.x0),
            y0: self.y0.min(o.y0),
            x1: self.x1.max(o.x1),
            y1: self.y1.max(o.y1),
        }
    }
}

#[derive(Default)]
pub struct Canvas {
    width: usize,
    height: usize,
    /// 0x00RRGGBB, как ждёт GDI.
    pixels: Vec<u32>,
    textures: HashMap<TextureId, Texture>,
    previous: Vec<ClippedPrimitive>,
    scale: f32,
    repaint_all: bool,
}

impl Canvas {
    pub fn size(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    pub fn pixels(&self) -> &[u32] {
        &self.pixels
    }

    #[cfg(test)]
    pub fn pixels_mut(&mut self) -> &mut [u32] {
        &mut self.pixels
    }

    pub fn whole(&self) -> Area {
        Area { x0: 0, y0: 0, x1: self.width as i32, y1: self.height as i32 }
    }

    pub fn resize(&mut self, width: usize, height: usize) {
        if (width, height) != (self.width, self.height) {
            (self.width, self.height) = (width, height);
            self.pixels.clear();
            self.pixels.resize(width * height, 0);
            self.pixels.shrink_to(width * height * 2);
            self.repaint_all = true;
        }
    }

    pub fn update_textures(&mut self, delta: &TexturesDelta) {
        for (id, changes) in &delta.set {
            for change in changes {
                let ImageData::Color(image) = &change.image;
                let [w, h] = image.resolution();
                if let Some([x, y]) = change.pos {
                    // Новые буквы дописываются в свободное место: старый кадр остаётся верным.
                    let Some(texture) = self.textures.get_mut(id) else { continue };
                    for row in 0..h {
                        let to = (y + row) * texture.width + x;
                        texture.pixels[to..to + w]
                            .copy_from_slice(&image.pixels()[row * w..(row + 1) * w]);
                    }
                } else {
                    let pixels = image.pixels().to_vec();
                    self.textures.insert(*id, Texture { width: w, height: h, pixels });
                    self.repaint_all = true;
                }
            }
        }
    }

    pub fn free_textures(&mut self, delta: &TexturesDelta) {
        for id in &delta.free {
            self.textures.remove(id);
        }
    }

    /// Рисует кадр и возвращает изменённую область.
    pub fn paint(&mut self, primitives: Vec<ClippedPrimitive>, scale: f32) -> Area {
        let screen = self.whole();
        let dirty = if self.repaint_all || self.scale != scale {
            screen
        } else {
            difference(&self.previous, &primitives, scale).intersect(screen)
        };
        self.repaint_all = false;
        self.scale = scale;
        if !dirty.is_empty() {
            for y in dirty.y0..dirty.y1 {
                let row = y as usize * self.width;
                self.pixels[row + dirty.x0 as usize..row + dirty.x1 as usize].fill(0);
            }
            for primitive in &primitives {
                let clip = clip_area(primitive, scale).intersect(dirty);
                if clip.is_empty() {
                    continue;
                }
                if let Primitive::Mesh(mesh) = &primitive.primitive
                    && let Some(texture) = self.textures.get(&mesh.texture_id)
                {
                    let mut target = Target { pixels: &mut self.pixels, width: self.width, clip };
                    draw_mesh(&mut target, mesh, texture, scale);
                }
            }
        }
        self.previous = primitives;
        dirty
    }
}

fn clip_area(p: &ClippedPrimitive, scale: f32) -> Area {
    let r = p.clip_rect;
    Area {
        x0: (r.min.x * scale).round() as i32,
        y0: (r.min.y * scale).round() as i32,
        x1: (r.max.x * scale).round() as i32,
        y1: (r.max.y * scale).round() as i32,
    }
}

/// Видимые границы примитива.
fn bounds(p: &ClippedPrimitive, scale: f32) -> Area {
    let clip = clip_area(p, scale);
    let Primitive::Mesh(mesh) = &p.primitive else { return clip };
    let r = mesh.calc_bounds();
    if !r.is_finite() || r.is_negative() {
        return Area::EMPTY;
    }
    clip.intersect(Area {
        x0: (r.min.x * scale).floor() as i32,
        y0: (r.min.y * scale).floor() as i32,
        x1: (r.max.x * scale).ceil() as i32,
        y1: (r.max.y * scale).ceil() as i32,
    })
}

fn difference(old: &[ClippedPrimitive], new: &[ClippedPrimitive], scale: f32) -> Area {
    // Одинаковые начало и конец отбрасываем: вставка в середину не сдвигает остальное.
    let head = old.iter().zip(new).take_while(|(a, b)| same(a, b)).count();
    let tail = old[head..]
        .iter()
        .rev()
        .zip(new[head..].iter().rev())
        .take_while(|(a, b)| same(a, b))
        .count();
    let (old, new) = (&old[head..old.len() - tail], &new[head..new.len() - tail]);
    let mut area = Area::EMPTY;
    let paired = old.len() == new.len();
    for (i, p) in new.iter().enumerate() {
        if !(paired && same(&old[i], p)) {
            area = area.union(bounds(p, scale));
            if paired {
                area = area.union(bounds(&old[i], scale));
            }
        }
    }
    if !paired {
        area = old.iter().fold(area, |a, p| a.union(bounds(p, scale)));
    }
    area
}

fn same(a: &ClippedPrimitive, b: &ClippedPrimitive) -> bool {
    a.clip_rect == b.clip_rect
        && match (&a.primitive, &b.primitive) {
            (Primitive::Mesh(a), Primitive::Mesh(b)) => {
                a.texture_id == b.texture_id && a.indices == b.indices && a.vertices == b.vertices
            }
            _ => false,
        }
}

struct Target<'a> {
    pixels: &'a mut [u32],
    width: usize,
    clip: Area,
}

impl Target<'_> {
    fn span(&mut self, y: i32, x0: i32, x1: i32) -> &mut [u32] {
        let row = y as usize * self.width;
        &mut self.pixels[row + x0 as usize..row + x1 as usize]
    }
}

fn draw_mesh(target: &mut Target<'_>, mesh: &Mesh, texture: &Texture, scale: f32) {
    let vertex = |i: u32| {
        let v = &mesh.vertices[i as usize];
        Vertex { pos: Pos2::new(v.pos.x * scale, v.pos.y * scale), ..*v }
    };
    let mut triangles = mesh.indices.as_chunks::<3>().0;
    while let [first, rest @ ..] = triangles {
        let tri = first.map(vertex);
        if let [second, after @ ..] = rest
            && let Some(quad) = as_quad(&tri, second.map(vertex))
        {
            draw_quad(target, &quad, texture);
            triangles = after;
            continue;
        }
        draw_triangle(target, tri, texture);
        triangles = rest;
    }
}

struct Quad {
    min: Vertex,
    max: Vertex,
}

/// Буквы и прямоугольники egui отдаёт парой треугольников (0,1,2)(2,1,3).
fn as_quad(a: &[Vertex; 3], b: [Vertex; 3]) -> Option<Quad> {
    let [lt, rt, lb] = *a;
    let rb = b[2];
    let shape = b[0] == lb
        && b[1] == rt
        && lt.pos.y == rt.pos.y
        && lb.pos.y == rb.pos.y
        && lt.pos.x == lb.pos.x
        && rt.pos.x == rb.pos.x
        && lt.pos.x <= rt.pos.x
        && lt.pos.y <= lb.pos.y;
    let uv = lt.uv.y == rt.uv.y && lb.uv.y == rb.uv.y && lt.uv.x == lb.uv.x && rt.uv.x == rb.uv.x;
    let color = lt.color == rt.color && lt.color == lb.color && lt.color == rb.color;
    (shape && uv && color).then_some(Quad { min: lt, max: rb })
}

/// Первый пиксель, центр которого не левее координаты.
fn edge(v: f32) -> i32 {
    (v - 0.5).ceil() as i32
}

fn draw_quad(target: &mut Target<'_>, q: &Quad, texture: &Texture) {
    let (min, max) = (q.min.pos, q.max.pos);
    let area = Area { x0: edge(min.x), y0: edge(min.y), x1: edge(max.x), y1: edge(max.y) }
        .intersect(target.clip);
    if area.is_empty() {
        return;
    }
    let color = q.min.color;
    if q.min.uv == q.max.uv {
        let color = modulate(color, texel(texture, q.min.uv));
        for y in area.y0..area.y1 {
            fill(target.span(y, area.x0, area.x1), color);
        }
        return;
    }
    let (w, h) = (texture.width as f32, texture.height as f32);
    let du = (q.max.uv.x - q.min.uv.x) * w / (max.x - min.x);
    let dv = (q.max.uv.y - q.min.uv.y) * h / (max.y - min.y);
    let u0 = q.min.uv.x * w + (area.x0 as f32 + 0.5 - min.x) * du;
    for y in area.y0..area.y1 {
        let v = q.min.uv.y * h + (y as f32 + 0.5 - min.y) * dv;
        let line = (v as usize).min(texture.height - 1) * texture.width;
        let line = &texture.pixels[line..line + texture.width];
        for (i, pixel) in target.span(y, area.x0, area.x1).iter_mut().enumerate() {
            let t = line[((u0 + i as f32 * du) as usize).min(line.len() - 1)];
            if t != Color32::TRANSPARENT {
                blend(pixel, modulate(color, t));
            }
        }
    }
}

fn draw_triangle(target: &mut Target<'_>, v: [Vertex; 3], texture: &Texture) {
    let [a, b, c] = v;
    let (ab, ac) = (b.pos - a.pos, c.pos - a.pos);
    let det = ab.x * ac.y - ab.y * ac.x;
    if det == 0.0 || !det.is_finite() {
        return;
    }
    let top = a.pos.y.min(b.pos.y).min(c.pos.y);
    let bottom = a.pos.y.max(b.pos.y).max(c.pos.y);
    let (y0, y1) = (edge(top).max(target.clip.y0), edge(bottom).min(target.clip.y1));
    if y0 >= y1 {
        return;
    }

    let flat_uv = a.uv == b.uv && a.uv == c.uv;
    let flat = flat_uv && a.color == b.color && a.color == c.color;
    let base = texel(texture, a.uv);
    let solid = modulate(a.color, base);
    if flat && solid == Color32::TRANSPARENT {
        return;
    }

    // Значение = в точке a + производная по x и по y.
    let gradient = |fa: f32, fb: f32, fc: f32| {
        let (db, dc) = (fb - fa, fc - fa);
        ((db * ac.y - dc * ab.y) / det, (dc * ab.x - db * ac.x) / det)
    };
    let (ca, cb, cc) = (a.color.to_array(), b.color.to_array(), c.color.to_array());
    let colors: [(f32, f32); 4] =
        std::array::from_fn(|i| gradient(ca[i] as f32, cb[i] as f32, cc[i] as f32));
    let du = gradient(a.uv.x, b.uv.x, c.uv.x);
    let dv = gradient(a.uv.y, b.uv.y, c.uv.y);

    for y in y0..y1 {
        let cy = y as f32 + 0.5;
        let (mut left, mut right) = (f32::INFINITY, f32::NEG_INFINITY);
        for (p, q) in [(a.pos, b.pos), (b.pos, c.pos), (c.pos, a.pos)] {
            // Концы ребра всегда в одном порядке: у соседних треугольников
            // граница совпадает точно, без щелей и двойного наложения.
            let (p, q) = if (p.y, p.x) <= (q.y, q.x) { (p, q) } else { (q, p) };
            if p.y <= cy && cy < q.y {
                let x = p.x + (q.x - p.x) * ((cy - p.y) / (q.y - p.y));
                left = left.min(x);
                right = right.max(x);
            }
        }
        if left >= right {
            continue;
        }
        let (x0, x1) = (edge(left).max(target.clip.x0), edge(right).min(target.clip.x1));
        if x0 >= x1 {
            continue;
        }
        let span = target.span(y, x0, x1);
        if flat {
            fill(span, solid);
            continue;
        }
        let dy = cy - a.pos.y;
        if flat_uv && base == Color32::WHITE {
            // Градиент без картинки: цвет меняется на постоянный шаг, хватает целых чисел.
            const ONE: f32 = 65536.0;
            let dx = x0 as f32 + 0.5 - a.pos.x;
            let mut color: [i32; 4] = std::array::from_fn(|i| {
                ((ca[i] as f32 + dx * colors[i].0 + dy * colors[i].1 + 0.5) * ONE) as i32
            });
            let step = colors.map(|(x, _)| (x * ONE) as i32);
            for pixel in span {
                let [r, g, b, alpha] = color.map(|c| (c >> 16).clamp(0, 255) as u8);
                blend(pixel, Color32::from_rgba_premultiplied(r, g, b, alpha));
                for (c, step) in color.iter_mut().zip(step) {
                    *c = c.wrapping_add(step);
                }
            }
            continue;
        }
        for (i, pixel) in span.iter_mut().enumerate() {
            let dx = (x0 + i as i32) as f32 + 0.5 - a.pos.x;
            let [r, g, b, alpha]: [u8; 4] = std::array::from_fn(|i| {
                (ca[i] as f32 + dx * colors[i].0 + dy * colors[i].1 + 0.5) as u8
            });
            let color = Color32::from_rgba_premultiplied(r, g, b, alpha);
            let t = if flat_uv {
                base
            } else {
                let uv = Pos2::new(
                    a.uv.x + dx * du.0 + dy * du.1,
                    a.uv.y + dx * dv.0 + dy * dv.1,
                );
                texel(texture, uv)
            };
            blend(pixel, modulate(color, t));
        }
    }
}

fn texel(t: &Texture, uv: Pos2) -> Color32 {
    let x = ((uv.x * t.width as f32) as usize).min(t.width - 1);
    let y = ((uv.y * t.height as f32) as usize).min(t.height - 1);
    t.pixels[y * t.width + x]
}

fn mul(a: u8, b: u8) -> u8 {
    let t = a as u32 * b as u32 + 128;
    ((t + (t >> 8)) >> 8) as u8
}

fn modulate(color: Color32, t: Color32) -> Color32 {
    if t == Color32::WHITE {
        return color;
    }
    let (c, t) = (color.to_array(), t.to_array());
    Color32::from_rgba_premultiplied(
        mul(c[0], t[0]),
        mul(c[1], t[1]),
        mul(c[2], t[2]),
        mul(c[3], t[3]),
    )
}

fn pack(c: Color32) -> u32 {
    (c.r() as u32) << 16 | (c.g() as u32) << 8 | c.b() as u32
}

fn fill(span: &mut [u32], color: Color32) {
    if color.a() == 255 {
        span.fill(pack(color));
    } else {
        for pixel in span {
            blend(pixel, color);
        }
    }
}

/// Наложение, как в egui: цвет уже умножен на прозрачность, гамма-пространство.
#[inline]
fn blend(pixel: &mut u32, color: Color32) {
    let keep = 255 - color.a() as u32;
    let scale = |v: u32| {
        let t = v * keep + 0x0080_0080;
        ((t + ((t >> 8) & 0x00FF_00FF)) >> 8) & 0x00FF_00FF
    };
    let rb = scale(*pixel & 0x00FF_00FF);
    let g = scale((*pixel >> 8) & 0xFF);
    let r = ((rb >> 16) + color.r() as u32).min(255);
    let b = ((rb & 0xFF) + color.b() as u32).min(255);
    let g = (g + color.g() as u32).min(255);
    *pixel = r << 16 | g << 8 | b;
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Rect, Vec2};

    fn canvas(w: usize, h: usize) -> Canvas {
        let mut c = Canvas::default();
        c.resize(w, h);
        c.textures.insert(
            TextureId::default(),
            Texture { width: 1, height: 1, pixels: vec![Color32::WHITE] },
        );
        c
    }

    fn mesh(points: &[(f32, f32)], indices: &[u32], color: Color32) -> ClippedPrimitive {
        let mut mesh = Mesh::default();
        for &(x, y) in points {
            mesh.colored_vertex(Pos2::new(x, y), color);
        }
        mesh.indices = indices.to_vec();
        ClippedPrimitive {
            clip_rect: Rect::from_min_size(Pos2::ZERO, Vec2::splat(100.0)),
            primitive: Primitive::Mesh(mesh),
        }
    }

    #[test]
    fn neighbours_leave_no_gap_and_no_overlap() {
        let mut c = canvas(20, 20);
        // Прямоугольник из четырёх треугольников с общей точкой внутри.
        let points = [(0.0, 0.0), (20.0, 0.0), (20.0, 20.0), (0.0, 20.0), (7.3, 11.9)];
        let indices = [0, 1, 4, 1, 2, 4, 2, 3, 4, 3, 0, 4];
        let half = Color32::from_rgba_premultiplied(100, 0, 0, 128);
        c.paint(vec![mesh(&points, &indices, half)], 1.0);
        assert!(c.pixels.iter().all(|p| *p == 100 << 16));
    }

    #[test]
    fn only_the_changed_part_is_repainted() {
        let square = |x: f32, color| {
            let p = [(x, 2.0), (x + 4.0, 2.0), (x, 6.0), (x + 4.0, 6.0)];
            mesh(&p, &[0, 1, 2, 2, 1, 3], color)
        };
        let mut c = canvas(30, 10);
        let first = vec![square(1.0, Color32::RED), square(20.0, Color32::GREEN)];
        c.paint(first.clone(), 1.0);
        assert!(c.paint(first, 1.0).is_empty());

        let second = vec![square(1.0, Color32::RED), square(22.0, Color32::BLUE)];
        let dirty = c.paint(second.clone(), 1.0);
        assert_eq!(dirty, Area { x0: 20, y0: 2, x1: 26, y1: 6 });

        let mut full = canvas(30, 10);
        full.paint(second, 1.0);
        assert_eq!(c.pixels, full.pixels);
    }

    #[test]
    fn blending_matches_formula() {
        let mut pixel = 0x00C8_6432;
        blend(&mut pixel, Color32::from_rgba_premultiplied(10, 20, 30, 64));
        let expect = |d: f32, s: f32| (d * (255.0 - 64.0) / 255.0 + s).round() as u32;
        let want = expect(200.0, 10.0) << 16 | expect(100.0, 20.0) << 8 | expect(50.0, 30.0);
        assert_eq!(pixel, want);
    }
}
