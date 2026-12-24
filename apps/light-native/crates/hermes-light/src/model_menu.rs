//! The panel behind the model name: search, models by provider, effort, fast mode.

use crate::{
    i18n::t,
    server::Server,
    theme::Tokens,
    ui::{self, icon, icon_button},
};
use gpui_kit::assets::IconName;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use hermes_client::api::Models;

const EFFORTS: [&str; 8] = ["none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra"];

#[derive(Clone, Default)]
pub struct Pick {
    pub model: Option<String>,
    pub provider: Option<String>,
    pub effort: Option<String>,
    pub fast: bool,
}

pub enum ModelMenuEvent {
    Model { model: String, provider: String },
    Effort(String),
    Fast(bool),
    Dismiss,
}

#[derive(Clone)]
enum Line {
    Provider(SharedString),
    Model { id: String, provider: String },
}

pub struct ModelMenu {
    server: Entity<Server>,
    profile: String,
    pick: Pick,
    search: Entity<InputState>,
    selected: usize,
    scroll: UniformListScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ModelMenuEvent> for ModelMenu {}

impl ModelMenu {
    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.search.update(cx, |search, cx| search.focus(window, cx));
    }

    pub fn new(
        server: Entity<Server>,
        profile: String,
        pick: Pick,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder(t("model.search")));
        search.update(cx, |search, cx| search.focus(window, cx));
        let subscriptions = vec![
            cx.subscribe_in(&search, window, |this, _, event, _, cx| match event {
                InputEvent::Change => {
                    this.selected = 0;
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    let lines = this.lines(cx);
                    let mut models = lines.iter().filter(|l| matches!(l, Line::Model { .. }));
                    if let Some(Line::Model { id, provider }) = models.nth(this.selected) {
                        this.choose(id.clone(), provider.clone(), cx);
                    }
                }
                _ => {}
            }),
            cx.observe(&server, |_, _, cx| cx.notify()),
        ];
        if !server.read(cx).models.contains_key(&profile) {
            server.update(cx, |server, cx| server.load_profile(&profile, false, cx));
        }
        Self {
            server,
            profile,
            pick,
            search,
            selected: 0,
            scroll: UniformListScrollHandle::new(),
            _subscriptions: subscriptions,
        }
    }

    fn lines(&self, cx: &App) -> Vec<Line> {
        let query = self.search.read(cx).value().trim().to_lowercase();
        let Some(models) = self.server.read(cx).models.get(&self.profile) else { return Vec::new() };
        lines(models, &query)
    }

    fn choose(&mut self, model: String, provider: String, cx: &mut Context<Self>) {
        cx.emit(ModelMenuEvent::Model { model, provider });
        cx.emit(ModelMenuEvent::Dismiss);
    }

    fn key(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let lines = self.lines(cx);
        let count = lines.iter().filter(|l| matches!(l, Line::Model { .. })).count();
        match event.keystroke.key.as_str() {
            "escape" => cx.emit(ModelMenuEvent::Dismiss),
            "down" if count > 0 => self.selected = (self.selected + 1) % count,
            "up" if count > 0 => self.selected = (self.selected + count - 1) % count,
            _ => return,
        }
        let mut seen = 0;
        let row = lines.iter().position(|l| {
            let model = matches!(l, Line::Model { .. });
            seen += model as usize;
            model && seen == self.selected + 1
        });
        if let Some(row) = row {
            self.scroll.scroll_to_item(row, ScrollStrategy::Center);
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn render_efforts(&self, tk: &Tokens, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let current = self.pick.effort.clone().unwrap_or_else(|| "medium".into());
        v_flex()
            .p_3()
            .gap_2()
            .border_t_1()
            .border_color(tk.line_menu)
            .child(div().text_size(rems(0.75)).text_color(tk.text_faint).child(t("effort.title")))
            .child(h_flex().flex_wrap().gap_1().children(EFFORTS.into_iter().enumerate().map(|(ix, effort)| {
                let on = effort == current;
                div()
                    .id(("effort", ix))
                    .px_2()
                    .h(px(26.))
                    .flex()
                    .items_center()
                    .rounded(px(5.))
                    .text_size(rems(0.78))
                    .cursor_pointer()
                    .bg(if on { tk.accent } else { tk.fill })
                    .text_color(if on { white() } else { tk.text_soft })
                    .when(!on, |d| d.hover(|d| d.bg(tk.fill_strong)))
                    .child(ui::effort_name(effort))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.pick.effort = Some(effort.into());
                        cx.emit(ModelMenuEvent::Effort(effort.into()));
                        cx.notify();
                    }))
            })))
    }
}

fn lines(models: &Models, query: &str) -> Vec<Line> {
    let mut out = Vec::new();
    for provider in &models.providers {
        let hits: Vec<_> = provider
            .models
            .iter()
            .filter(|m| {
                query.is_empty()
                    || m.id.to_lowercase().contains(query)
                    || ui::model_name(&m.id).to_lowercase().contains(query)
                    || provider.name.to_lowercase().contains(query)
            })
            .collect();
        if !hits.is_empty() {
            out.push(Line::Provider(provider.name.clone().into()));
            out.extend(hits.into_iter().map(|m| Line::Model { id: m.id.clone(), provider: provider.slug.clone() }));
        }
    }
    out
}

