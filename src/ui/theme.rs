//! Atelier Paper (daylight default) & Studio Ink (optional dark mode) design tokens.
//!
//! Grounded in editorial document reading: crisp white PDF pages float over a calm cool-stone
//! desk (`#ECEEF2`) framed by porcelain chrome (`#F7F8FA`) and Fountain-Pen Cobalt (`#1E5AA8`).

use gpui::{
    AnyView, App, BoxShadow, Context, FontWeight, Global, Hsla, Pixels, Point, Render, Rgba,
    SharedString, Styled, Svg, Window, div, prelude::*, px, rgb, rgba, svg,
};

#[derive(Clone, Copy, Default)]
pub struct ActiveTheme(pub ThemeMode);

impl Global for ActiveTheme {}

pub const FONT_UI: &str = "Segoe UI";
pub const FONT_SERIF: &str = "Georgia";
pub const FONT_MONO: &str = "Consolas";

pub const TITLEBAR_H: f32 = 40.0;
pub const TOOLBAR_H: f32 = 46.0;
pub const SIDEBAR_W: f32 = 186.0;
pub const THUMB_CARD_W: f32 = 160.0;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum ThemeMode {
    #[default]
    Light,
    Dark,
}

impl ThemeMode {
    pub fn toggle(self) -> Self {
        match self {
            ThemeMode::Light => ThemeMode::Dark,
            ThemeMode::Dark => ThemeMode::Light,
        }
    }
}

#[derive(Clone, Copy)]
pub struct Theme {
    pub mode: ThemeMode,
    /// Reading desk behind PDF pages.
    pub canvas: Rgba,
    /// Titlebar, tab strip, thumbnail rail.
    pub chrome: Rgba,
    /// Toolbar and subtle raised panels.
    pub toolbar: Rgba,
    /// Tactile cards, active tab, modal sheets, inputs.
    pub surface: Rgba,
    /// Subtle hover fill on quiet controls.
    pub surface_hover: Rgba,
    /// Pressed / active toggle background.
    pub surface_active: Rgba,
    /// Recessed input / segmented well.
    pub well: Rgba,
    /// Hairline structural divider.
    pub hairline: Rgba,
    /// Stronger border for inputs, modals, and page framing.
    pub border: Rgba,
    /// Primary text and active icons.
    pub ink: Rgba,
    /// Secondary labels and metadata.
    pub ink_muted: Rgba,
    /// Subtle hints and placeholders.
    pub ink_subtle: Rgba,
    /// Fountain-Pen Cobalt signature accent.
    pub accent: Rgba,
    pub accent_hover: Rgba,
    pub accent_soft: Rgba,
    pub accent_border: Rgba,
    /// Semantic feedback colors.
    pub good: Rgba,
    pub good_soft: Rgba,
    pub warning: Rgba,
    pub warning_soft: Rgba,
    pub danger: Rgba,
    pub danger_soft: Rgba,
    /// Modal scrim overlay.
    pub scrim: Rgba,
    /// Page placeholder while preview renders.
    pub page_placeholder: Rgba,
}

impl Theme {
    pub fn of(mode: ThemeMode) -> Theme {
        match mode {
            ThemeMode::Light => Theme::atelier_paper(),
            ThemeMode::Dark => Theme::studio_ink(),
        }
    }

    /// Primary light editorial palette: calm cool-stone desk, porcelain chrome, Fountain-Pen Cobalt.
    pub fn atelier_paper() -> Theme {
        Theme {
            mode: ThemeMode::Light,
            canvas: rgb(0xECEEF2),
            chrome: rgb(0xF1F3F6),
            toolbar: rgb(0xFAFBFD),
            surface: rgb(0xFFFFFF),
            surface_hover: rgba(0x181C240E),
            surface_active: rgba(0x181C2418),
            well: rgb(0xECEFF4),
            hairline: rgb(0xDDE1E8),
            border: rgb(0xCBD2DC),
            ink: rgb(0x181C24),
            ink_muted: rgb(0x5A6373),
            ink_subtle: rgb(0x8891A0),
            accent: rgb(0x1E5AA8),
            accent_hover: rgb(0x174A8D),
            accent_soft: rgba(0x1E5AA81A),
            accent_border: rgba(0x1E5AA855),
            good: rgb(0x1D8456),
            good_soft: rgba(0x1D845618),
            warning: rgb(0xB4690E),
            warning_soft: rgba(0xD982181A),
            danger: rgb(0xC73838),
            danger_soft: rgba(0xC7383816),
            scrim: rgba(0x12161E70),
            page_placeholder: rgb(0xF8F9FB),
        }
    }

