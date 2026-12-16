//! Documents to pan across, generated so no large binaries are committed.

use std::path::{Path, PathBuf};

use pdf_writer::{Content, Pdf, Rect, Ref};

/// Small deterministic generator (xorshift), so runs are comparable.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> f32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 40) as f32 / (1u64 << 24) as f32
    }
}

/// The multi-page text PDF that ships with the repo.
pub fn text_pdf() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("samples/sample.pdf")
}

/// Two portrait pages of dense vector scatter plots.
pub fn plot_pdf(dir: &Path) -> PathBuf {
    let mut rng = Rng(0x5eed);
    let mut pdf = Pdf::new();
    let (catalog, tree) = (Ref::new(1), Ref::new(2));
    let pages = [(Ref::new(3), Ref::new(4)), (Ref::new(5), Ref::new(6))];
    pdf.catalog(catalog).pages(tree);
    pdf.pages(tree).kids(pages.map(|p| p.0)).count(2);
    for (page, content) in pages {
        pdf.page(page).parent(tree).media_box(Rect::new(0.0, 0.0, 595.0, 842.0)).contents(content);
        let mut c = Content::new();
        for cluster in 0..12 {
            let (cx, cy) = (80.0 + rng.next() * 435.0, 80.0 + rng.next() * 680.0);
            let hue = cluster as f32 / 12.0;
            c.set_fill_rgb(hue, 0.3 + 0.5 * rng.next(), 1.0 - hue);
            for _ in 0..1500 {
                let r = (rng.next() * rng.next()) * 160.0;
                let a = rng.next() * std::f32::consts::TAU;
                c.rect(cx + r * a.cos(), cy + r * a.sin(), 1.6, 1.6);
            }
            c.fill_nonzero();
        }
        pdf.stream(content, &c.finish());
    }
    let path = dir.join("plot.pdf");
    std::fs::write(&path, pdf.finish()).expect("write plot fixture");
    path
}

/// A microscopy-like image: blurry blobs plus sensor noise, so it barely
/// compresses.
pub fn photo_png(dir: &Path) -> PathBuf {
    let (w, h) = (2400u32, 3000u32);
    let mut rng = Rng(0xface);
    let blobs: Vec<[f32; 6]> = (0..60)
        .map(|_| {
            let r = 40.0 + rng.next() * 260.0;
            [rng.next() * w as f32, rng.next() * h as f32, r * r, rng.next(), rng.next(), rng.next()]
        })
        .collect();
    let img = image::RgbImage::from_fn(w, h, |x, y| {
        let mut c = [18.0f32; 3];
        for b in &blobs {
            let d = ((x as f32 - b[0]).powi(2) + (y as f32 - b[1]).powi(2)) / b[2];
            if d < 1.0 {
                let k = (1.0 - d).powi(2) * 130.0;
                for i in 0..3 {
                    c[i] += k * b[3 + i];
                }
            }
        }
        image::Rgb(c.map(|v| (v + rng.next() * 14.0).min(255.0) as u8))
    });
    let path = dir.join("photo.png");
    img.save(&path).expect("write photo fixture");
    path
}
