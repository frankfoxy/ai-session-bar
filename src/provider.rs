#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provider {
    Codex,
    Antigravity,
    Claude,
}

impl Provider {
    pub const ALL: [Self; 3] = [Self::Codex, Self::Antigravity, Self::Claude];
    pub const CLAUDE_RADII: [f32; 12] = [6.8, 5.9, 6.7, 6.4, 5.5, 6.9, 6.2, 5.6, 6.8, 5.9, 6.7, 5.7];

    pub fn crop_mark(png: &[u8]) -> anyhow::Result<image::RgbaImage> {
        let image = image::load_from_memory_with_format(png, image::ImageFormat::Png)?.into_rgba8();
        let (width, height) = image.dimensions();
        let (mut left, mut top, mut right, mut bottom) = (width, height, 0, 0);
        for (x, y, pixel) in image.enumerate_pixels() {
            if pixel[3] != 0 {
                left = left.min(x);
                top = top.min(y);
                right = right.max(x + 1);
                bottom = bottom.max(y + 1);
            }
        }
        anyhow::ensure!(right > left && bottom > top, "Empty provider icon");
        Ok(image::imageops::crop_imm(&image, left, top, right - left, bottom - top).to_image())
    }

    pub fn label(self) -> &'static str {
        match self { Self::Codex => "Codex", Self::Antigravity => "Antigravity", Self::Claude => "Claude" }
    }

    pub fn of(id: &str) -> Self {
        if crate::antigravity::id(id).is_some() { Self::Antigravity }
        else if crate::claude::id(id).is_some() { Self::Claude }
        else { Self::Codex }
    }

    pub fn filter(self) -> crate::antigravity::Filter {
        match self { Self::Codex => crate::antigravity::Filter::Codex, Self::Antigravity => crate::antigravity::Filter::Antigravity, Self::Claude => crate::antigravity::Filter::Claude }
    }

    pub fn mark_size(self) -> f32 {
        match self { Self::Codex => 16., Self::Antigravity => 11., Self::Claude => 14. }
    }

    pub fn background(self) -> u32 {
        match self { Self::Codex => 0x263f53, Self::Antigravity => 0x383047, Self::Claude => 0xbd573c }
    }
}
