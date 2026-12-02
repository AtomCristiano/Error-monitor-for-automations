//! Embedded ECCO icon and logo (only when present in the checkout; see build.rs).

use eframe::egui;

#[cfg(automon_icon)]
const ICON: Option<&[u8]> = Some(include_bytes!("../../../../../miscellaneous/automations/core/assets/ecco_error.ico"));
#[cfg(not(automon_icon))]
const ICON: Option<&[u8]> = None;

#[cfg(automon_logo)]
const LOGO: Option<&[u8]> = Some(include_bytes!("../../../../../miscellaneous/automations/core/assets/ecco.png"));
#[cfg(not(automon_logo))]
const LOGO: Option<&[u8]> = None;

fn decode(bytes: &[u8], max_side: u32) -> Option<image::RgbaImage> {
    let img = image::load_from_memory(bytes).ok()?;
    let img = if img.width() > max_side || img.height() > max_side {
        img.resize(max_side, max_side, image::imageops::FilterType::Triangle)
    } else {
        img
    };
    Some(img.to_rgba8())
}

/// Window icon from `ecco_error.ico`.
pub fn window_icon() -> Option<egui::IconData> {
    let rgba = decode(ICON?, 64)?;
    Some(egui::IconData { width: rgba.width(), height: rgba.height(), rgba: rgba.into_raw() })
}

/// Logo texture from `ecco.png`.
pub fn logo(ctx: &egui::Context) -> Option<egui::TextureHandle> {
    let rgba = decode(LOGO?, 96)?;
    let size = [rgba.width() as usize, rgba.height() as usize];
    let image = egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
    Some(ctx.load_texture("ecco-logo", image, egui::TextureOptions::LINEAR))
}
