//! Small building blocks shared by all views.

use crate::theme::Tokens;
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonCustomVariant, ButtonVariants as _};
use gpui_kit::component::{Icon, Sizable as _, Size};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::time::Duration;

gpui_kit::assets::icon_assets!(pub ExtraIcons, [
    MessageSquare, MessageSquarePlus, SquarePen, Search, Archive, Pin, PinOff, GitBranch, Pencil, Trash, Paperclip,
    FileText, Image, Terminal, Globe, Wrench, Lightbulb, ListTodo, Bot, ShieldAlert, KeyRound, Send, CircleStop,
    WifiOff, LogOut, Server, Zap, Keyboard, MessageCircleQuestionMark, CalendarClock, MessagesSquare, Gauge, Mail,
    X, ArrowUp, Square, Plus, RefreshCw, PanelLeft, Settings2, Ellipsis, Minimize2, ChevronDown, ChevronRight, Check,
    CircleAlert, CircleCheck, CircleX, Circle, LoaderCircle, Copy
]);

/// Component icons first, then the ones above.
pub struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> Result<Option<std::borrow::Cow<'static, [u8]>>> {
        match ExtraIcons.load(path)? {
            Some(bytes) => Ok(Some(bytes)),
            None => gpui_kit::assets::Assets.load(path),
        }
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut all = gpui_kit::assets::Assets.list(path)?;
        all.extend(ExtraIcons.list(path)?);
        Ok(all)
    }
}

pub fn icon(name: gpui_kit::assets::IconName, size: f32) -> Icon {
    Icon::new(name).with_size(Size::Size(px(size)))
}

/// The step all visible spinners show. It only runs while one of them is on the screen.
struct SpinClock {
    step: u8,
    _tick: Task<()>,
}

struct SharedClock(WeakEntity<SpinClock>);

impl Global for SharedClock {}

struct Spin {
    clock: Entity<SpinClock>,
    _seen: Subscription,
}

impl Spin {
    fn new(cx: &mut Context<Self>) -> Self {
        let clock = cx.try_global::<SharedClock>().and_then(|shared| shared.0.upgrade()).unwrap_or_else(|| {
            let clock = cx.new(|cx| SpinClock {
                step: 0,
                _tick: cx.spawn(async |this, cx| {
                    loop {
                        cx.background_executor().timer(Duration::from_millis(100)).await;
                        let next = this.update(cx, |this: &mut SpinClock, cx| {
                            this.step = (this.step + 1) % 8;
                            cx.notify();
                        });
                        if next.is_err() {
                            break;
                        }
                    }
                }),
            });
            cx.set_global(SharedClock(clock.downgrade()));
            clock
        });
        let seen = cx.observe(&clock, |_, _, cx| cx.notify());
        Self { clock, _seen: seen }
    }
}

/// Moves in eight steps, ten a second. A smooth one redraws the whole window at the refresh rate of
/// the screen, which costs more than everything else the app does while a chat runs.
#[derive(IntoElement)]
pub struct Spinner {
    size: f32,
    color: Option<Hsla>,
}

impl Spinner {
    pub fn new(size: f32) -> Self {
        Self { size, color: None }
    }

    pub fn color(mut self, color: Hsla) -> Self {
        self.color = Some(color);
        self
    }
}

impl RenderOnce for Spinner {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let turn = if cx.reduce_motion() {
            0.
        } else {
            let spin = window.use_keyed_state("spin", cx, |_, cx| Spin::new(cx));
            f32::from(spin.read(cx).clock.read(cx).step) / 8.
        };
        icon(IconName::Loader, self.size)
            .when_some(self.color, |d, color| d.text_color(color))
            .transform(Transformation::rotate(percentage(turn)))
    }
}

/// Square icon button without a frame.
pub fn icon_button(id: impl Into<ElementId>, name: gpui_kit::assets::IconName, tip: &'static str, cx: &App) -> Button {
    let t = Tokens::get(cx);
    Button::new(id)
        .icon(icon(name, 16.))
        .tooltip(tip)
        .custom(
            ButtonCustomVariant::new(cx)
                .color(transparent_black())
                .foreground(t.text_soft2)
                .hover(t.fill_strong)
                .active(t.fill_strong),
        )
        .small()
}

/// Text button that only shows a fill on hover.
pub fn quiet_button(id: impl Into<ElementId>, cx: &App) -> Button {
    let t = Tokens::get(cx);
    Button::new(id)
        .custom(
            ButtonCustomVariant::new(cx)
                .color(transparent_black())
                .foreground(t.text_soft)
                .hover(t.fill_strong)
                .active(t.fill_strong),
        )
        .small()
}

