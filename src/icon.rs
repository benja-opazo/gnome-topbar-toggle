//! Tray icon rendering: the emoji plus a coloured status dot.

use cairo::{Antialias, Context, Format, ImageSurface};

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
    let mut surface = ImageSurface::create(Format::ARgb32, SIZE, SIZE).ok()?;
    {
        let cr = Context::new(&surface).ok()?;
        cr.set_antialias(Antialias::Best);
        cr.select_font_face(
            "Noto Color Emoji",
            cairo::FontSlant::Normal,
            cairo::FontWeight::Normal,
        );
        cr.set_font_size(22.0);
        if let Ok(ext) = cr.text_extents(emoji) {
            let half = SIZE as f64 / 2.0;
            cr.move_to(
                half - ext.width() / 2.0 - ext.x_bearing() - 2.0,
                half - ext.height() / 2.0 - ext.y_bearing(),
            );
            let _ = cr.show_text(emoji);
        }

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

    let data = surface.data().ok()?;
    // Cairo ARGB32 is premultiplied BGRA in memory on little endian.
    let rgba: Vec<u8> = data
        .chunks_exact(4)
        .flat_map(|p| [p[2], p[1], p[0], p[3]])
        .collect();
    tray_icon::Icon::from_rgba(rgba, SIZE as u32, SIZE as u32).ok()
}
