//! `--screenshot <path>`: save one frame as a PNG, then close the window.

use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use eframe::egui;

/// Time to let the first frames settle before capturing.
const DELAY: Duration = Duration::from_millis(1500);

pub struct Capture {
    path: PathBuf,
    start: Instant,
    requested: bool,
    saved: Arc<AtomicBool>,
}

impl Capture {
    pub fn new(path: PathBuf) -> Self {
        Self { path, start: Instant::now(), requested: false, saved: Arc::default() }
    }

    /// Call once per frame.
    pub fn update(&mut self, ctx: &egui::Context) {
        if self.saved.load(Ordering::Acquire) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        if !self.requested && self.start.elapsed() >= DELAY {
            self.requested = true;
            let (path, saved, repaint) = (self.path.clone(), self.saved.clone(), ctx.clone());
            ctx.request_screenshot(move |image| {
                if let Err(e) = save(&path, &image) {
                    eprintln!("screenshot: {e}");
                }
                saved.store(true, Ordering::Release);
                repaint.request_repaint();
            });
        }
        ctx.request_repaint_after(Duration::from_millis(50));
    }
}

fn save(path: &Path, image: &egui::ColorImage) -> Result<(), Box<dyn std::error::Error>> {
    let [w, h] = image.size;
    let mut encoder = png::Encoder::new(BufWriter::new(File::create(path)?), w as u32, h as u32);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let rgb: Vec<u8> = image.pixels.iter().flat_map(|p| [p.r(), p.g(), p.b()]).collect();
    encoder.write_header()?.write_image_data(&rgb)?;
    Ok(())
}
