//! Treemap: each file as a rectangle with the area of its size.
//!
//! The layout is "squarified" (Bruls, Huizing, van Wijk, 2000) and the shading "cushions" (van
//! Wijk, van de Wetering, 1999): each level of folders adds a ridge, so nested folders show
//! without borders.

use std::collections::HashMap;

use rayon::prelude::*;

use crate::tree::{Id, Node, Tree, DELETED, NONE};
use crate::view::TypeStat;

#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// Area by allocated size; otherwise by logical size.
    pub allocated: bool,
    /// Room kept for the name of a folder, 0 for none.
    pub header: f32,
    /// Free space of the volume, shown as one more item.
    pub free: u64,
    /// Rectangles with a side under this are not divided.
    pub min_side: f32,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            allocated: true,
            header: 0.0,
            free: 0,
            min_side: 3.0,
        }
    }
}

/// Ridge heights along x and y: `z = a x² + b x` for each axis.
type Ridge = [f32; 4];

#[derive(Clone, Copy, Debug)]
pub struct Cell {
    /// `NONE` is the free space.
    pub id: Id,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub depth: u16,
    /// Drawn as one block: a file, or a folder too small to divide.
    pub leaf: bool,
    ridge: Ridge,
}

impl Cell {
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.w && y < self.y + self.h
    }
}

fn weight(n: &Node, allocated: bool) -> u64 {
    if n.has(DELETED) {
        0
    } else if allocated {
        n.counted_alloc()
    } else {
        n.size
    }
}

fn add_ridge(r: &mut Ridge, axis: usize, from: f32, len: f32, height: f32) {
    if len > 0.0 {
        r[axis * 2] -= 4.0 * height / len;
        r[axis * 2 + 1] += 4.0 * height / len * (2.0 * from + len);
    }
}

/// The cells of `root`, folders before their contents.
pub fn layout(t: &Tree, root: Id, width: f32, height: f32, o: &Options) -> Vec<Cell> {
    let mut out = Vec::new();
    let mut stack = vec![Cell {
        id: root,
        x: 0.0,
        y: 0.0,
        w: width,
        h: height,
        depth: 0,
        leaf: false,
        ridge: [0.0; 4],
    }];
    let mut items: Vec<(Id, f64)> = Vec::new();
    while let Some(mut c) = stack.pop() {
        items.clear();
        if c.id != NONE {
            items.extend(
                t.children(c.id)
                    .map(|i| (i, weight(t.node(i), o.allocated) as f64))
                    .filter(|x| x.1 > 0.0),
            );
            if c.id == root && o.free > 0 {
                items.push((NONE, o.free as f64));
            }
            if !o.allocated || c.id == root {
                items.sort_by(|a, b| b.1.total_cmp(&a.1));
            }
        }
        c.leaf = items.is_empty() || c.w < o.min_side || c.h < o.min_side;
        out.push(c);
        if c.leaf {
            continue;
        }
        let (mut x, mut y, mut w, mut h) = (c.x, c.y, c.w, c.h);
        if o.header > 0.0 && c.depth > 0 && w > 40.0 && h > o.header * 2.5 {
            (x, w) = (x + 1.0, w - 2.0);
            (y, h) = (y + o.header, h - o.header - 1.0);
        }
        let ridge_height = 0.5 * 0.75f32.powi(i32::from(c.depth));
        squarify(&items, (x, y, w, h), &mut |id, (x, y, w, h)| {
            let mut ridge = c.ridge;
            add_ridge(&mut ridge, 0, x, w, ridge_height);
            add_ridge(&mut ridge, 1, y, h, ridge_height);
            stack.push(Cell {
                id,
                x,
                y,
                w,
                h,
                depth: c.depth + 1,
                leaf: false,
                ridge,
            });
        });
    }
    out
}

