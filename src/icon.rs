//! Tray icon rendering: the emoji plus a coloured status dot.

use cairo::{Antialias, Context, Format, ImageSurface};
use pangocairo::pango;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Visual {
    Idle,
    Running,
    Stopping,
    Ok,
    Error,
}

const SIZE: i32 = 32;

pub fn render(emoji: &str, visual: Visual) -> Option<tray_icon::Icon> {
    let mut surface = draw(emoji, visual)?;
    let data = surface.data().ok()?;
    // Cairo ARGB32 is premultiplied BGRA in memory on little endian.
    let rgba: Vec<u8> = data
        .chunks_exact(4)
        .flat_map(|p| [p[2], p[1], p[0], p[3]])
        .collect();
    tray_icon::Icon::from_rgba(rgba, SIZE as u32, SIZE as u32).ok()
}

fn draw(emoji: &str, visual: Visual) -> Option<ImageSurface> {
    let surface = ImageSurface::create(Format::ARgb32, SIZE, SIZE).ok()?;
    {
        let cr = Context::new(&surface).ok()?;
        cr.set_antialias(Antialias::Best);

        // Pango shapes the text, so ZWJ sequences (👁️‍🗨️), flags and skin tones
        // render as one glyph instead of several overlapping ones.
        let layout = pangocairo::functions::create_layout(&cr);
        let mut desc = pango::FontDescription::from_string("Noto Color Emoji");
        desc.set_absolute_size(20.0 * pango::SCALE as f64);
        layout.set_font_description(Some(&desc));
        layout.set_text(emoji);
        let (ink, _) = layout.pixel_extents();
        let half = SIZE as f64 / 2.0;
        cr.move_to(
            half - ink.width() as f64 / 2.0 - ink.x() as f64 - 2.0,
            half - ink.height() as f64 / 2.0 - ink.y() as f64,
        );
        pangocairo::functions::show_layout(&cr, &layout);

        let (r, g, b) = match visual {
            Visual::Idle => (0.5, 0.5, 0.5),
            Visual::Running => (0.0, 0.5, 1.0),
            Visual::Stopping => (1.0, 0.6, 0.0),
            Visual::Ok => (0.0, 0.9, 0.0),
            Visual::Error => (1.0, 0.0, 0.0),
        };
        let tau = 2.0 * std::f64::consts::PI;
        cr.set_source_rgb(r, g, b);
        cr.arc(26.0, 26.0, 5.0, 0.0, tau);
        let _ = cr.fill();
        cr.set_source_rgb(1.0, 1.0, 1.0);
        cr.set_line_width(1.0);
        cr.arc(26.0, 26.0, 5.0, 0.0, tau);
        let _ = cr.stroke();
    }
    Some(surface)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes sample icons to $ICON_PREVIEW_DIR for visual inspection.
    #[test]
    fn preview_icons() {
        let Some(dir) = std::env::var_os("ICON_PREVIEW_DIR") else {
            return;
        };
        let samples = ["🧠", "👁️‍🗨️", "🇨🇱", "👍🏽", "🦊", "📖"];
        for (i, e) in samples.iter().enumerate() {
            let surface = draw(e, Visual::Running).unwrap();
            let mut f =
                std::fs::File::create(std::path::Path::new(&dir).join(format!("{i}.png"))).unwrap();
            surface.write_to_png(&mut f).unwrap();
        }
        assert!(render("🧠", Visual::Idle).is_some());
    }
}
