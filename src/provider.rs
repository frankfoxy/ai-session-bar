#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provider {
    Codex,
    Antigravity,
    Claude,
}

impl Provider {
    pub const ALL: [Self; 3] = [Self::Codex, Self::Antigravity, Self::Claude];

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