    /// Refined dark reading mode: deep architectural slate (not harsh pitch black).
    pub fn studio_ink() -> Theme {
        Theme {
            mode: ThemeMode::Dark,
            canvas: rgb(0x171A20),
            chrome: rgb(0x1D2028),
            toolbar: rgb(0x232730),
            surface: rgb(0x2A2F3A),
            surface_hover: rgba(0xFFFFFF12),
            surface_active: rgba(0xFFFFFF1E),
            well: rgb(0x191C23),
            hairline: rgb(0x2E3440),
            border: rgb(0x3B4252),
            ink: rgb(0xEEF1F6),
            ink_muted: rgb(0xA0A8B8),
            ink_subtle: rgb(0x6E7789),
            accent: rgb(0x5B9AF5),
            accent_hover: rgb(0x73AAFA),
            accent_soft: rgba(0x5B9AF524),
            accent_border: rgba(0x5B9AF566),
            good: rgb(0x3ECF8E),
            good_soft: rgba(0x3ECF8E20),
            warning: rgb(0xF0A840),
            warning_soft: rgba(0xF0A84022),
            danger: rgb(0xF06A6A),
            danger_soft: rgba(0xF06A6A22),
            scrim: rgba(0x090B0FAA),
            page_placeholder: rgb(0x242832),
        }
    }

    pub fn page_shadow(&self) -> Vec<BoxShadow> {
        let (a1, a2) = match self.mode {
            ThemeMode::Light => (rgba(0x12182616), rgba(0x1218260E)),
            ThemeMode::Dark => (rgba(0x00000058), rgba(0x00000038)),
        };
        vec![
            BoxShadow {
                color: Hsla::from(a1),
                offset: Point { x: px(0.0), y: px(4.0) },
                blur_radius: px(16.0),
                spread_radius: px(0.0),
            },
            BoxShadow {
                color: Hsla::from(a2),
                offset: Point { x: px(0.0), y: px(1.0) },
                blur_radius: px(3.0),
                spread_radius: px(0.0),
            },
        ]
    }

    pub fn card_shadow(&self) -> Vec<BoxShadow> {
        let a = match self.mode {
            ThemeMode::Light => rgba(0x12182614),
            ThemeMode::Dark => rgba(0x00000048),
        };
        vec![BoxShadow {
            color: Hsla::from(a),
            offset: Point { x: px(0.0), y: px(6.0) },
            blur_radius: px(18.0),
            spread_radius: px(-2.0),
        }]
    }

    pub fn modal_shadow(&self) -> Vec<BoxShadow> {
        let a = match self.mode {
            ThemeMode::Light => rgba(0x0E152530),
            ThemeMode::Dark => rgba(0x00000078),
        };
        vec![BoxShadow {
            color: Hsla::from(a),
            offset: Point { x: px(0.0), y: px(18.0) },
            blur_radius: px(48.0),
            spread_radius: px(-6.0),
        }]
    }
}

pub fn icon(path: &'static str, size: Pixels, color: Rgba) -> Svg {
    svg().path(path).size(size).text_color(color).flex_shrink_0()
}

struct TooltipCard {
    label: SharedString,
    shortcut: Option<SharedString>,
}

impl Render for TooltipCard {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let mut pill = div()
            .px(px(9.0))
            .py(px(5.0))
            .rounded(px(7.0))
            .bg(rgb(0x181C24))
            .border_1()
            .border_color(rgba(0xFFFFFF22))
            .shadow(vec![BoxShadow {
                color: Hsla::from(rgba(0x00000044)),
                offset: Point { x: px(0.0), y: px(4.0) },
                blur_radius: px(12.0),
                spread_radius: px(0.0),
            }])
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .child(
                div()
                    .font_family(FONT_UI)
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(0xF3F5F9))
                    .whitespace_nowrap()
                    .child(self.label.clone()),
            );

        if let Some(sc) = &self.shortcut {
            pill = pill.child(
                div()
                    .px(px(5.0))
                    .py(px(1.5))
                    .rounded(px(4.0))
                    .bg(rgba(0xFFFFFF18))
                    .font_family(FONT_UI)
                    .text_size(px(10.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(0xC9D1DF))
                    .whitespace_nowrap()
                    .child(sc.clone()),
            );
        }

        // Offset slightly below cursor so pointer doesn't obscure the label.
        div().pl(px(4.0)).pt(px(10.0)).child(pill)
    }
}

/// Builds a crisp GPUI tooltip closure displaying an Italian label and optional shortcut keycap.
pub fn tooltip(
    label: impl Into<SharedString>,
    shortcut: Option<&'static str>,
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let label = label.into();
    let shortcut = shortcut.map(SharedString::from);
    move |_window, cx| {
        let l = label.clone();
        let s = shortcut.clone();
        cx.new(|_| TooltipCard { label: l, shortcut: s }).into()
    }
}
