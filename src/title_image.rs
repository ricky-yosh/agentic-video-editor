//! Rasterizes title text to an RGBA image before FFmpeg compositing.

use std::error::Error;
use std::path::{Path, PathBuf};

use rustybuzz::ttf_parser::{GlyphId, OutlineBuilder};
use rustybuzz::{Face, UnicodeBuffer, shape};
use thiserror::Error;
use tiny_skia::{Color, FillRule, Paint, PathBuilder, Pixmap, Transform};

use crate::title::{Rgb, TitleAlignment, TitleBackground, TitleSpec, TitleWeight};

// Unmodified Inter assets from the pinned Rune revision. See assets/fonts/Inter-LICENSE.txt.
const INTER_REGULAR: &[u8] = include_bytes!("../assets/fonts/Inter-Regular.ttf");
const INTER_SEMIBOLD: &[u8] = include_bytes!("../assets/fonts/Inter-SemiBold.ttf");
const REFERENCE_HEIGHT: f32 = 720.0;

#[derive(Debug, Error)]
pub(crate) enum TitleImageError {
    #[error("invalid bundled Inter font")]
    Font,
    #[error("cannot create a {width}×{height} title image")]
    Dimensions { width: u32, height: u32 },
    #[error("cannot save title image at {}: {source}", path.display())]
    Save {
        path: PathBuf,
        #[source]
        source: Box<dyn Error + Send + Sync>,
    },
}

/// Saves a canvas-sized title PNG with transparent or solid background pixels.
///
/// # Errors
/// Returns an error if the image cannot be created, encoded, or written.
pub(crate) fn write_title_image(
    spec: &TitleSpec,
    width: u32,
    height: u32,
    path: &Path,
) -> Result<(), TitleImageError> {
    rasterize(spec, width, height)?
        .save_png(path)
        .map_err(|source| TitleImageError::Save {
            path: path.to_owned(),
            source: Box::new(source),
        })
}

fn rasterize(spec: &TitleSpec, width: u32, height: u32) -> Result<Pixmap, TitleImageError> {
    let font = match spec.weight {
        TitleWeight::Regular => INTER_REGULAR,
        TitleWeight::Semibold => INTER_SEMIBOLD,
    };
    let face = Face::from_slice(font, 0).ok_or(TitleImageError::Font)?;
    let mut image =
        Pixmap::new(width, height).ok_or(TitleImageError::Dimensions { width, height })?;
    if let TitleBackground::Solid(background) = spec.background {
        image.fill(opaque(background));
    }

    let mut paint = Paint::default();
    paint.set_color(opaque(spec.color));
    let scale =
        f32::from(spec.size_px) * (height as f32 / REFERENCE_HEIGHT) / face.units_per_em() as f32;
    let ascent = f32::from(face.ascender()) * scale;
    let line_height = (f32::from(face.height()) + f32::from(face.line_gap())) * scale;
    let lines = spec.text.split('\n');
    let block_height = line_height * lines.clone().count() as f32;
    let mut baseline =
        (height as f32 * f32::from(spec.y_percent) / 100.0) - block_height / 2.0 + ascent;
    let anchor_x = width as f32 * f32::from(spec.x_percent) / 100.0;
    for line in lines {
        let mut buffer = UnicodeBuffer::new();
        buffer.push_str(line);
        let line = shape(&face, &[], buffer);
        let advance = line
            .glyph_positions()
            .iter()
            .map(|glyph| glyph.x_advance as f32 * scale)
            .sum::<f32>();
        let mut pen_x = match spec.alignment {
            TitleAlignment::Left => anchor_x,
            TitleAlignment::Center => anchor_x - advance / 2.0,
            TitleAlignment::Right => anchor_x - advance,
        };
        for (glyph, position) in line.glyph_infos().iter().zip(line.glyph_positions()) {
            // Rustybuzz stores glyph IDs as u32 and guarantees shaped IDs fit in u16.
            let mut outline = GlyphOutline(PathBuilder::new());
            face.outline_glyph(GlyphId(glyph.glyph_id as u16), &mut outline);
            if let Some(path) = outline.0.finish() {
                let x = pen_x + position.x_offset as f32 * scale;
                let y = baseline - position.y_offset as f32 * scale;
                let transform = Transform::from_row(scale, 0.0, 0.0, -scale, x, y);
                image.fill_path(&path, &paint, FillRule::Winding, transform, None);
            }
            pen_x += position.x_advance as f32 * scale;
        }
        baseline += line_height;
    }
    Ok(image)
}

