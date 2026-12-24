//! Colours and metrics of the Hermes desktop design, applied on top of gpui-component's theme.

use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::{App, Global, Hsla, WindowAppearance, px, rgb, rgba};
use serde::{Deserialize, Serialize};

pub const FONT: &str = "Pretendard";
/// Latin only. Korean titles use [`FONT`].
pub const FONT_DISPLAY: &str = "Oswald";
pub const FONT_MONO: &str = "JetBrains Mono";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Appearance {
    #[default]
    System,
    Light,
    Dark,
}

/// Colours of the design that gpui-component's palette has no name for.
#[derive(Clone, Copy)]
pub struct Tokens {
    pub canvas: Hsla,
    pub panel: Hsla,
    pub chat: Hsla,
    pub line: Hsla,
    pub line_menu: Hsla,
    pub line_field: Hsla,
    pub text: Hsla,
    pub text_soft: Hsla,
    pub text_soft2: Hsla,
    pub text_faint: Hsla,
    pub hover: Hsla,
    pub fill: Hsla,
    pub fill_strong: Hsla,
    /// Fill with white on it.
    pub accent: Hsla,
    pub accent_hover: Hsla,
    /// Text, lines and marks.
    pub accent_text: Hsla,
    pub row_selected: Hsla,
    pub row_selected_line: Hsla,
    pub code_text: Hsla,
    pub card: Hsla,
    pub tool_card: Hsla,
    pub menu: Hsla,
    pub composer: Hsla,
    pub cta: Hsla,
    pub cta_ink: Hsla,
    pub ok: Hsla,
    pub warn: Hsla,
    pub bad: Hsla,
    pub bad_solid: Hsla,
    pub error_fill: Hsla,
    pub error_line: Hsla,
    pub scrim: Hsla,
}

impl Global for Tokens {}

fn c(hex: u32) -> Hsla {
    rgb(hex).into()
}

fn ca(hex: u32) -> Hsla {
    rgba(hex).into()
}

impl Tokens {
    pub fn get(cx: &App) -> Tokens {
        *cx.global::<Tokens>()
    }

    fn light() -> Self {
        Self {
            canvas: c(0xf2f2f2),
            panel: c(0xfdfdfd),
            chat: c(0xf4f4f4),
            line: ca(0x1414141a),
            line_menu: ca(0x15151524),
            line_field: ca(0x16161952),
            text: c(0x171719),
            text_soft: ca(0x161619cc),
            text_soft2: ca(0x181819b8),
            text_faint: ca(0x171719a3),
            hover: ca(0x1a1a1a0a),
            fill: ca(0x0000000a),
            fill_strong: ca(0x1414141a),
            accent: c(0x0000f2),
            accent_hover: c(0x0303d4),
            accent_text: c(0x0000f2),
            row_selected: ca(0x0000ef1f),
            row_selected_line: ca(0x0000f261),
            code_text: ca(0x141414e0),
            card: c(0xfbfbfb),
            tool_card: ca(0x0000000d),
            menu: c(0xffffff),
            composer: c(0xffffff),
            cta: ca(0x171718e6),
            cta_ink: c(0xffffff),
            ok: c(0x0f6d4a),
            warn: c(0x8a4b00),
            bad: c(0xa22a20),
            bad_solid: c(0xa22a20),
            error_fill: ca(0xb3264014),
            error_line: ca(0xb4283c66),
            scrim: ca(0x00000033),
        }
    }

    fn dark() -> Self {
        Self {
            canvas: c(0x06060a),
            panel: c(0x11111c),
            chat: c(0x0d0d19),
            line: ca(0xebebeb1a),
            line_menu: ca(0xf1f1f124),
            line_field: ca(0xf2f2f23d),
            text: c(0xf2f2f2),
            text_soft: ca(0xf1f1f1b3),
            text_soft2: ca(0xf2f2f2a3),
            text_faint: ca(0xf2f2f299),
            hover: ca(0xffffff0a),
            fill: ca(0xebebeb0d),
            fill_strong: ca(0xebebeb1a),
            accent: c(0x0000f2),
            accent_hover: c(0x2222f2),
            accent_text: c(0x8585ff),
            row_selected: c(0x1f202c),
            row_selected_line: ca(0xf2f2f229),
            code_text: ca(0xffffffe0),
            card: c(0x191925),
            tool_card: ca(0x1b1b39aa),
            menu: c(0x202033),
            composer: c(0x17172f),
            cta: ca(0xf2f2f2e6),
            cta_ink: c(0x17172f),
            ok: ca(0x00f27a99),
            warn: c(0xf2c230),
            bad: c(0xff7373),
            bad_solid: c(0xa22a20),
            error_fill: ca(0xf299a614),
            error_line: ca(0xf0949e66),
            scrim: ca(0x00000080),
        }
    }
}

/// Installs the palette. `percent` scales every text size and rem-based length.
pub fn apply(appearance: Appearance, percent: u32, cx: &mut App) {
    let dark = match appearance {
        Appearance::Light => false,
        Appearance::Dark => true,
        Appearance::System => {
            matches!(cx.window_appearance(), WindowAppearance::Dark | WindowAppearance::VibrantDark)
        }
    };
    let t = if dark { Tokens::dark() } else { Tokens::light() };
    cx.set_global(t);
    Theme::change(if dark { ThemeMode::Dark } else { ThemeMode::Light }, None, cx);
    let scale = percent as f32 / 100.;
    let theme = Theme::global_mut(cx);
    theme.font_family = FONT.into();
    theme.mono_font_family = FONT_MONO.into();
    theme.font_size = px(16. * scale);
    theme.mono_font_size = px(12. * scale);
    theme.radius = px(6.);
    theme.radius_lg = px(10.);
    let k = &mut theme.colors;
    k.background = t.chat;
    k.foreground = t.text;
    k.border = t.line;
    k.input = t.line_field;
    k.ring = t.accent_text;
    k.muted = t.fill;
    k.muted_foreground = t.text_soft2;
    k.accent = t.fill_strong;
    k.accent_foreground = t.text;
    k.primary = t.accent;
    k.primary_hover = t.accent_hover;
    k.primary_active = c(0x0000c2);
    k.primary_foreground = c(0xffffff);
    k.button_primary = k.primary;
    k.button_primary_hover = k.primary_hover;
    k.button_primary_active = k.primary_active;
    k.button_primary_foreground = k.primary_foreground;
    k.danger = t.bad_solid;
    k.danger_foreground = c(0xffffff);
    k.link = t.accent_text;
    k.link_hover = t.accent_text;
    k.link_active = t.accent_text;
    k.popover = t.menu;
    k.popover_foreground = t.text;
    k.selection = t.accent_text.opacity(0.28);
    k.caret = t.text;
    k.table_head = if dark { ca(0x1d1d2059) } else { ca(0xe8e8e859) };
    k.table_head_foreground = t.text_soft;
    k.table_hover = t.hover;
    k.success = t.ok;
    k.warning = t.warn;
    k.title_bar = t.chat;
    k.title_bar_border = t.line;
    k.overlay = t.scrim;
    k.scrollbar_thumb = t.fill_strong;
    k.scrollbar_thumb_hover = t.line_field;
    // Buttons and dialogs read this second copy of the palette.
    theme.tokens = (&theme.colors).into();
    Theme::sync_base(cx);
    cx.refresh_windows();
}
