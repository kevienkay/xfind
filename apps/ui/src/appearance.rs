//! One palette for search, preferences and onboarding. No per-row resources.
use fastfind_app::config::Appearance;
use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::{rgb, App, Global, Hsla, Window};

pub struct Preference(pub Appearance);
impl Global for Preference {}

pub fn preference(cx: &App) -> Appearance {
    cx.try_global::<Preference>()
        .map_or(Appearance::System, |p| p.0)
}

pub fn apply(value: Appearance, window: Option<&mut Window>, cx: &mut App) {
    cx.set_global(Preference(value));
    match value {
        Appearance::System => Theme::sync_system_appearance(window, cx),
        Appearance::Light => Theme::change(ThemeMode::Light, window, cx),
        Appearance::Dark => Theme::change(ThemeMode::Dark, window, cx),
    }
}

pub fn follow_system(window: &mut Window, cx: &mut App) {
    if preference(cx) == Appearance::System {
        Theme::sync_system_appearance(Some(window), cx);
    }
}

#[derive(Clone, Copy)]
pub struct Palette {
    pub background: Hsla,
    pub surface: Hsla,
    pub hover: Hsla,
    pub selected: Hsla,
    pub border: Hsla,
    pub text: Hsla,
    pub muted: Hsla,
    pub subtle: Hsla,
    pub accent: Hsla,
    pub warning: Hsla,
    pub danger: Hsla,
    pub danger_surface: Hsla,
    pub snippet: Hsla,
}

pub fn palette(cx: &App) -> Palette {
    palette_for(
        cx.try_global::<Theme>()
            .is_some_and(|theme| theme.mode.is_dark()),
    )
}

fn palette_for(dark: bool) -> Palette {
    if dark {
        Palette {
            background: rgb(0x11151c).into(),
            surface: rgb(0x191f29).into(),
            hover: rgb(0x222c3a).into(),
            selected: rgb(0x223b58).into(),
            border: rgb(0x2b3544).into(),
            text: rgb(0xe8edf5).into(),
            muted: rgb(0xa9b7ca).into(),
            subtle: rgb(0x8493a8).into(),
            accent: rgb(0x84b8ff).into(),
            warning: rgb(0xf5c66d).into(),
            danger: rgb(0xffa8a8).into(),
            danger_surface: rgb(0x311f28).into(),
            snippet: rgb(0xb1cbbb).into(),
        }
    } else {
        Palette {
            background: rgb(0xf8fafc).into(),
            surface: rgb(0xffffff).into(),
            hover: rgb(0xeef2f7).into(),
            selected: rgb(0xe1edff).into(),
            border: rgb(0xdce3ec).into(),
            text: rgb(0x182538).into(),
            muted: rgb(0x4a5c73).into(),
            subtle: rgb(0x60718a).into(),
            accent: rgb(0x245db2).into(),
            warning: rgb(0x8a5700).into(),
            danger: rgb(0xb42337).into(),
            danger_surface: rgb(0xffeef0).into(),
            snippet: rgb(0x38634c).into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn luminance(color: Hsla) -> f64 {
        let rgb = color.to_rgb();
        let linear = |value: f32| {
            let v = value as f64;
            if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * linear(rgb.r) + 0.7152 * linear(rgb.g) + 0.0722 * linear(rgb.b)
    }
    #[test]
    fn normal_and_selected_text_meet_minimum_contrast_in_both_themes() {
        for dark in [false, true] {
            let p = palette_for(dark);
            for (name, color, background) in [
                ("text", p.text, p.background),
                ("muted", p.muted, p.background),
                ("status", p.subtle, p.background),
                ("hit", p.accent, p.background),
                ("selected text", p.text, p.selected),
                ("selected path", p.muted, p.selected),
                ("selected hit", p.accent, p.selected),
            ] {
                let a = luminance(color);
                let b = luminance(background);
                let ratio = (a.max(b) + 0.05) / (a.min(b) + 0.05);
                assert!(ratio >= 4.5, "{name} dark={dark}: {ratio}");
            }
        }
    }
}
