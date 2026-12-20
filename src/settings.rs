//! The user's choices from the Settings window, kept in
//! ~/.config/pkgtrack/settings.json.
use iced::theme::Palette;
use iced::{Color, Theme};
use std::path::PathBuf;

/// A colour of the theme the user can replace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    Accent,
    Background,
    Text,
}

impl Slot {
    pub const ALL: [Slot; 3] = [Slot::Accent, Slot::Background, Slot::Text];

    pub fn label(self) -> &'static str {
        match self {
            Slot::Accent => "Accent (buttons, selection)",
            Slot::Background => "Background",
            Slot::Text => "Text",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Slot::Accent => "accent",
            Slot::Background => "background",
            Slot::Text => "text",
        }
    }

    /// Colours offered with one click.
    pub fn presets(self) -> &'static [&'static str] {
        match self {
            Slot::Accent => &["#1e66f5", "#179299", "#40a02b", "#df8e1d", "#fe640b", "#d20f39", "#ea76cb", "#8839ef"],
            Slot::Background => &["#ffffff", "#eff1f5", "#fdf6e3", "#2b2d31", "#1e1e2e", "#0d1b2a", "#101010", "#000000"],
            Slot::Text => &["#000000", "#333333", "#4c4f69", "#5c4b37", "#c8c8c8", "#cdd6f4", "#ebdbb2", "#ffffff"],
        }
    }
}

/// Size of everything in the window, in percent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Scale(pub u16);

impl Scale {
    pub const ALL: [Scale; 7] = [Scale(80), Scale(90), Scale(100), Scale(110), Scale(125), Scale(150), Scale(175)];
}

impl std::fmt::Display for Scale {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}%", self.0)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub theme: Theme,
    /// What the sidebar's light/dark button switches to.
    pub other_theme: Theme,
    /// Replacements for the theme's own colours, in `Slot::ALL` order.
    colors: [Option<Color>; 3],
    pub scale: Scale,
    /// Ask for the password only once while the app is open.
    pub password_once: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            theme: Theme::CatppuccinMocha,
            other_theme: Theme::CatppuccinLatte,
            colors: [None; 3],
            scale: Scale(100),
            password_once: false,
        }
    }
}

/// "#1e66f5" or "1e66f5".
pub fn parse_hex(s: &str) -> Option<Color> {
    let h = s.trim().trim_start_matches('#');
    if h.len() != 6 || !h.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let n = u32::from_str_radix(h, 16).ok()?;
    Some(Color::from_rgb8((n >> 16) as u8, (n >> 8) as u8, n as u8))
}

pub fn hex(c: Color) -> String {
    let [r, g, b, _] = c.into_rgba8();
    format!("#{r:02x}{g:02x}{b:02x}")
}

pub fn is_dark(t: &Theme) -> bool {
    t.extended_palette().is_dark
}

fn file() -> PathBuf {
    crate::update::config_dir().join("settings.json")
}

impl Settings {
    /// The saved settings; anything missing or unreadable gets its default.
    pub fn load() -> Settings {
        if cfg!(test) {
            return Settings::default();
        }
        std::fs::read_to_string(file()).map(|s| Settings::from_json(&s)).unwrap_or_default()
    }

    pub fn save(&self) -> anyhow::Result<()> {
        if cfg!(test) {
            return Ok(()); // never touch the developer's own settings
        }
        std::fs::create_dir_all(crate::update::config_dir())?;
        let tmp = file().with_extension("json.tmp");
        std::fs::write(&tmp, self.to_json())?;
        std::fs::rename(tmp, file())?;
        Ok(())
    }