/// Fills a rectangle with items sorted by weight, in rows as square as possible.
fn squarify(
    items: &[(Id, f64)],
    (x, y, w, h): (f32, f32, f32, f32),
    place: &mut dyn FnMut(Id, (f32, f32, f32, f32)),
) {
    let (mut x, mut y, mut w, mut h) = (x as f64, y as f64, w as f64, h as f64);
    let mut left: f64 = items.iter().map(|i| i.1).sum();
    let mut at = 0;
    while at < items.len() && w > 0.0 && h > 0.0 && left > 0.0 {
        // One unit of weight takes this area; the row lies along the short side.
        let scale = w * h / left;
        let side = w.min(h);
        let (mut end, mut sum) = (at, 0.0);
        let mut worst = f64::INFINITY;
        while end < items.len() {
            let s = sum + items[end].1;
            let area = s * scale;
            let (big, small) = (items[at].1 * scale, items[end].1 * scale);
            let ratio =
                (side * side * big / (area * area)).max(area * area / (side * side * small));
            if ratio > worst {
                break;
            }
            (worst, sum) = (ratio, s);
            end += 1;
        }
        let last = end == items.len();
        let thick = if last { w.max(h) } else { sum * scale / side };
        let mut pos = 0.0;
        for &(id, v) in &items[at..end] {
            let len = side * v / sum;
            let r = if w >= h {
                (x, y + pos, thick, len)
            } else {
                (x + pos, y, len, thick)
            };
            place(id, (r.0 as f32, r.1 as f32, r.2 as f32, r.3 as f32));
            pos += len;
        }
        if w >= h {
            x += thick;
            w -= thick;
        } else {
            y += thick;
            h -= thick;
        }
        left -= sum;
        at = end;
    }
}

pub type Rgb = [u8; 3];

/// Distinct in hue and lightness; the first ones go to the types that take the most space.
pub const PALETTE: [Rgb; 12] = [
    [78, 140, 235],
    [232, 106, 74],
    [72, 180, 130],
    [236, 178, 60],
    [160, 110, 220],
    [70, 185, 205],
    [225, 105, 160],
    [150, 185, 70],
    [205, 140, 95],
    [110, 125, 200],
    [200, 90, 95],
    [95, 160, 165],
];
pub const OTHER: Rgb = [128, 134, 142];
pub const FOLDER: Rgb = [92, 98, 108];
pub const FREE: Rgb = [46, 50, 56];

/// The colour of each extension.
#[derive(Clone, Debug, Default)]
pub struct Colors(HashMap<String, Rgb>);

impl Colors {
    pub fn new(types: &[TypeStat]) -> Colors {
        Colors(
            types
                .iter()
                .filter(|t| !t.ext.is_empty())
                .zip(PALETTE)
                .map(|(t, c)| (t.ext.clone(), c))
                .collect(),
        )
    }
    pub fn of_ext(&self, ext: &str) -> Rgb {
        self.0.get(ext).copied().unwrap_or(OTHER)
    }
    pub fn of(&self, t: &Tree, id: Id) -> Rgb {
        if id == NONE {
            FREE
        } else if t.node(id).is_dir() {
            FOLDER
        } else {
            self.of_ext(&t.extension(id))
        }
    }
}