impl Render for ModelMenu {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tk = Tokens::get(cx);
        let lines = self.lines(cx);
        let models = self.server.read(cx).models.get(&self.profile).cloned();
        let loaded = models.is_some();
        // A model of the chat's provider may be known under another name of that provider.
        let same_provider = |slug: &str| match &self.pick.provider {
            None => true,
            Some(current) => {
                current == slug
                    || models.as_ref().is_some_and(|m| {
                        m.providers.iter().any(|p| p.slug == slug && p.aliases.iter().any(|a| a == current))
                    })
            }
        };
        let current = lines
            .iter()
            .position(|l| matches!(l, Line::Model { id, provider } if Some(id) == self.pick.model.as_ref() && same_provider(provider)))
            .or_else(|| lines.iter().position(|l| matches!(l, Line::Model { id, .. } if Some(id) == self.pick.model.as_ref())));
        let can_fast = models.as_ref().is_some_and(|m| {
            m.providers
                .iter()
                .flat_map(|p| &p.models)
                .any(|m| Some(&m.id) == self.pick.model.as_ref() && m.fast == Some(true))
        });
        let height = px((lines.len().clamp(1, 10) as f32) * 34.);
        let selected = self.selected;
        let list = lines.clone();
        v_flex()
            .id("model-menu")
            .w(px(400.))
            .rounded(px(10.))
            .bg(tk.menu)
            .border_1()
            .border_color(tk.line_menu)
            .shadow_lg()
            .text_size(rems(0.875))
            .text_color(tk.text)
            .capture_key_down(cx.listener(Self::key))
            .on_mouse_down_out(cx.listener(|_, _, _, cx| cx.emit(ModelMenuEvent::Dismiss)))
            .child(
                h_flex()
                    .p_2()
                    .gap_1()
                    .child(
                        Input::new(&self.search).small().prefix(icon(IconName::Search, 14.).text_color(tk.text_faint)),
                    )
                    .child(icon_button("refresh-models", IconName::RefreshCw, t("model.refresh"), cx).on_click(
                        cx.listener(|this, _, _, cx| {
                            let profile = this.profile.clone();
                            this.server.update(cx, |server, cx| server.load_profile(&profile, true, cx));
                        }),
                    )),
            )
            .when(lines.is_empty(), |d| {
                let text = if loaded { t("model.none") } else { t("list.loading") };
                d.child(div().px_4().py_3().text_color(tk.text_soft2).child(text))
            })
            .when(!lines.is_empty(), |d| {
                d.child(
                    uniform_list(
                        "models",
                        list.len(),
                        cx.processor(move |_, range: std::ops::Range<usize>, _, cx| {
                            range
                                .map(|ix| match &list[ix] {
                                    Line::Provider(name) => div()
                                        .h(px(34.))
                                        .px_4()
                                        .pt_3()
                                        .text_size(rems(0.72))
                                        .text_color(tk.text_faint)
                                        .child(name.clone())
                                        .into_any_element(),
                                    Line::Model { id, provider } => {
                                        let nth = list[..ix].iter().filter(|l| matches!(l, Line::Model { .. })).count();
                                        let (model, provider) = (id.clone(), provider.clone());
                                        div()
                                            .h(px(34.))
                                            .px_1()
                                            .child(
                                                h_flex()
                                                    .id(("model", ix))
                                                    .h(px(32.))
                                                    .px_3()
                                                    .gap_2()
                                                    .rounded(px(6.))
                                                    .cursor_pointer()
                                                    .when(nth == selected, |d| d.bg(tk.hover))
                                                    .hover(|d| d.bg(tk.fill_strong))
                                                    .child(
                                                        div().flex_1().min_w_0().truncate().child(ui::model_name(id)),
                                                    )
                                                    .when(current == Some(ix), |d| {
                                                        d.child(icon(IconName::Check, 15.).text_color(tk.accent_text))
                                                    })
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.choose(model.clone(), provider.clone(), cx);
                                                    })),
                                            )
                                            .into_any_element()
                                    }
                                })
                                .collect()
                        }),
                    )
                    .track_scroll(&self.scroll)
                    .h(height)
                    .mb_1(),
                )
            })
            .child(self.render_efforts(&tk, cx))
            .when(can_fast, |d| {
                d.child(
                    h_flex()
                        .px_3()
                        .py_2()
                        .justify_between()
                        .border_t_1()
                        .border_color(tk.line_menu)
                        .child(h_flex().gap_2().child(icon(IconName::Zap, 14.)).child(t("speed.fast")))
                        .child(Switch::new("fast").checked(self.pick.fast).small().on_change(cx.listener(
                            |this, on: &bool, _, cx| {
                                this.pick.fast = *on;
                                cx.emit(ModelMenuEvent::Fast(*on));
                                cx.notify();
                            },
                        ))),
                )
            })
    }
}
