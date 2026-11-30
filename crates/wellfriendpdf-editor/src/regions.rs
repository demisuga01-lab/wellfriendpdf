//! Page regions: what a scanned or raster page shows, found on the rendered
//! page (`pageRegions`).
//!
//! A scan has no text objects and one image object, the whole page. The
//! editor still has to let the user pick a line of text, a paragraph, a
//! picture, a stamp or a signature on it, so the page is rendered and read
//! the way a page-layout analyser reads a scan:
//!
//! 1. the paper colour is the most common colour of the page; the local
//!    paper level is measured per tile, so yellowed or unevenly lit scans
//!    keep their faint text;
//! 2. ink is anything clearly darker than the local paper, or clearly
//!    coloured against it (red stamps, blue signatures);
//! 3. ink pixels form connected components (8-connected);
//! 4. components the size of letters are chained into text lines (similar
//!    height, overlapping vertically, small gaps); lines that look like text
//!    (enough letters, letter-height members, a plausible ink density) are
//!    kept and stacked into text blocks;
//! 5. large components (panel frames, photos, logos, signatures) and the
//!    small pieces next to them that no text line took become pictures;
//!    long thin components are rules.
//!
//! Everything is linear in the page's pixels, so it runs on page open in
//! the browser (see `examples/page_regions_bench.rs` for timings).

use serde::Serialize;
use wellfriendpdf_engine::{CancelToken, ContentEngine, PageRegion, RenderDocumentCache, RenderMode};

use crate::error::EditorError;
use crate::ops::{Paint, Rect};

/// Rendering resolution `pageRegions` uses when the caller gives none.
pub const DEFAULT_DPI: u32 = 72;
/// Highest resolution `pageRegions` renders at.
pub const MAX_DPI: u32 = 300;
/// Pages larger than this many pixels at the asked resolution are analysed
/// at a lower one.
const MAX_PIXELS: f64 = 1_000_000.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum RegionKind {
    TextLine,
    TextBlock,
    Picture,
    Rule,
}