pub fn dot(color: Hsla) -> Div {
    div().flex_none().size(px(6.)).rounded_full().bg(color)
}

/// One key of a shortcut hint.
pub fn key_hint(key: &'static str, t: &Tokens) -> Div {
    div()
        .px_1p5()
        .rounded(px(3.))
        .bg(t.fill)
        .font_family(crate::theme::FONT_MONO)
        .text_size(rems(0.7))
        .text_color(t.text_faint)
        .child(key)
}

/// A page or dialog title. Oswald has no Hangul, so Korean uses the interface font.
pub fn title(text: &'static str, size: f32) -> Div {
    div()
        .text_size(rems(size / 16.))
        .line_height(relative(1.2))
        .map(|d| {
            if text.is_ascii() {
                d.font_family(crate::theme::FONT_DISPLAY)
            } else {
                d.font_weight(FontWeight::SEMIBOLD).text_size(rems(size * 0.82 / 16.))
            }
        })
        .child(text)
}

/// Title of a dialog or a card.
pub fn heading(text: impl Into<SharedString>) -> Div {
    div().text_size(rems(1.05)).font_weight(FontWeight::SEMIBOLD).child(text.into())
}

pub fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0., |d| d.as_secs_f64())
}

/// "8s", "3m 12s".
pub fn duration(seconds: f64) -> String {
    let s = seconds.round().max(0.) as u64;
    let korean = crate::i18n::korean();
    match (s, korean) {
        (0..60, true) => format!("{s}초"),
        (0..60, false) => format!("{s}s"),
        (_, true) => format!("{}분 {}초", s / 60, s % 60),
        (_, false) => format!("{}m {}s", s / 60, s % 60),
    }
}

/// 999, 1.2k, 64k, 1.5M
pub fn tokens(n: u64) -> String {
    let short = |v: f64, unit: &str| format!("{v:.1}{unit}").replace(".0", "");
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => short(n as f64 / 1e3, "k"),
        _ => short(n as f64 / 1e6, "M"),
    }
}

/// The name shown for a model id (rules of the desktop app).
pub fn model_name(id: &str) -> String {
    let base = id.rsplit('/').next().unwrap_or(id);
    if let Some(rest) = base.strip_prefix("gpt-") {
        return format!("GPT-{rest}");
    }
    let base = base.strip_prefix("claude-").unwrap_or(base);
    let mut out = String::new();
    let mut previous = "";
    for part in base.split('-').filter(|p| !p.is_empty()) {
        let number = |s: &str| !s.is_empty() && s.len() <= 2 && s.bytes().all(|b| b.is_ascii_digit());
        if number(part) && number(previous) {
            out.push('.');
        } else if !out.is_empty() {
            out.push(' ');
        }
        match part {
            "deepseek" => out.push_str("DeepSeek"),
            "glm" => out.push_str("GLM"),
            "minimax" => out.push_str("MiniMax"),
            "openai" => out.push_str("OpenAI"),
            "ernie" => out.push_str("ERNIE"),
            "mimo" => out.push_str("MiMo"),
            _ => {
                let mut chars = part.chars();
                out.extend(chars.next().map(|c| c.to_ascii_uppercase()));
                out.push_str(chars.as_str());
            }
        }
        previous = part;
    }
    out
}

pub fn effort_name(effort: &str) -> &'static str {
    use crate::i18n::t;
    match effort {
        "none" => t("effort.none"),
        "minimal" => t("effort.minimal"),
        "low" => t("effort.low"),
        "high" => t("effort.high"),
        "xhigh" => t("effort.xhigh"),
        "max" => t("effort.max"),
        "ultra" => t("effort.ultra"),
        _ => t("effort.medium"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::prelude::v1::test;

    #[test]
    fn names_and_numbers() {
        assert_eq!(model_name("claude-opus-5-6"), "Opus 5.6");
        assert_eq!(model_name("openai/gpt-5.5"), "GPT-5.5");
        assert_eq!(model_name("mock-model"), "Mock Model");
        assert_eq!(model_name("mock-model-2"), "Mock Model 2");
        assert_eq!(tokens(999), "999");
        assert_eq!(tokens(1200), "1.2k");
        assert_eq!(tokens(64000), "64k");
        assert_eq!(tokens(1_500_000), "1.5M");
    }
}