fn opaque(color: Rgb) -> Color {
    Color::from_rgba8(color.r, color.g, color.b, 255)
}

struct GlyphOutline(PathBuilder);

impl OutlineBuilder for GlyphOutline {
    fn move_to(&mut self, x: f32, y: f32) {
        self.0.move_to(x, y);
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.0.line_to(x, y);
    }

    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        self.0.quad_to(x1, y1, x, y);
    }

    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.0.cubic_to(x1, y1, x2, y2, x, y);
    }

    fn close(&mut self) {
        self.0.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_literal_unicode_text_on_an_rgba_canvas() {
        let spec = TitleSpec {
            text: "Café — Ελληνικά\n'\":%{pts},[x]\\🦀".into(),
            size_px: 72,
            color: Rgb {
                r: 50,
                g: 200,
                b: 75,
            },
            ..TitleSpec::default()
        };
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("title.png");
        write_title_image(&spec, 640, 360, &path).unwrap();
        let image = Pixmap::load_png(path).unwrap();
        assert_eq!((image.width(), image.height()), (640, 360));
        assert_eq!(image.pixel(0, 0).unwrap().alpha(), 0);
        let has_ink = |row_start: usize, row_end: usize| {
            image.pixels()[row_start * 640..row_end * 640]
                .iter()
                .any(|pixel| {
                    pixel.alpha() == 255
                        && (pixel.red(), pixel.green(), pixel.blue()) == (50, 200, 75)
                })
        };
        assert!(has_ink(0, 180));
        assert!(has_ink(180, 360));
    }

    #[test]
    fn title_cards_fill_the_canvas_and_use_alignment_at_the_anchor() {
        let background = Rgb {
            r: 20,
            g: 40,
            b: 60,
        };
        let mut spec = TitleSpec {
            text: "Title".into(),
            weight: TitleWeight::Semibold,
            background: TitleBackground::Solid(background),
            alignment: TitleAlignment::Left,
            ..TitleSpec::default()
        };
        let left = rasterize(&spec, 640, 360).unwrap();
        spec.alignment = TitleAlignment::Right;
        let right = rasterize(&spec, 640, 360).unwrap();
        let corner = left.pixel(0, 0).unwrap();
        assert_eq!(
            (corner.red(), corner.green(), corner.blue(), corner.alpha()),
            (20, 40, 60, 255)
        );
        let ink = |image: &Pixmap| {
            image
                .pixels()
                .iter()
                .enumerate()
                .filter_map(|(index, pixel)| (pixel.red() > 160).then_some(index % 640))
                .collect::<Vec<_>>()
        };
        assert!(ink(&left).into_iter().min().unwrap() >= 319);
        assert!(ink(&right).into_iter().max().unwrap() <= 320);
    }

    #[test]
    fn combines_accent_marks_and_shows_missing_glyphs() {
        let mut spec = TitleSpec {
            text: "é".into(),
            ..TitleSpec::default()
        };
        let composed = rasterize(&spec, 640, 360).unwrap();
        spec.text = "e\u{301}".into();
        let decomposed = rasterize(&spec, 640, 360).unwrap();
        assert_eq!(composed.data(), decomposed.data());

        spec.text = "🦀".into();
        let unsupported = rasterize(&spec, 640, 360).unwrap();
        assert!(
            unsupported
                .pixels()
                .iter()
                .any(|pixel| pixel.alpha() == 255)
        );
    }
}