    fn from_json(s: &str) -> Settings {
        let v: serde_json::Value = serde_json::from_str(s).unwrap_or_default();
        let d = Settings::default();
        let theme = |k: &str, or: Theme| {
            v[k].as_str().and_then(|n| Theme::ALL.iter().find(|t| t.to_string() == n)).cloned().unwrap_or(or)
        };
        Settings {
            theme: theme("theme", d.theme),
            other_theme: theme("other_theme", d.other_theme),
            colors: Slot::ALL.map(|s| v[s.key()].as_str().and_then(parse_hex)),
            scale: Scale::ALL.into_iter().find(|s| v["scale"].as_u64() == Some(s.0.into())).unwrap_or(d.scale),
            password_once: v["password_once"].as_bool().unwrap_or(d.password_once),
        }
    }

    fn to_json(&self) -> String {
        let mut v = serde_json::json!({
            "theme": self.theme.to_string(),
            "other_theme": self.other_theme.to_string(),
            "scale": self.scale.0,
            "password_once": self.password_once,
        });
        for s in Slot::ALL {
            if let Some(c) = self.color(s) {
                v[s.key()] = hex(c).into();
            }
        }
        format!("{v:#}\n")
    }

    /// The user's own colour for this part, if set.
    pub fn color(&self, s: Slot) -> Option<Color> {
        self.colors[s as usize]
    }

    pub fn set_color(&mut self, s: Slot, c: Option<Color>) {
        self.colors[s as usize] = c;
    }

    /// The colour in use for this part: the user's, or the theme's.
    pub fn shown(&self, s: Slot) -> Color {
        let p = self.palette();
        match s {
            Slot::Accent => p.primary,
            Slot::Background => p.background,
            Slot::Text => p.text,
        }
    }

    /// Choose a theme. An own background or text colour would hide it, so
    /// those go back to the theme's; the accent stays.
    pub fn pick_theme(&mut self, t: Theme) {
        if is_dark(&t) != is_dark(&self.theme) {
            self.other_theme = std::mem::replace(&mut self.theme, t);
        } else {
            self.theme = t;
        }
        self.set_color(Slot::Background, None);
        self.set_color(Slot::Text, None);
    }

    pub fn reset_view(&mut self) {
        *self = Settings { password_once: self.password_once, ..Settings::default() };
    }

    fn palette(&self) -> Palette {
        let p = self.theme.palette();
        Palette {
            primary: self.color(Slot::Accent).unwrap_or(p.primary),
            background: self.color(Slot::Background).unwrap_or(p.background),
            text: self.color(Slot::Text).unwrap_or(p.text),
            ..p
        }
    }

    /// The theme with the user's colours in it.
    pub fn build_theme(&self) -> Theme {
        if self.colors.iter().all(Option::is_none) {
            return self.theme.clone();
        }
        Theme::custom("Custom", self.palette())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_and_loaded() {
        let mut s = Settings { scale: Scale(125), password_once: true, ..Settings::default() };
        s.pick_theme(Theme::Nord);
        s.set_color(Slot::Accent, parse_hex("#fe640b"));
        assert_eq!(Settings::from_json(&s.to_json()), s);
        // Damaged or odd files fall back to defaults, and to asking every time.
        assert_eq!(Settings::from_json("not json"), Settings::default());
        assert_eq!(Settings::from_json(r##"{"theme":"Nope","scale":9000,"accent":"#xyz","password_once":"yes"}"##), Settings::default());
    }

    #[test]
    fn colors() {
        assert_eq!(hex(parse_hex("1E66F5").unwrap()), "#1e66f5");
        assert!(parse_hex("#12345").is_none() && parse_hex("").is_none() && parse_hex("#+12345").is_none());
        let mut s = Settings::default();
        assert_eq!(s.build_theme(), Theme::CatppuccinMocha);
        s.set_color(Slot::Background, parse_hex("#ffffff"));
        assert!(!is_dark(&s.build_theme()));
        // Switching to light and back returns to the same theme.
        s.pick_theme(Theme::Dracula);
        s.pick_theme(s.other_theme.clone());
        assert_eq!((&s.theme, &s.other_theme), (&Theme::CatppuccinLatte, &Theme::Dracula));
        assert!(s.color(Slot::Background).is_none());
    }
}
