use crate::provider::Provider;
use anyhow::Result;
use image::{imageops, Rgba, RgbaImage};
use std::io::Cursor;

pub(super) fn png(provider: Provider) -> Result<Vec<u8>> {
    let color = provider.background().to_be_bytes();
    let background = Rgba([color[1], color[2], color[3], 255]);
    let mut badge = RgbaImage::from_pixel(96, 96, background);
    match provider {
        Provider::Codex | Provider::Antigravity => {
            let asset: &[u8] = if provider == Provider::Codex {
                include_bytes!("../../assets/source-codex.png")
            } else {
                include_bytes!("../../assets/source-antigravity.png")
            };
            let mark = image::DynamicImage::from(Provider::crop_mark(asset)?)
                .resize(64, 64, imageops::FilterType::Lanczos3).into_rgba8();
            imageops::overlay(&mut badge, &mark, ((96 - mark.width()) / 2).into(), ((96 - mark.height()) / 2).into());
        }
        Provider::Claude => {
            let spokes = Provider::CLAUDE_RADII.map(|radius| radius * 4.4);
            let rays: Vec<_> = spokes.into_iter().enumerate().map(|(index, radius)| {
                let (sin, cos) = (index as f32 * std::f32::consts::TAU / 12.).sin_cos();
                (sin, cos, radius)
            }).collect();
            for (x, y, pixel) in badge.enumerate_pixels_mut() {
                let x = x as f32 - 47.5;
                let y = y as f32 - 47.5;
                let distance = rays.iter().map(|&(sin, cos, radius)| {
                    let along = (x * cos + y * sin).clamp(0., radius);
                    (x - along * cos).hypot(y - along * sin)
                }).fold(f32::INFINITY, f32::min);
                let alpha = (2.8 - distance).clamp(0., 1.);
                for channel in &mut pixel.0[..3] {
                    *channel = (alpha * 255. + (1. - alpha) * f32::from(*channel)).round() as u8;
                }
            }
        }
    }
    let mut encoded = Cursor::new(Vec::new());
    badge.write_to(&mut encoded, image::ImageFormat::Png)?;
    Ok(encoded.into_inner())
}