/// Draws the leaves as RGBA pixels.
pub fn render(
    t: &Tree,
    cells: &[Cell],
    colors: &Colors,
    (width, height): (usize, usize),
    background: Rgb,
    gray: bool,
) -> Vec<u8> {
    let mut img = vec![0u8; width * height * 4];
    const BAND: usize = 32;
    let bands = height.div_ceil(BAND);
    // Pixels are filled when their centre is inside, so neighbours never overlap.
    let px = |v: f32, max: usize| ((v + 0.5).max(0.0) as usize).min(max);
    let mut by_band: Vec<Vec<(&Cell, Rgb)>> = vec![Vec::new(); bands];
    for c in cells.iter().filter(|c| c.leaf) {
        let (y0, y1) = (px(c.y, height), px(c.y + c.h, height));
        if y1 <= y0 || px(c.x + c.w, width) <= px(c.x, width) {
            continue;
        }
        let mut rgb = colors.of(t, c.id);
        if gray && c.id != NONE {
            rgb = [150; 3];
        }
        for b in &mut by_band[y0 / BAND..=(y1 - 1) / BAND] {
            b.push((c, rgb));
        }
    }
    // Light from the upper left.
    const L: [f32; 3] = [0.09759, 0.19518, 0.9759];
    img.par_chunks_mut(width.max(1) * 4 * BAND)
        .zip(by_band)
        .enumerate()
        .for_each(|(i, (rows, cells))| {
            for p in rows.as_chunks_mut::<4>().0 {
                p.copy_from_slice(&[background[0], background[1], background[2], 255]);
            }
            let top = i * BAND;
            let bottom = top + rows.len() / (width * 4);
            for (c, rgb) in cells {
                let (x0, x1) = (px(c.x, width), px(c.x + c.w, width));
                let (y0, y1) = (px(c.y, height).max(top), px(c.y + c.h, height).min(bottom));
                let flat = c.id == NONE;
                for y in y0..y1 {
                    let ny = -(2.0 * c.ridge[2] * (y as f32 + 0.5) + c.ridge[3]);
                    let row = &mut rows[(y - top) * width * 4..][x0 * 4..x1 * 4];
                    for (x, p) in (x0..x1).zip(row.as_chunks_mut::<4>().0) {
                        let light = if flat {
                            1.0
                        } else {
                            let nx = -(2.0 * c.ridge[0] * (x as f32 + 0.5) + c.ridge[1]);
                            let cos =
                                (nx * L[0] + ny * L[1] + L[2]) / (nx * nx + ny * ny + 1.0).sqrt();
                            0.35 + 0.8 * cos.max(0.0)
                        };
                        for k in 0..3 {
                            p[k] = (f32::from(rgb[k]) * light).min(255.0) as u8;
                        }
                    }
                }
            }
        });
    img
}

pub fn png(rgba: &[u8], width: usize, height: usize) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut e = png::Encoder::new(&mut out, width as u32, height as u32);
    e.set_color(png::ColorType::Rgba);
    e.set_depth(png::BitDepth::Eight);
    e.set_compression(png::Compression::Fast);
    e.write_header()?.write_image_data(rgba)?;
    Ok(out)
}

/// The deepest cell under a point.
pub fn hit(cells: &[Cell], x: f32, y: f32) -> Option<&Cell> {
    cells
        .iter()
        .filter(|c| c.contains(x, y))
        .max_by_key(|c| c.depth)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::{tests::sample, ROOT};
    use crate::view;

    #[test]
    fn areas_match_sizes() {
        let t = sample();
        for allocated in [true, false] {
            let o = Options {
                allocated,
                ..Default::default()
            };
            let cells = layout(&t, ROOT, 400.0, 300.0, &o);
            let total = weight(t.root(), allocated) as f32;
            for c in &cells {
                let want = 120_000.0 * weight(t.node(c.id), allocated) as f32 / total;
                assert!(
                    (c.w * c.h - want).abs() < 1.0,
                    "{} {want} {c:?}",
                    t.name(c.id)
                );
                assert!(c.x >= -0.01 && c.x + c.w <= 400.01 && c.y + c.h <= 300.01);
            }
            let leaves: f32 = cells.iter().filter(|c| c.leaf).map(|c| c.w * c.h).sum();
            assert!((leaves - 120_000.0).abs() < 2.0);
            // Leaves do not overlap: every point has one.
            for (x, y) in [(1.0, 1.0), (399.0, 299.0), (200.0, 150.0), (13.0, 290.0)] {
                assert_eq!(
                    cells.iter().filter(|c| c.leaf && c.contains(x, y)).count(),
                    1
                );
            }
        }
    }

    #[test]
    fn draws() {
        let t = sample();
        let o = Options {
            free: 240,
            header: 14.0,
            ..Default::default()
        };
        let cells = layout(&t, ROOT, 200.0, 100.0, &o);
        let free = cells.iter().find(|c| c.id == NONE).unwrap();
        assert!((free.w * free.h - 10_000.0).abs() < 1.0);
        let colors = Colors::new(&view::types(&t));
        let img = render(&t, &cells, &colors, (200, 100), [0; 3], false);
        assert_eq!(img.len(), 80_000);
        assert!(img.chunks(4).all(|p| p[3] == 255));
        assert!(png(&img, 200, 100).unwrap().starts_with(b"\x89PNG"));
        assert!(hit(&cells, 5.0, 5.0).unwrap().depth > 0);
        assert!(layout(&t, ROOT, 0.0, 0.0, &o).len() == 1);
    }
}
