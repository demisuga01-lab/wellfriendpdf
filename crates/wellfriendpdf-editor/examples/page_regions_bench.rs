//! Times `pageRegions` on every page of PDFs and, with `--png DIR`, writes
//! each analysed page with its regions drawn on it (text lines blue, text
//! blocks green, pictures red, rules orange) for checking by eye.
//!
//! ```text
//! cargo run --release -p wellfriendpdf-editor --example page_regions_bench -- [--dpi N] [--pages N] [--png DIR] FILE...
//! ```

use std::path::PathBuf;
use std::time::Instant;

use wellfriendpdf_editor::regions::{page_regions, PictureRole, RegionKind};
use wellfriendpdf_engine::{ContentEngine, RenderDocumentCache};

fn main() {
    let mut args = std::env::args().skip(1);
    let (mut dpi, mut pages, mut png, mut files) = (None, usize::MAX, None, Vec::new());
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--dpi" => dpi = args.next().and_then(|v| v.parse().ok()),
            "--pages" => pages = args.next().and_then(|v| v.parse().ok()).unwrap_or(usize::MAX),
            "--png" => png = args.next().map(PathBuf::from),
            _ => files.push(PathBuf::from(arg)),
        }
    }
    for file in files {
        let bytes = std::fs::read(&file).unwrap();
        let engine = ContentEngine::open_bytes(bytes).unwrap();
        let mut cache = RenderDocumentCache::new();
        let count = engine.page_count().unwrap().min(pages);
        let mut times = Vec::new();
        for page in 1..=count {
            let started = Instant::now();
            let regions = match page_regions(&engine, &mut cache, page, dpi) {
                Ok(r) => r,
                Err(e) => {
                    println!("{} p{page}: {}", file.display(), e.message);
                    continue;
                }
            };
            let ms = started.elapsed().as_secs_f64() * 1000.0;
            // Again with the page's images already decoded (the editor has
            // rendered the page for display by then).
            let again = Instant::now();
            let _ = page_regions(&engine, &mut cache, page, dpi);
            let cached = again.elapsed().as_secs_f64() * 1000.0;
            times.push(ms);
            let n = |k| regions.regions.iter().filter(|r| r.kind == k).count();
            let role = |k| regions.regions.iter().filter(|r| r.role == Some(k)).count();
            println!(
                "{} p{page}: {ms:.1} ms (again {cached:.1} ms) scanned={} lines={} blocks={} pictures={} (panels={} balloons={} art={}) rules={}",
                file.file_name().unwrap().to_string_lossy(),
                regions.scanned,
                n(RegionKind::TextLine),
                n(RegionKind::TextBlock),
                n(RegionKind::Picture),
                role(PictureRole::Panel),
                role(PictureRole::Balloon),
                role(PictureRole::Art),
                n(RegionKind::Rule)
            );
            if let Some(dir) = &png {
                std::fs::create_dir_all(dir).unwrap();
                let raw = engine.render_page(page, regions.dpi).unwrap().into_raw_image();
                let (w, h, c) = (raw.width as usize, raw.height as usize, usize::from(raw.channels));
                let mut rgb: Vec<u8> = raw.pixels.chunks_exact(c).flat_map(|p| if c >= 3 { [p[0], p[1], p[2]] } else { [p[0]; 3] }).collect();
                let m = engine.page_viewport(page, regions.dpi).unwrap().to_transform().to_array();
                for region in &regions.regions {
                    let colour = match (region.kind, region.role) {
                        (RegionKind::TextLine, _) => [0, 90, 255],
                        (RegionKind::TextBlock, _) => [0, 170, 60],
                        (RegionKind::Picture, Some(PictureRole::Panel)) => [230, 0, 0],
                        (RegionKind::Picture, Some(PictureRole::Balloon)) => [200, 0, 200],
                        (RegionKind::Picture, _) => [120, 60, 0],
                        (RegionKind::Rule, _) => [255, 140, 0],
                    };
                    let r = &region.rect;
                    let corners = [(r.x, r.y), (r.x + r.width, r.y + r.height)];
                    let p: Vec<(f64, f64)> = corners.iter().map(|(x, y)| (m[0] * x + m[2] * y + m[4], m[1] * x + m[3] * y + m[5])).collect();
                    let (x0, x1) = (p[0].0.min(p[1].0).max(0.0) as usize, (p[0].0.max(p[1].0) as usize).min(w - 1));
                    let (y0, y1) = (p[0].1.min(p[1].1).max(0.0) as usize, (p[0].1.max(p[1].1) as usize).min(h - 1));
                    let mut put = |x: usize, y: usize| {
                        let i = (y * w + x) * 3;
                        rgb[i..i + 3].copy_from_slice(&colour);
                    };
                    for x in x0..=x1 {
                        put(x, y0);
                        put(x, y1);
                    }
                    for y in y0..=y1 {
                        put(x0, y);
                        put(x1, y);
                    }
                }
                let name = format!("{}-p{page}.png", file.file_stem().unwrap().to_string_lossy());
                let out = std::fs::File::create(dir.join(name)).unwrap();
                let mut encoder = png::Encoder::new(std::io::BufWriter::new(out), w as u32, h as u32);
                encoder.set_color(png::ColorType::Rgb);
                encoder.set_depth(png::BitDepth::Eight);
                encoder.write_header().unwrap().write_image_data(&rgb).unwrap();
            }
        }
        if !times.is_empty() {
            times.sort_by(f64::total_cmp);
            println!(
                "{}: {} pages, median {:.1} ms, max {:.1} ms",
                file.display(),
                times.len(),
                times[times.len() / 2],
                times[times.len() - 1]
            );
        }
    }
}