/// An indirect object reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ObjectRef {
    pub number: u32,
    pub generation: u16,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Region {
    pub id: u32,
    pub kind: RegionKind,
    /// User-space box.
    #[serde(rename = "box")]
    pub rect: Rect,
    /// The measured ink colour (text lines, blocks and rules).
    pub ink: Option<Paint>,
    /// The raster image drawn under the region, when there is one.
    pub image: Option<ObjectRef>,
    /// The text block a text line belongs to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<u32>,
    /// What a picture is: `panel` (an area closed by a frame, a comic
    /// panel or a framed photo), `balloon` (a closed light area holding
    /// text, a speech balloon or a caption box) or `art` (drawing, photo,
    /// stamp or signature inside or outside panels).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<PictureRole>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PictureRole {
    Panel,
    Balloon,
    Art,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PageRegions {
    pub page: u32,
    /// Raster images cover most of the page and it shows (almost) no real
    /// text: its text and pictures are only pixels.
    pub scanned: bool,
    /// The measured paper colour.
    pub background: Paint,
    pub regions: Vec<Region>,
    /// The resolution the page was analysed at.
    pub dpi: u32,
}

// ---------------------------------------------------------------- pixels

/// A region in pixel space (`[x0, y0, x1, y1)`, top-left origin).
#[derive(Debug, Clone, PartialEq)]
pub struct PixelRegion {
    pub kind: RegionKind,
    pub bbox: [u32; 4],
    pub ink: Option<[u8; 3]>,
    /// Index of the text block (in the returned list) a line belongs to.
    pub parent: Option<usize>,
    pub role: Option<PictureRole>,
}

#[derive(Debug, Clone)]
pub struct Segmentation {
    pub background: [u8; 3],
    pub regions: Vec<PixelRegion>,
}

#[derive(Debug, Clone, Copy)]
struct Component {
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
    pixels: u32,
    core: u32,
    sum: [u64; 3],
    core_sum: [u64; 3],
}

impl Component {
    fn width(&self) -> u32 {
        self.x1 - self.x0
    }
    fn height(&self) -> u32 {
        self.y1 - self.y0
    }
    fn area(&self) -> u64 {
        u64::from(self.width()) * u64::from(self.height())
    }
    fn fill(&self) -> f64 {
        f64::from(self.pixels) / self.area().max(1) as f64
    }
}

#[inline]
fn rgb_at(pixels: &[u8], channels: usize, index: usize) -> [u8; 3] {
    match channels {
        1 => {
            let g = pixels[index];
            [g, g, g]
        }
        _ => {
            let at = index * channels;
            [pixels[at], pixels[at + 1], pixels[at + 2]]
        }
    }
}

#[inline]
fn luma(c: [u8; 3]) -> u8 {
    ((77 * u32::from(c[0]) + 150 * u32::from(c[1]) + 29 * u32::from(c[2])) >> 8) as u8
}

fn find(parent: &mut [u32], mut x: u32) -> u32 {
    while parent[x as usize] != x {
        let next = parent[parent[x as usize] as usize];
        parent[x as usize] = next;
        x = next;
    }
    x
}

fn unite(parent: &mut [u32], a: u32, b: u32) -> u32 {
    let (ra, rb) = (find(parent, a), find(parent, b));
    let (lo, hi) = if ra < rb { (ra, rb) } else { (rb, ra) };
    parent[hi as usize] = lo;
    lo
}

fn median(values: &mut [u32]) -> Option<u32> {
    if values.is_empty() {
        return None;
    }
    let mid = values.len() / 2;
    let (_, m, _) = values.select_nth_unstable(mid);
    Some(*m)
}

/// The paper colour and the ink mask of a page.
struct Ink {
    paper: [u8; 3],
    /// 0 = paper, 1 = ink, 2 = strong ink (used for the ink colour).
    mask: Vec<u8>,
}

fn ink_mask(pixels: &[u8], channels: usize, width: usize, height: usize, scale: f64) -> Ink {
    let n = width * height;
    let mut lumas = vec![0u8; n];
    let mut histogram = [0u32; 256];
    for (index, slot) in lumas.iter_mut().enumerate() {
        let l = luma(rgb_at(pixels, channels, index));
        *slot = l;
        histogram[l as usize] += 1;
    }
    // The darkest ink (2nd percentile) sets how strong the contrast is.
    let mut seen = 0u64;
    let mut dark = 0i32;
    for (level, count) in histogram.iter().enumerate() {
        seen += u64::from(*count);
        if seen * 50 >= n as u64 {
            dark = level as i32;
            break;
        }
    }

    // The paper level of each tile (90th percentile luma): ink covers less
    // than a tenth of a tile of text.
    let tile = ((16.0 * scale).round() as usize).clamp(8, 64);
    let tiles_x = width.div_ceil(tile);
    let tiles_y = height.div_ceil(tile);
    let mut p90s = vec![255i32; tiles_x * tiles_y];
    let mut local = [0u32; 256];
    for ty in 0..tiles_y {
        for tx in 0..tiles_x {
            local.fill(0);
            let (x0, y0) = (tx * tile, ty * tile);
            let (x1, y1) = ((x0 + tile).min(width), (y0 + tile).min(height));
            for y in y0..y1 {
                for &l in &lumas[y * width + x0..y * width + x1] {
                    local[l as usize] += 1;
                }
            }
            let total = ((x1 - x0) * (y1 - y0)) as u32;
            let mut seen = 0u32;
            for (level, c) in local.iter().enumerate() {
                seen += *c;
                if seen * 10 >= total * 9 {
                    p90s[ty * tiles_x + tx] = level as i32;
                    break;
                }
            }
        }
    }
    // The paper is the most common tile level (a sheet scanned on a lighter
    // scanner bed, or a page with a white margin, keeps its own paper).
    // Counted over the middle of the page (the scanner bed shows at the
    // edges), over a wide window (a sheet's paper is uneven, the bed flat).
    let mut tile_histogram = [0u32; 256];
    for ty in 0..tiles_y {
        for tx in 0..tiles_x {
            let central = tx * 10 >= tiles_x && tx * 10 < tiles_x * 9 && ty * 10 >= tiles_y && ty * 10 < tiles_y * 9;
            if central || tiles_x < 10 || tiles_y < 10 {
                tile_histogram[p90s[ty * tiles_x + tx] as usize] += 1;
            }
        }
    }
    let smoothed: Vec<u32> = (0..256usize)
        .map(|i| (i.saturating_sub(10)..=(i + 10).min(255)).map(|j| tile_histogram[j]).sum())
        .collect();
    let paper_level = (0..256).max_by_key(|&i| (smoothed[i], i)).unwrap_or(255) as i32;
    let threshold = (((paper_level - dark) as f64) * 0.3).clamp(24.0, 90.0) as i32;
    // Paper tiles keep their own level; tiles brighter than the paper (the
    // scanner bed around a sheet) are not ink; tiles darker than it are
    // inside pictures, whose pixels are ink against the paper.
    let levels: Vec<i32> = p90s
        .iter()
        .map(|&level| if level >= paper_level - 30 { level } else { paper_level })
        .collect();
    let mut sum = [0u64; 3];
    let mut count = 0u64;
    let stride = ((n / 60_000).max(1)) | 1;
    for index in (0..n).step_by(stride) {
        if (i32::from(lumas[index]) - paper_level).abs() <= 6 {
            let c = rgb_at(pixels, channels, index);
            for k in 0..3 {
                sum[k] += u64::from(c[k]);
            }
            count += 1;
        }
    }
    let paper = if count == 0 {
        [paper_level as u8; 3]
    } else {
        [(sum[0] / count) as u8, (sum[1] / count) as u8, (sum[2] / count) as u8]
    };
    // Tiles clearly brighter than the paper are outside the sheet (the
    // scanner bed); the sheet's shadowed edge next to them is not content.
    let bright: Vec<bool> = p90s.iter().map(|&level| level > paper_level + 30).collect();
    // Only bright areas reaching the page border (a light balloon or a lit
    // patch inside the sheet is still the sheet).
    let mut outside = vec![false; tiles_x * tiles_y];
    let mut stack: Vec<usize> = (0..tiles_x * tiles_y)
        .filter(|&t| {
            let (tx, ty) = (t % tiles_x, t / tiles_x);
            bright[t] && (tx == 0 || ty == 0 || tx + 1 == tiles_x || ty + 1 == tiles_y)
        })
        .collect();
    while let Some(t) = stack.pop() {
        if outside[t] {
            continue;
        }
        outside[t] = true;
        let (tx, ty) = (t % tiles_x, t / tiles_x);
        let mut visit = |x: usize, y: usize| {
            let u = y * tiles_x + x;
            if bright[u] && !outside[u] {
                stack.push(u);
            }
        };
        if tx > 0 {
            visit(tx - 1, ty);
        }
        if ty > 0 {
            visit(tx, ty - 1);
        }
        if tx + 1 < tiles_x {
            visit(tx + 1, ty);
        }
        if ty + 1 < tiles_y {
            visit(tx, ty + 1);
        }
    }
    let near_outside: Vec<bool> = (0..tiles_x * tiles_y)
        .map(|t| {
            let (tx, ty) = ((t % tiles_x) as isize, (t / tiles_x) as isize);
            (-1..=1).any(|dy| {
                (-1..=1).any(|dx| {
                    let (x, y) = (tx + dx, ty + dy);
                    x >= 0 && y >= 0 && (x as usize) < tiles_x && (y as usize) < tiles_y && outside[y as usize * tiles_x + x as usize]
                })
            })
        })
        .collect();
    let mut mask = vec![0u8; n];
    let paper_i = paper.map(i32::from);
    for y in 0..height {
        let row = y * width;
        let ty = y / tile;
        for x in 0..width {
            let index = row + x;
            if near_outside[ty * tiles_x + x / tile] {
                continue;
            }
            let background = levels[ty * tiles_x + x / tile];
            let l = i32::from(lumas[index]);
            let darker = background - l;
            // Coloured ink (stamps, highlights, blue signatures), never
            // what is brighter than its paper.
            let coloured = if channels >= 3 && l <= background + 8 {
                let c = rgb_at(pixels, channels, index);
                let distance = (i32::from(c[0]) - paper_i[0]).abs() + (i32::from(c[1]) - paper_i[1]).abs() + (i32::from(c[2]) - paper_i[2]).abs();
                let spread = i32::from(c[0].max(c[1]).max(c[2])) - i32::from(c[0].min(c[1]).min(c[2]));
                let paper_spread = paper_i[0].max(paper_i[1]).max(paper_i[2]) - paper_i[0].min(paper_i[1]).min(paper_i[2]);
                if spread > paper_spread + 40 { distance } else { 0 }
            } else {
                0
            };
            mask[index] = if darker >= 2 * threshold || coloured > 200 {
                2
            } else if darker >= threshold || coloured > 120 {
                1
            } else {
                0
            };
        }
    }
    Ink { paper, mask }
}

/// Take long thin horizontal and vertical strokes out of `mask`; returns
/// their mask. A stroke pixel lies on a run of ink at least `8 ×` a letter
/// long one way and at most a few pixels thick the other way.
fn thin_lines(mask: &mut [u8], width: usize, height: usize, scale: f64) -> Vec<u8> {
    let long = ((100.0 * scale) as usize).max(30);
    let thin = ((4.0 * scale).ceil() as usize).max(3);
    let mut horizontal = vec![0u16; width * height];
    let mut vertical = vec![0u16; width * height];
    for y in 0..height {
        let row = y * width;
        let mut x = 0;
        while x < width {
            if mask[row + x] == 0 {
                x += 1;
                continue;
            }
            let start = x;
            while x < width && mask[row + x] != 0 {
                x += 1;
            }
            let run = (x - start).min(u16::MAX as usize) as u16;
            horizontal[row + start..row + x].fill(run);
        }
    }
    for x in 0..width {
        let mut y = 0;
        while y < height {
            if mask[y * width + x] == 0 {
                y += 1;
                continue;
            }
            let start = y;
            while y < height && mask[y * width + x] != 0 {
                y += 1;
            }
            let run = (y - start).min(u16::MAX as usize) as u16;
            for k in start..y {
                vertical[k * width + x] = run;
            }
        }
    }
    let mut lines = vec![0u8; width * height];
    for index in 0..width * height {
        let (h, v) = (usize::from(horizontal[index]), usize::from(vertical[index]));
        if (h >= long && v <= thin) || (v >= long && h <= thin) {
            lines[index] = mask[index];
        }
    }
    for index in 0..width * height {
        if lines[index] != 0 {
            mask[index] = 0;
        }
    }
    lines
}

/// Connected components of the ink mask (8-connected), with a label per
/// pixel (`u32::MAX` for paper).
fn components(pixels: &[u8], channels: usize, mask: &[u8], width: usize, height: usize) -> (Vec<Component>, Vec<u32>) {
    let mut labels = vec![u32::MAX; width * height];
    let mut parent: Vec<u32> = Vec::new();
    for y in 0..height {
        for x in 0..width {
            let index = y * width + x;
            if mask[index] == 0 {
                continue;
            }
            let mut label = u32::MAX;
            let join = |label: &mut u32, other: u32, parent: &mut Vec<u32>| {
                if other == u32::MAX {
                    return;
                }
                *label = if *label == u32::MAX { other } else { unite(parent, *label, other) };
            };
            if x > 0 {
                join(&mut label, labels[index - 1], &mut parent);
            }
            if y > 0 {
                let up = index - width;
                if x > 0 {
                    join(&mut label, labels[up - 1], &mut parent);
                }
                join(&mut label, labels[up], &mut parent);
                if x + 1 < width {
                    join(&mut label, labels[up + 1], &mut parent);
                }
            }
            if label == u32::MAX {
                label = parent.len() as u32;
                parent.push(label);
            }
            labels[index] = label;
        }
    }
    // Compact the roots and gather each component's statistics.
    let mut compact = vec![u32::MAX; parent.len()];
    let mut out: Vec<Component> = Vec::new();
    for label in 0..parent.len() as u32 {
        let root = find(&mut parent, label);
        if compact[root as usize] == u32::MAX {
            compact[root as usize] = out.len() as u32;
            out.push(Component {
                x0: u32::MAX,
                y0: u32::MAX,
                x1: 0,
                y1: 0,
                pixels: 0,
                core: 0,
                sum: [0; 3],
                core_sum: [0; 3],
            });
        }
        compact[label as usize] = compact[root as usize];
    }
    for y in 0..height {
        for x in 0..width {
            let index = y * width + x;
            let label = labels[index];
            if label == u32::MAX {
                continue;
            }
            let id = compact[label as usize];
            labels[index] = id;
            let c = &mut out[id as usize];
            let (xu, yu) = (x as u32, y as u32);
            c.x0 = c.x0.min(xu);
            c.y0 = c.y0.min(yu);
            c.x1 = c.x1.max(xu + 1);
            c.y1 = c.y1.max(yu + 1);
            c.pixels += 1;
            let rgb = rgb_at(pixels, channels, index);
            for k in 0..3 {
                c.sum[k] += u64::from(rgb[k]);
            }
            if mask[index] == 2 {
                c.core += 1;
                for k in 0..3 {
                    c.core_sum[k] += u64::from(rgb[k]);
                }
            }
        }
    }
    (out, labels)
}

#[derive(Debug, Clone)]
struct Line {
    members: Vec<usize>,
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
    /// The vertical extent of the letter-height members.
    core: [u32; 2],
}

fn overlap(a: [u32; 2], b: [u32; 2]) -> u32 {
    a[1].min(b[1]).saturating_sub(a[0].max(b[0]))
}

fn union_box(a: [u32; 4], b: [u32; 4]) -> [u32; 4] {
    [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]
}

fn gap(a: [u32; 4], b: [u32; 4]) -> u32 {
    let dx = a[0].max(b[0]).saturating_sub(a[2].min(b[2]));
    let dy = a[1].max(b[1]).saturating_sub(a[3].min(b[3]));
    dx.max(dy)
}

fn ink_of(components: &[Component], members: &[usize]) -> Option<[u8; 3]> {
    let (mut sum, mut count) = ([0u64; 3], 0u64);
    for &m in members {
        let c = &components[m];
        let (s, n) = if c.core > 0 { (c.core_sum, c.core) } else { (c.sum, c.pixels) };
        for k in 0..3 {
            sum[k] += s[k];
        }
        count += u64::from(n);
    }
    (count > 0).then(|| [(sum[0] / count) as u8, (sum[1] / count) as u8, (sum[2] / count) as u8])
}

/// Segment rendered page pixels (`channels` 1, 3 or 4, rows top to bottom)
/// rendered at `dpi`.
pub fn segment(pixels: &[u8], channels: usize, width: usize, height: usize, dpi: f64) -> Segmentation {
    let scale = (dpi / 72.0).max(0.25);
    if width == 0 || height == 0 || pixels.len() < width * height * channels.max(1) {
        return Segmentation { background: [255; 3], regions: Vec::new() };
    }
    let mut ink = ink_mask(pixels, channels, width, height, scale);
    // Long thin strokes (panel frames, table borders, form lines) are rules:
    // taken out first, so the pictures and text they touch stay apart.
    let lines = thin_lines(&mut ink.mask, width, height, scale);
    // The rim of a scan (the sheet's shadowed edge, the scanner lid) is
    // not content: a thin band along the page border is left out.
    let band_x = (width / 100).max(3);
    let band_y = (height / 100).max(3);
    for y in 0..height {
        let row = y * width;
        if y < band_y || y + band_y >= height {
            ink.mask[row..row + width].fill(0);
        } else {
            ink.mask[row..row + band_x].fill(0);
            ink.mask[row + width - band_x..row + width].fill(0);
        }
    }
    let (comps, labels) = components(pixels, channels, &ink.mask, width, height);
    let (line_comps, _) = components(pixels, channels, &lines, width, height);
    let full: Vec<bool> = ink.mask.iter().zip(&lines).map(|(a, b)| *a != 0 || *b != 0).collect();

    // Letter-sized components set the typical text height.
    let min_letter = (3.0 * scale).round().max(2.0) as u32;
    let max_letter = (64.0 * scale).round() as u32;
    // Letters (and handwritten words) share a height; their median is the
    // text height.
    let mut heights: Vec<u32> = comps
        .iter()
        .filter(|c| (min_letter..=max_letter).contains(&c.height()) && c.pixels >= 4 && c.width() <= max_letter * 8)
        .map(Component::height)
        .collect();
    let text_height = median(&mut heights).unwrap_or((9.0 * scale) as u32).max(min_letter);
    let noise = ((1.5 * scale * scale).round() as u32).max(2);

    #[derive(Clone, Copy, PartialEq)]
    enum Class {
        Noise,
        Letter,
        Rule,
        Big,
    }
    let big_side = (text_height * 5).max((40.0 * scale) as u32);
    let classes: Vec<Class> = comps
        .iter()
        .map(|c| {
            let (w, h) = (c.width(), c.height());
            let thin = (3.0 * scale).ceil().max(2.0) as u32;
            if c.pixels < noise && w <= 2 && h <= 2 {
                Class::Noise
            } else if (w >= 12 * h.max(1) && h <= thin.max(text_height / 3) && w >= text_height * 3)
                || (h >= 12 * w.max(1) && w <= thin.max(text_height / 3) && h >= text_height * 3)
            {
                if c.fill() >= 0.5 { Class::Rule } else { Class::Big }
            } else if h > big_side || (w > big_side * 2 && h > text_height * 4) || w > big_side * 12 {
                Class::Big
            } else {
                Class::Letter
            }
        })
        .collect();

    // Chain letters into lines, left to right.
    let mut order: Vec<usize> = (0..comps.len()).filter(|&i| classes[i] == Class::Letter).collect();
    order.sort_by_key(|&i| (comps[i].x0, comps[i].y0));
    let mut lines: Vec<Line> = Vec::new();
    let mut active: Vec<usize> = Vec::new();
    for &i in &order {
        let c = &comps[i];
        let span = [c.y0, c.y1];
        let letter_height = c.height() >= text_height / 2;
        active.retain(|&l| {
            let line = &lines[l];
            let height = (line.core[1] - line.core[0]).max(1);
            c.x0 <= line.x1 + height * 2
        });
        let mut best: Option<(usize, u32)> = None;
        for &l in &active {
            let line = &lines[l];
            let height = (line.core[1] - line.core[0]).max(1);
            if c.x0 > line.x1 + (height * 6 / 5).max(2) {
                continue;
            }
            let shared = overlap(span, line.core);
            let needed = if letter_height {
                // Same text size: most of the shorter one overlaps.
                if c.height() * 5 > height * 12 || height * 5 > c.height() * 12 {
                    continue;
                }
                c.height().min(height) / 2
            } else {
                // Punctuation, dots and accents sit inside the line's box.
                if overlap(span, [line.y0.saturating_sub(height / 3), line.y1 + height / 3]) < c.height().max(1) {
                    continue;
                }
                0
            };
            if (shared > needed || (!letter_height && shared == 0 && needed == 0)) && best.is_none_or(|(_, s)| shared > s) {
                best = Some((l, shared));
            }
        }
        match best {
            Some((l, _)) => {
                let line = &mut lines[l];
                line.members.push(i);
                line.x0 = line.x0.min(c.x0);
                line.y0 = line.y0.min(c.y0);
                line.x1 = line.x1.max(c.x1);
                line.y1 = line.y1.max(c.y1);
                if letter_height {
                    line.core = [line.core[0].min(c.y0), line.core[1].max(c.y1)];
                }
            }
            None => {
                if !letter_height && c.height() < min_letter {
                    continue;
                }
                lines.push(Line { members: vec![i], x0: c.x0, y0: c.y0, x1: c.x1, y1: c.y1, core: [c.y0, c.y1] });
                active.push(lines.len() - 1);
            }
        }
    }

    // Keep the lines that look like text.
    let mut taken = vec![false; comps.len()];
    let mut kept: Vec<Line> = Vec::new();
    for line in lines {
        let height = line.y1 - line.y0;
        let width = line.x1 - line.x0;
        let mut member_heights: Vec<u32> = line.members.iter().map(|&m| comps[m].height()).collect();
        let tall = median(&mut member_heights).unwrap_or(0);
        let letters = line.members.iter().filter(|&&m| comps[m].height() * 2 >= tall).count();
        let ink_pixels: u64 = line.members.iter().map(|&m| u64::from(comps[m].pixels)).sum();
        let density = ink_pixels as f64 / (u64::from(width) * u64::from(height)).max(1) as f64;
        // Letters of one line are mostly separate: the gaps between them
        // are small next to their height.
        let looks_like_text = height >= min_letter
            && height <= max_letter * 2
            && tall * 2 >= height
            && (0.06..=0.75).contains(&density)
            && (letters >= 2 && width >= height
                || letters == 1 && width >= height * 2 && width <= height * 30 && density <= 0.6);
        if !looks_like_text {
            continue;
        }
        for &m in &line.members {
            taken[m] = true;
        }
        kept.push(line);
    }
    // A line drawn into a picture (hatching touching a panel's art) is part
    // of that picture: its box is largely a big component's pixels.
    let big_pixels_in = |line: &Line| -> u64 {
        let mut count = 0u64;
        for y in line.y0..line.y1 {
            let row = y as usize * width;
            for x in line.x0..line.x1 {
                let label = labels[row + x as usize];
                if label != u32::MAX && classes[label as usize] == Class::Big {
                    count += 1;
                }
            }
        }
        count
    };
    let mut lines: Vec<Line> = Vec::new();
    for line in kept {
        let area = u64::from(line.x1 - line.x0) * u64::from(line.y1 - line.y0);
        if big_pixels_in(&line) * 6 > area {
            for &m in &line.members {
                taken[m] = false;
            }
            continue;
        }
        lines.push(line);
    }

    // Text blocks: lines stacked at a regular pitch that overlap horizontally.
    lines.sort_by_key(|l| (l.y0, l.x0));
    let mut block_of: Vec<u32> = (0..lines.len() as u32).collect();
    for a in 0..lines.len() {
        for b in a + 1..lines.len() {
            let (la, lb) = (&lines[a], &lines[b]);
            let ha = la.core[1] - la.core[0];
            let hb = lb.core[1] - lb.core[0];
            if lb.y0 > la.y1 + ha.max(hb) * 2 {
                break;
            }
            let vgap = lb.y0.saturating_sub(la.y1);
            let similar = ha * 5 <= hb * 8 && hb * 5 <= ha * 8;
            let horizontal = overlap([la.x0, la.x1], [lb.x0, lb.x1]) > 0 || la.x0.abs_diff(lb.x0) <= ha.max(hb);
            if similar && horizontal && vgap <= ha.max(hb) * 6 / 5 && overlap([la.y0, la.y1], [lb.y0, lb.y1]) * 2 < ha.min(hb) {
                unite(&mut block_of, a as u32, b as u32);
            }
        }
    }

    let mut regions: Vec<PixelRegion> = Vec::new();
    let mut groups: std::collections::BTreeMap<u32, Vec<usize>> = std::collections::BTreeMap::new();
    for index in 0..lines.len() {
        let root = find(&mut block_of, index as u32);
        groups.entry(root).or_default().push(index);
    }
    for members in groups.values() {
        let parent = if members.len() >= 2 {
            let mut bbox = [u32::MAX, u32::MAX, 0, 0];
            let mut all = Vec::new();
            for &m in members {
                let l = &lines[m];
                bbox = union_box(bbox, [l.x0, l.y0, l.x1, l.y1]);
                all.extend(l.members.iter().copied());
            }
            regions.push(PixelRegion { kind: RegionKind::TextBlock, bbox, ink: ink_of(&comps, &all), parent: None, role: None });
            Some(regions.len() - 1)
        } else {
            None
        };
        for &m in members {
            let l = &lines[m];
            regions.push(PixelRegion {
                kind: RegionKind::TextLine,
                bbox: [l.x0, l.y0, l.x1, l.y1],
                ink: ink_of(&comps, &l.members),
                parent,
                role: None,
            });
        }
    }

    // Rules: the long thin strokes taken out, and thin components.
    for (i, c) in line_comps.iter().enumerate() {
        if c.width().max(c.height()) >= (24.0 * scale) as u32 {
            regions.push(PixelRegion { kind: RegionKind::Rule, bbox: [c.x0, c.y0, c.x1, c.y1], ink: ink_of(&line_comps, &[i]), parent: None, role: None });
        }
    }
    for (i, c) in comps.iter().enumerate() {
        if classes[i] == Class::Rule {
            regions.push(PixelRegion { kind: RegionKind::Rule, bbox: [c.x0, c.y0, c.x1, c.y1], ink: ink_of(&comps, &[i]), parent: None, role: None });
        }
    }

    // Panels and balloons: areas closed by frames and outlines.
    let line_boxes: Vec<[u32; 4]> = regions.iter().filter(|r| r.kind == RegionKind::TextLine).map(|r| r.bbox).collect();
    let rule_boxes: Vec<[u32; 4]> = regions.iter().filter(|r| r.kind == RegionKind::Rule).map(|r| r.bbox).collect();
    let (panels, balloons) = panels_and_balloons(&full, width, height, &line_boxes, &rule_boxes, text_height);
    for (bbox, framed) in &panels {
        regions.push(PixelRegion { kind: RegionKind::Picture, bbox: *bbox, ink: None, parent: None, role: Some(if *framed { PictureRole::Panel } else { PictureRole::Art }) });
    }
    for bbox in &balloons {
        regions.push(PixelRegion { kind: RegionKind::Picture, bbox: *bbox, ink: None, parent: None, role: Some(PictureRole::Balloon) });
    }
    let panel_of = |b: [u32; 4]| -> Option<usize> {
        let (cx, cy) = ((b[0] + b[2]) / 2, (b[1] + b[3]) / 2);
        panels.iter().position(|(p, _)| p[0] <= cx && cx < p[2] && p[1] <= cy && cy < p[3])
    };
    let in_balloon = |b: [u32; 4]| balloons.iter().any(|p| p[0] <= b[0] && b[2] <= p[2] && p[1] <= b[1] && b[3] <= p[3]);

    // Art: big components, merged with what touches them and with the
    // leftover pieces nearby (within one panel); isolated leftovers large
    // enough on their own.
    let mut pieces: Vec<[u32; 4]> = Vec::new();
    let mut weight: Vec<u64> = Vec::new();
    let mut seeded: Vec<bool> = Vec::new();
    for (i, c) in comps.iter().enumerate() {
        let leftover = classes[i] == Class::Letter && !taken[i];
        // The outline of a scanned sheet (its shadowed edge) spans the page
        // with almost no ink inside: it is not a picture.
        let edge = (c.width() as usize * 10 >= width * 8 || c.height() as usize * 10 >= height * 8) && c.fill() < 0.08;
        let piece = [c.x0, c.y0, c.x1, c.y1];
        // A panel's frame and a balloon's outline are those regions already.
        let outline = panels.iter().any(|(p, framed)| *framed && gap(*p, piece) == 0 && c.width() * 10 >= (p[2] - p[0]) * 9 && c.height() * 10 >= (p[3] - p[1]) * 9)
            || balloons.iter().any(|p| c.width() * 10 >= (p[2] - p[0]) * 8 && c.height() * 10 >= (p[3] - p[1]) * 8 && gap(*p, piece) == 0);
        if (classes[i] == Class::Big || leftover) && !edge && !outline && !in_balloon(piece) {
            pieces.push(piece);
            weight.push(u64::from(c.pixels));
            seeded.push(classes[i] == Class::Big);
        }
    }
    let join_gap = (text_height / 2).max((2.0 * scale) as u32);
    let mut piece_root: Vec<u32> = (0..pieces.len() as u32).collect();
    let mut by_x: Vec<usize> = (0..pieces.len()).collect();
    by_x.sort_by_key(|&i| pieces[i][0]);
    for a in 0..by_x.len() {
        let pa = pieces[by_x[a]];
        for &b in &by_x[a + 1..] {
            let pb = pieces[b];
            if pb[0] > pa[2] + join_gap {
                break;
            }
            if gap(pa, pb) <= join_gap && panel_of(pa) == panel_of(pb) {
                unite(&mut piece_root, by_x[a] as u32, b as u32);
            }
        }
    }
    let mut merged: std::collections::BTreeMap<u32, ([u32; 4], u64, bool)> = std::collections::BTreeMap::new();
    for i in 0..pieces.len() {
        let root = find(&mut piece_root, i as u32);
        let entry = merged.entry(root).or_insert(([u32::MAX, u32::MAX, 0, 0], 0, false));
        entry.0 = union_box(entry.0, pieces[i]);
        entry.1 += weight[i];
        entry.2 |= seeded[i];
    }
    // Boxes that overlap merge too (a photo with light areas in it).
    let mut boxes: Vec<([u32; 4], u64, bool)> = merged.into_values().collect();
    loop {
        let mut changed = false;
        let mut a = 0;
        while a < boxes.len() {
            let mut b = a + 1;
            while b < boxes.len() {
                if panel_of(boxes[a].0) == panel_of(boxes[b].0) && gap(boxes[a].0, boxes[b].0) == 0 && overlap([boxes[a].0[0], boxes[a].0[2]], [boxes[b].0[0], boxes[b].0[2]]) > 0 && overlap([boxes[a].0[1], boxes[a].0[3]], [boxes[b].0[1], boxes[b].0[3]]) > 0 {
                    let other = boxes.swap_remove(b);
                    boxes[a].0 = union_box(boxes[a].0, other.0);
                    boxes[a].1 += other.1;
                    boxes[a].2 |= other.2;
                    changed = true;
                } else {
                    b += 1;
                }
            }
            a += 1;
        }
        if !changed {
            break;
        }
    }
    // Art pixels on a coarse grid: pictures joined by their frames or by a
    // long stroke are cut apart at the empty gutters between them (XY-cut).
    const CELL: usize = 4;
    let (grid_w, grid_h) = (width.div_ceil(CELL), height.div_ceil(CELL));
    let art: Vec<bool> = (0..comps.len()).map(|i| classes[i] == Class::Big || (classes[i] == Class::Letter && !taken[i])).collect();
    let mut grid = vec![false; grid_w * grid_h];
    for y in 0..height {
        for x in 0..width {
            let label = labels[y * width + x];
            if label != u32::MAX && art[label as usize] {
                grid[(y / CELL) * grid_w + x / CELL] = true;
            }
        }
    }
    let gutter = ((text_height as usize).div_ceil(CELL)).max(2);
    let min_side = text_height * 2;
    for (bbox, pixels, seeded) in boxes {
        let cells = [bbox[0] as usize / CELL, bbox[1] as usize / CELL, (bbox[2] as usize).div_ceil(CELL).min(grid_w), (bbox[3] as usize).div_ceil(CELL).min(grid_h)];
        let mut parts = Vec::new();
        xy_cut(&grid, grid_w, cells, gutter, 0, &mut parts);
        let single = parts.len() <= 1;
        for part in parts {
            let part_box = if single {
                bbox
            } else {
                [(part[0] * CELL) as u32, (part[1] * CELL) as u32, ((part[2] * CELL) as u32).min(width as u32), ((part[3] * CELL) as u32).min(height as u32)]
            };
            let (w, h) = (part_box[2] - part_box[0], part_box[3] - part_box[1]);
            let substantial = if single {
                seeded || (w >= min_side && h >= min_side && pixels >= u64::from(text_height * text_height))
            } else {
                w >= min_side && h >= min_side
            };
            let duplicate = panels.iter().any(|(p, _)| {
                let shared = u64::from(overlap([p[0], p[2]], [part_box[0], part_box[2]])) * u64::from(overlap([p[1], p[3]], [part_box[1], part_box[3]]));
                let area = |b: [u32; 4]| u64::from(b[2] - b[0]) * u64::from(b[3] - b[1]);
                shared * 10 >= area(*p).max(area(part_box)) * 9
            });
            if substantial && w >= min_letter && h >= min_letter && !duplicate {
                regions.push(PixelRegion { kind: RegionKind::Picture, bbox: part_box, ink: None, parent: None, role: Some(PictureRole::Art) });
            }
        }
    }
    Segmentation { background: ink.paper, regions }
}

/// Areas closed off from the page margins by ink (comic panels, framed
/// pictures), and closed light areas inside them that hold text (speech
/// balloons, caption boxes); a text block in a panel whose balloon is open
/// gets its padded box as the balloon. Works on 2 px cells: the paper
/// reachable from the page border is the gutter; what it cannot reach is
/// inside a frame.
fn panels_and_balloons(full: &[bool], width: usize, height: usize, lines: &[[u32; 4]], rules: &[[u32; 4]], text_height: u32) -> (Vec<([u32; 4], bool)>, Vec<[u32; 4]>) {
    const C: usize = 2;
    let (gw, gh) = (width.div_ceil(C), height.div_ceil(C));
    let mut ink = vec![false; gw * gh];
    for y in 0..height {
        for x in 0..width {
            if full[y * width + x] {
                ink[(y / C) * gw + x / C] = true;
            }
        }
    }
    // 0 = not reached, 1 = gutter (paper reached from the border).
    let mut reached = vec![false; gw * gh];
    let mut stack: Vec<usize> = Vec::new();
    for x in 0..gw {
        stack.push(x);
        stack.push((gh - 1) * gw + x);
    }
    for y in 0..gh {
        stack.push(y * gw);
        stack.push(y * gw + gw - 1);
    }
    while let Some(c) = stack.pop() {
        if reached[c] || ink[c] {
            continue;
        }
        reached[c] = true;
        let (x, y) = (c % gw, c / gw);
        if x > 0 { stack.push(c - 1); }
        if x + 1 < gw { stack.push(c + 1); }
        if y > 0 { stack.push(c - gw); }
        if y + 1 < gh { stack.push(c + gw); }
    }
    // Components of what the gutter does not reach.
    let mut label = vec![u32::MAX; gw * gh];
    let mut areas: Vec<([usize; 4], usize, usize)> = Vec::new(); // box, cells, paper cells
    for start in 0..gw * gh {
        if reached[start] || label[start] != u32::MAX {
            continue;
        }
        let id = areas.len() as u32;
        let mut b = [usize::MAX, usize::MAX, 0, 0];
        let (mut cells, mut paper) = (0, 0);
        stack.push(start);
        label[start] = id;
        while let Some(c) = stack.pop() {
            let (x, y) = (c % gw, c / gw);
            b = [b[0].min(x), b[1].min(y), b[2].max(x + 1), b[3].max(y + 1)];
            cells += 1;
            paper += usize::from(!ink[c]);
            let mut visit = |n: usize| {
                if !reached[n] && label[n] == u32::MAX {
                    label[n] = id;
                    stack.push(n);
                }
            };
            if x > 0 { visit(c - 1); }
            if x + 1 < gw { visit(c + 1); }
            if y > 0 { visit(c - gw); }
            if y + 1 < gh { visit(c + gw); }
        }
        areas.push((b, cells, paper));
    }
    let to_px = |b: [usize; 4]| [(b[0] * C) as u32, (b[1] * C) as u32, ((b[2] * C).min(width)) as u32, ((b[3] * C).min(height)) as u32];
    let min_side = (text_height as usize * 6).max(24) / C;
    let page_cells = gw * gh;
    let mut panels = Vec::new();
    let mut panel_ids = Vec::new();
    for (id, (b, cells, paper)) in areas.iter().enumerate() {
        let (w, h) = (b[2] - b[0], b[3] - b[1]);
        // Big enough, and not the whole sheet (a page without gutters).
        if w >= min_side && h >= min_side && *cells * 100 >= page_cells && *cells * 10 <= page_cells * 9 {
            // A frame encloses paper; a solid photo or drawing is art.
            let framed = *paper * 4 >= *cells;
            // Panels that share a frame line (no gutter between them) are
            // cut apart at the long rules crossing them.
            let mut parts = vec![to_px(*b)];
            if framed {
                parts = split_at_rules(to_px(*b), rules, 0);
            }
            for part in parts {
                panels.push((part, framed));
                panel_ids.push(id as u32);
            }
        }
    }
    // Balloons: paper inside a panel closed off from the panel's own
    // background, holding a text line.
    let mut balloons: Vec<[u32; 4]> = Vec::new();
    let mut seen = vec![false; gw * gh];
    for line in lines {
        let (cx, cy) = (((line[0] + line[2]) / 2) as usize / C, ((line[1] + line[3]) / 2) as usize / C);
        if cx >= gw || cy >= gh {
            continue;
        }
        let (px_, py_) = ((cx * C) as u32, (cy * C) as u32);
        let Some(panel) = panel_ids
            .iter()
            .enumerate()
            .position(|(i, id)| *id == label[cy * gw + cx] && panels[i].0[0] <= px_ && px_ < panels[i].0[2] && panels[i].0[1] <= py_ && py_ < panels[i].0[3])
        else {
            continue;
        };
        if balloons.iter().any(|b| (b[0] as usize) <= cx * C && cx * C < b[2] as usize && (b[1] as usize) <= cy * C && cy * C < b[3] as usize) {
            continue;
        }
        let panel_box = panels[panel].0;
        // Paper cells around the line, flooded inside the panel.
        let seed = (line[1] as usize / C..(line[3] as usize).div_ceil(C).min(gh))
            .flat_map(|y| (line[0] as usize / C..(line[2] as usize).div_ceil(C).min(gw)).map(move |x| y * gw + x))
            .find(|&c| !ink[c] && !seen[c]);
        let Some(seed) = seed else { continue };
        let mut b = [usize::MAX, usize::MAX, 0, 0];
        let mut cells = 0usize;
        let mut leaked = false;
        let limit = ((panel_box[2] - panel_box[0]) as usize / C) * ((panel_box[3] - panel_box[1]) as usize / C) / 2;
        let mut flooded = Vec::new();
        stack.push(seed);
        while let Some(c) = stack.pop() {
            if seen[c] || ink[c] || reached[c] {
                if reached[c] {
                    leaked = true;
                }
                continue;
            }
            seen[c] = true;
            flooded.push(c);
            let (x, y) = (c % gw, c / gw);
            b = [b[0].min(x), b[1].min(y), b[2].max(x + 1), b[3].max(y + 1)];
            cells += 1;
            if cells > limit {
                leaked = true;
                break;
            }
            if x > 0 { stack.push(c - 1); }
            if x + 1 < gw { stack.push(c + 1); }
            if y > 0 { stack.push(c - gw); }
            if y + 1 < gh { stack.push(c + gw); }
        }
        stack.clear();
        let pad = (text_height / 2).max(2);
        // A closed balloon is little more than its text; a larger closed
        // area is the panel's own background.
        if !leaked && b[0] != usize::MAX {
            let px = to_px(b);
            let text_area: u64 = lines
                .iter()
                .filter(|l| l[0] >= px[0] && l[2] <= px[2] && l[1] >= px[1] && l[3] <= px[3])
                .map(|l| u64::from(l[2] - l[0]) * u64::from(l[3] - l[1]))
                .sum();
            if (cells * C * C) as u64 > text_area * 8 {
                leaked = true;
            }
        }
        if !leaked && b[0] != usize::MAX {
            // The outline around the light area belongs to the balloon.
            let px = to_px(b);
            balloons.push([px[0].saturating_sub(3), px[1].saturating_sub(3), (px[2] + 3).min(width as u32), (px[3] + 3).min(height as u32)]);
        } else {
            // An open balloon: the text with a margin.
            for c in flooded {
                seen[c] = false;
            }
            let block: Vec<&[u32; 4]> = lines
                .iter()
                .filter(|l| (l[0] + l[2]) / 2 >= panel_box[0] && (l[0] + l[2]) / 2 < panel_box[2] && gap(**l, *line) <= text_height * 2)
                .collect();
            let mut bb = *line;
            for l in block {
                bb = union_box(bb, *l);
            }
            balloons.push([bb[0].saturating_sub(pad), bb[1].saturating_sub(pad), (bb[2] + pad).min(width as u32), (bb[3] + pad).min(height as u32)]);
        }
    }
    (panels, balloons)
}

/// Cut a panel at the frame lines crossing it: rule segments at one
/// position (within 4 px) that together run most of its height (or width),
/// away from its edges. Segments broken where artwork touches the frame
/// still add up.
fn split_at_rules(p: [u32; 4], rules: &[[u32; 4]], depth: usize) -> Vec<[u32; 4]> {
    if depth > 8 {
        return vec![p];
    }
    let (pw, ph) = (p[2] - p[0], p[3] - p[1]);
    let inside = |r: &&[u32; 4]| r[0] < p[2] && r[2] > p[0] && r[1] < p[3] && r[3] > p[1];
    for vertical in [true, false] {
        let mut segments: Vec<(u32, u32, [u32; 4])> = rules
            .iter()
            .filter(inside)
            .filter(|r| if vertical { (r[3] - r[1]) > 4 * (r[2] - r[0]) } else { (r[2] - r[0]) > 4 * (r[3] - r[1]) })
            .map(|r| {
                let centre = if vertical { (r[0] + r[2]) / 2 } else { (r[1] + r[3]) / 2 };
                let length = if vertical { r[3].min(p[3]) - r[1].max(p[1]) } else { r[2].min(p[2]) - r[0].max(p[0]) };
                (centre, length, *r)
            })
            .collect();
        segments.sort_by_key(|s| s.0);
        let (extent, low, high) = if vertical { (ph, p[0], p[2]) } else { (pw, p[1], p[3]) };
        let span = high - low;
        let mut i = 0;
        while i < segments.len() {
            let mut j = i;
            let (mut total, mut lo, mut hi) = (0u32, u32::MAX, 0u32);
            while j < segments.len() && segments[j].0 <= segments[i].0 + 4 {
                total += segments[j].1;
                let r = segments[j].2;
                lo = lo.min(if vertical { r[0] } else { r[1] });
                hi = hi.max(if vertical { r[2] } else { r[3] });
                j += 1;
            }
            let centre = segments[i].0;
            if total * 10 >= extent * 6 && centre > low + span / 8 && centre < high - span / 8 {
                let (first, second) = if vertical {
                    ([p[0], p[1], lo, p[3]], [hi, p[1], p[2], p[3]])
                } else {
                    ([p[0], p[1], p[2], lo], [p[0], hi, p[2], p[3]])
                };
                let mut out = split_at_rules(first, rules, depth + 1);
                out.extend(split_at_rules(second, rules, depth + 1));
                return out;
            }
            i = j;
        }
    }
    vec![p]
}

/// Recursive XY-cut of the occupied cells inside `[x0, y0, x1, y1)`: the
/// box is trimmed to what it holds, then split at the widest empty band
/// (rows or columns) of at least `gutter` cells.
fn xy_cut(grid: &[bool], grid_w: usize, [x0, y0, x1, y1]: [usize; 4], gutter: usize, depth: usize, out: &mut Vec<[usize; 4]>) {
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    // A row or column with only a few occupied cells (a stray speck, the
    // stub of a frame) still counts as a gutter.
    let (w, h) = (x1 - x0, y1 - y0);
    let rows: Vec<bool> = (y0..y1).map(|y| grid[y * grid_w + x0..y * grid_w + x1].iter().filter(|c| **c).count() * 30 > w).collect();
    let cols: Vec<bool> = (x0..x1).map(|x| (y0..y1).filter(|&y| grid[y * grid_w + x]).count() * 30 > h).collect();
    let (Some(top), Some(left)) = (rows.iter().position(|r| *r), cols.iter().position(|c| *c)) else { return };
    let bottom = rows.iter().rposition(|r| *r).unwrap() + 1;
    let right = cols.iter().rposition(|c| *c).unwrap() + 1;
    let (x0, x1, y0, y1) = (x0 + left, x0 + right, y0 + top, y0 + bottom);
    let widest_gap = |occupied: &[bool]| -> Option<(usize, usize)> {
        let mut best: Option<(usize, usize)> = None;
        let mut start = None;
        for (i, &o) in occupied.iter().enumerate() {
            match (o, start) {
                (false, None) => start = Some(i),
                (true, Some(s)) => {
                    if i - s >= gutter && best.is_none_or(|(bs, be)| i - s > be - bs) {
                        best = Some((s, i));
                    }
                    start = None;
                }
                _ => {}
            }
        }
        best
    };
    if depth < 24 {
        let rows = &rows[top..bottom];
        let cols = &cols[left..right];
        let row_gap = widest_gap(rows);
        let col_gap = widest_gap(cols);
        let use_rows = match (row_gap, col_gap) {
            (Some(r), Some(c)) => r.1 - r.0 >= c.1 - c.0,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => {
                out.push([x0, y0, x1, y1]);
                return;
            }
        };
        if use_rows {
            let (s, e) = row_gap.unwrap();
            xy_cut(grid, grid_w, [x0, y0, x1, y0 + s], gutter, depth + 1, out);
            xy_cut(grid, grid_w, [x0, y0 + e, x1, y1], gutter, depth + 1, out);
        } else {
            let (s, e) = col_gap.unwrap();
            xy_cut(grid, grid_w, [x0, y0, x0 + s, y1], gutter, depth + 1, out);
            xy_cut(grid, grid_w, [x0 + e, y0, x1, y1], gutter, depth + 1, out);
        }
        return;
    }
    out.push([x0, y0, x1, y1]);
}

// ---------------------------------------------------------------- pages

/// Visible text a page's own content shows (string bytes outside render
/// mode 3), counted cheaply from its operators.
fn visible_text_bytes(engine: &ContentEngine, page: usize) -> usize {
    let Ok(operations) = engine.get_page_content(page) else { return 0 };
    let mut mode = 0i64;
    let mut stack = Vec::new();
    let mut bytes = 0usize;
    for operation in operations.iter() {
        match &*operation.operator {
            "q" => stack.push(mode),
            "Q" => mode = stack.pop().unwrap_or(0),
            "Tr" => mode = operation.number(0).map(|v| v as i64).unwrap_or(0),
            "Tj" | "'" if mode != 3 => bytes += operation.string_bytes(0).map_or(0, <[u8]>::len),
            "\"" if mode != 3 => bytes += operation.string_bytes(2).map_or(0, <[u8]>::len),
            "TJ" if mode != 3 => {
                if let Some(wellfriendpdf_engine::Operand::Array(items)) = operation.operand(0) {
                    bytes += items.iter().filter_map(|i| i.as_bytes()).map(<[u8]>::len).sum::<usize>();
                }
            }
            _ => {}
        }
    }
    bytes
}

/// Find the regions of `page` (1-based), rendering it at `dpi` (default
/// [`DEFAULT_DPI`]) through `cache`.
pub fn page_regions(engine: &ContentEngine, cache: &mut RenderDocumentCache, page: usize, dpi: Option<u32>) -> Result<PageRegions, EditorError> {
    let engine_error = |e: wellfriendpdf_engine::WellfriendError| EditorError::new("EDITOR_PAGE_UNREADABLE", e.to_string());
    let mut dpi = dpi.unwrap_or(DEFAULT_DPI).clamp(18, MAX_DPI);
    // A poster-sized page is analysed at a lower resolution (the same
    // pixel budget as a letter page at 100 dpi).
    let probe = engine.page_viewport(page, dpi).map_err(engine_error)?;
    let pixels = f64::from(probe.width_px) * f64::from(probe.height_px);
    if pixels > MAX_PIXELS {
        dpi = ((f64::from(dpi) * (MAX_PIXELS / pixels).sqrt()).floor() as u32).max(18);
    }
    let buffer = engine
        .render_page_cancellable_with_mode_and_cache(page, dpi, &CancelToken::none(), RenderMode::Compat, cache)
        .map_err(engine_error)?;
    let raw = buffer.into_raw_image();
    let segmentation = segment(&raw.pixels, usize::from(raw.channels), raw.width as usize, raw.height as usize, f64::from(dpi));
    let viewport = engine.page_viewport(page, dpi).map_err(engine_error)?;
    let to_device = viewport.to_transform().to_array();
    let inverse = invert(to_device).ok_or_else(|| EditorError::new("EDITOR_PAGE_UNREADABLE", "the page has no area"))?;
    let to_user = |bbox: [u32; 4]| -> Rect {
        let corners = [(bbox[0], bbox[1]), (bbox[2], bbox[1]), (bbox[0], bbox[3]), (bbox[2], bbox[3])];
        let mut b = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
        for (x, y) in corners {
            let (x, y) = (f64::from(x), f64::from(y));
            let ux = inverse[0] * x + inverse[2] * y + inverse[4];
            let uy = inverse[1] * x + inverse[3] * y + inverse[5];
            b = [b[0].min(ux), b[1].min(uy), b[2].max(ux), b[3].max(uy)];
        }
        Rect { x: round3(b[0]), y: round3(b[1]), width: round3(b[2] - b[0]), height: round3(b[3] - b[1]) }
    };

    // Raster images on the page, in drawing order.
    let page_box = engine.page_box(page).map_err(engine_error)?;
    let placements = PageRegion::new(page_box[0], page_box[1], page_box[2], page_box[3])
        .ok()
        .and_then(|region| engine.find_page_images_in_region(page, region).ok())
        .unwrap_or_default();
    let coverage = {
        const GRID: usize = 48;
        let (w, h) = (page_box[2] - page_box[0], page_box[3] - page_box[1]);
        let mut covered = 0usize;
        for gy in 0..GRID {
            for gx in 0..GRID {
                let x = page_box[0] + (gx as f64 + 0.5) * w / GRID as f64;
                let y = page_box[1] + (gy as f64 + 0.5) * h / GRID as f64;
                if placements.iter().any(|p| !p.image.is_mask && p.bbox[0] <= x && x <= p.bbox[2] && p.bbox[1] <= y && y <= p.bbox[3]) {
                    covered += 1;
                }
            }
        }
        covered as f64 / (GRID * GRID) as f64
    };
    let scanned = coverage >= 0.6 && visible_text_bytes(engine, page) < 40;

    let paint = |c: [u8; 3]| Paint::rgb(round3(f64::from(c[0]) / 255.0), round3(f64::from(c[1]) / 255.0), round3(f64::from(c[2]) / 255.0));
    let mut regions = Vec::with_capacity(segmentation.regions.len());
    for (index, region) in segmentation.regions.iter().enumerate() {
        let rect = to_user(region.bbox);
        let (cx, cy) = (rect.x + rect.width / 2.0, rect.y + rect.height / 2.0);
        let image = placements
            .iter()
            .rev()
            .find(|p| p.image.object_number > 0 && p.bbox[0] <= cx && cx <= p.bbox[2] && p.bbox[1] <= cy && cy <= p.bbox[3])
            .map(|p| ObjectRef { number: p.image.object_number, generation: p.image.generation_number });
        regions.push(Region {
            id: index as u32 + 1,
            kind: region.kind,
            rect,
            ink: region.ink.map(paint),
            image,
            parent: region.parent.map(|p| p as u32 + 1),
            role: region.role,
        });
    }
    Ok(PageRegions { page: page as u32, scanned, background: paint(segmentation.background), regions, dpi })
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn invert(m: [f64; 6]) -> Option<[f64; 6]> {
    let det = m[0] * m[3] - m[1] * m[2];
    if det.abs() < 1e-12 {
        return None;
    }
    let (a, b, c, d) = (m[3] / det, -m[1] / det, -m[2] / det, m[0] / det);
    Some([a, b, c, d, -(m[4] * a + m[5] * c), -(m[4] * b + m[5] * d)])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(width: usize, height: usize) -> Vec<u8> {
        vec![250u8; width * height * 3]
    }

    fn fill(pixels: &mut [u8], width: usize, [x0, y0, x1, y1]: [usize; 4], rgb: [u8; 3]) {
        for y in y0..y1 {
            for x in x0..x1 {
                let at = (y * width + x) * 3;
                pixels[at..at + 3].copy_from_slice(&rgb);
            }
        }
    }

    /// Letters as small boxes with gaps: `words` words of `letters` letters.
    fn text_line(pixels: &mut [u8], width: usize, x: usize, y: usize, words: usize, letters: usize, rgb: [u8; 3]) -> usize {
        let mut pen = x;
        for _ in 0..words {
            for k in 0..letters {
                let tall = if k % 3 == 0 { 9 } else { 6 };
                fill(pixels, width, [pen, y + 9 - tall, pen + 4, y + 9], rgb);
                pen += 6;
            }
            pen += 5;
        }
        pen
    }

    #[test]
    fn lines_blocks_pictures_and_rules_are_found() {
        let (w, h) = (600, 800);
        let mut pixels = page(w, h);
        for row in 0..4 {
            text_line(&mut pixels, w, 60, 100 + row * 14, 8, 5, [20, 20, 30]);
        }
        // A photo.
        fill(&mut pixels, w, [300, 300, 520, 460], [120, 90, 60]);
        fill(&mut pixels, w, [340, 330, 380, 380], [200, 180, 160]);
        // A rule.
        fill(&mut pixels, w, [60, 600, 540, 602], [0, 0, 0]);
        // A red one-line stamp caption.
        text_line(&mut pixels, w, 60, 700, 2, 6, [200, 30, 30]);
        let found = segment(&pixels, 3, w, h, 72.0);
        let kind = |k| found.regions.iter().filter(|r| r.kind == k).count();
        assert_eq!(kind(RegionKind::TextBlock), 1, "{:?}", found.regions);
        assert_eq!(kind(RegionKind::TextLine), 5, "{:?}", found.regions);
        assert_eq!(kind(RegionKind::Picture), 1, "{:?}", found.regions);
        assert_eq!(kind(RegionKind::Rule), 1, "{:?}", found.regions);
        let picture = found.regions.iter().find(|r| r.kind == RegionKind::Picture).unwrap();
        assert_eq!(picture.bbox, [300, 300, 520, 460]);
        let red = found.regions.iter().find(|r| r.kind == RegionKind::TextLine && r.bbox[1] >= 690).unwrap();
        let ink = red.ink.unwrap();
        assert!(ink[0] > 150 && ink[1] < 80, "{ink:?}");
        assert_eq!(found.background, [250, 250, 250]);
        // Lines of the block point at it.
        let block = found.regions.iter().position(|r| r.kind == RegionKind::TextBlock).unwrap();
        assert_eq!(found.regions.iter().filter(|r| r.parent == Some(block)).count(), 4);
    }

    #[test]
    fn a_yellowed_scan_keeps_its_faint_text_and_a_blank_page_has_no_regions() {
        let (w, h) = (400, 300);
        let mut pixels = vec![0u8; w * h * 3];
        for y in 0..h {
            for x in 0..w {
                // Paper darkening from left to right, like an old scan.
                let level = 240 - (x * 20 / w) as u8;
                let at = (y * w + x) * 3;
                pixels[at..at + 3].copy_from_slice(&[level, level - 8, level - 30]);
            }
        }
        let blank = segment(&pixels, 3, w, h, 72.0);
        assert!(blank.regions.is_empty(), "{:?}", blank.regions);
        text_line(&mut pixels, w, 20, 50, 6, 5, [150, 140, 120]);
        let found = segment(&pixels, 3, w, h, 72.0);
        assert_eq!(found.regions.iter().filter(|r| r.kind == RegionKind::TextLine).count(), 1, "{:?}", found.regions);
    }

    #[test]
    fn device_boxes_map_back_to_user_space() {
        let m = [2.0, 0.0, 0.0, -2.0, 0.0, 1584.0];
        let inv = invert(m).unwrap();
        let (x, y) = (100.0, 1384.0);
        let ux = inv[0] * x + inv[2] * y + inv[4];
        let uy = inv[1] * x + inv[3] * y + inv[5];
        assert!((ux - 50.0).abs() < 1e-9 && (uy - 100.0).abs() < 1e-9);
    }
}
