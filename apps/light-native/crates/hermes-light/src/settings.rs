//! Settings of this app. Server settings belong to the server.

use crate::{
    i18n::{self, Language, t, ta},
    prefs::Env,
    server::Server,
    theme::{self, Appearance, Tokens},
    ui::{dot, quiet_button},
};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Sizable as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use hermes_client::client::ConnState;
use hermes_client::store::{Connection, Store};
use std::rc::Rc;
use std::sync::Arc;

pub const SIZES: [u32; 6] = [90, 100, 110, 125, 150, 175];

type Switcher = Rc<dyn Fn(Option<String>, &mut Window, &mut App)>;

pub struct Settings {
    store: Arc<Store>,
    connections: Vec<Connection>,
    current: String,
    server: Entity<Server>,
    switch: Switcher,
}

impl Settings {
    pub fn new(
        store: Arc<Store>,
        current: String,
        server: Entity<Server>,
        switch: impl Fn(Option<String>, &mut Window, &mut App) + 'static,
    ) -> Self {
        Self { connections: store.list(), store, current, server, switch: Rc::new(switch) }
    }

    /// A row of choices with one filled.
    fn choices<T: Copy + PartialEq + 'static>(
        &self,
        id: &'static str,
        options: Vec<(T, SharedString)>,
        current: T,
        cx: &mut Context<Self>,
        pick: fn(T, &mut Window, &mut App),
    ) -> impl IntoElement + use<T> {
        let tk = Tokens::get(cx);
        h_flex().gap_0p5().p_0p5().rounded(px(7.)).bg(tk.fill).children(options.into_iter().enumerate().map(
            move |(ix, (value, label))| {
                let on = value == current;
                div()
                    .id((id, ix))
                    .px_2p5()
                    .h(px(26.))
                    .flex()
                    .items_center()
                    .rounded(px(5.))
                    .cursor_pointer()
                    .text_size(rems(0.78))
                    .text_color(if on { tk.text } else { tk.text_soft2 })
                    .when(on, |d| d.bg(tk.fill_strong).font_weight(FontWeight::SEMIBOLD))
                    .child(label)
                    .on_click(cx.listener(move |_, _, window, cx| {
                        pick(value, window, cx);
                        cx.notify();
                    }))
            },
        ))
    }

    fn row(&self, label: &'static str, control: impl IntoElement) -> Div {
        h_flex().min_h(px(38.)).justify_between().gap_4().text_size(rems(0.8438)).child(label).child(control)
    }

    fn section(&self, title: &'static str, tk: &Tokens) -> Div {
        v_flex().gap_0p5().child(div().pb_1().text_size(rems(0.75)).text_color(tk.text_faint).child(title))
    }

    fn toggle(
        &self,
        id: &'static str,
        on: bool,
        cx: &mut Context<Self>,
        set: fn(&mut crate::prefs::Prefs, bool),
    ) -> Switch {
        Switch::new(id).small().checked(on).on_change(cx.listener(move |_, on: &bool, _, cx| {
            let on = *on;
            Env::edit(cx, |prefs| set(prefs, on));
            cx.notify();
        }))
    }
}

pub fn set_text_size(percent: u32, cx: &mut App) {
    Env::edit(cx, |prefs| prefs.text_size = percent);
    theme::apply(Env::get(cx).prefs.appearance, percent, cx);
    cx.refresh_windows();
}

/// One step larger or smaller.
pub fn step_text_size(up: bool, cx: &mut App) {
    let now = Env::get(cx).prefs.text_size;
    let next = if up { SIZES.into_iter().find(|s| *s > now) } else { SIZES.into_iter().rev().find(|s| *s < now) };
    if let Some(next) = next {
        set_text_size(next, cx);
    }
}

impl Render for Settings {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tk = Tokens::get(cx);
        let prefs = Env::get(cx).prefs.clone();
        let modes = vec![
            (Appearance::System, t("set.mode_auto").into()),
            (Appearance::Light, t("set.mode_light").into()),
            (Appearance::Dark, t("set.mode_dark").into()),
        ];
        let languages = vec![
            (Language::System, t("set.lang_auto").into()),
            (Language::Korean, "한국어".into()),
            (Language::English, "English".into()),
        ];
        let sizes = SIZES.map(|s| (s, SharedString::from(format!("{s}%")))).to_vec();
        let appearance = self
            .section(t("set.appearance"), &tk)
            .child(self.row(
                t("set.mode"),
                self.choices("mode", modes, prefs.appearance, cx, |mode, _, cx| {
                    Env::edit(cx, |prefs| prefs.appearance = mode);
                    theme::apply(mode, Env::get(cx).prefs.text_size, cx);
                    cx.refresh_windows();
                }),
            ))
            .child(self.row(
                t("set.text_size"),
                self.choices("size", sizes, prefs.text_size, cx, |size, _, cx| set_text_size(size, cx)),
            ))
            .child(self.row(
                t("set.language"),
                self.choices("language", languages, prefs.language, cx, |language, _, cx| {
                    Env::edit(cx, |prefs| prefs.language = language);
                    i18n::set_language(language);
                    cx.refresh_windows();
                }),
            ))
            .child(self.row(
                t("set.tool_view"),
                self.toggle("technical", prefs.technical_tools, cx, |prefs, on| prefs.technical_tools = on),
            ));

        let notify = prefs.notify.clone();
        let mut notifications = self.section(t("set.notif"), &tk).child(
            self.row(t("set.notif_enable"), self.toggle("notify", notify.enabled, cx, |p, on| p.notify.enabled = on)),
        );
        if notify.enabled {
            notifications = notifications
                .child(self.row(
                    t("set.notif_approval"),
                    self.toggle("n-approval", notify.approval, cx, |p, on| p.notify.approval = on),
                ))
                .child(
                    self.row(
                        t("set.notif_input"),
                        self.toggle("n-input", notify.input, cx, |p, on| p.notify.input = on),
                    ),
                )
                .child(
                    self.row(t("set.notif_done"), self.toggle("n-done", notify.done, cx, |p, on| p.notify.done = on)),
                )
                .child(
                    self.row(
                        t("set.notif_error"),
                        self.toggle("n-error", notify.error, cx, |p, on| p.notify.error = on),
                    ),
                )
                .child(
                    h_flex()
                        .justify_between()
                        .gap_4()
                        .child(div().text_size(rems(0.75)).text_color(tk.text_faint).child(t("set.notif_hint")))
                        .child(quiet_button("test-note", cx).outline().label(t("set.notif_test")).on_click(
                            |_, window, cx| {
                                struct Test;
                                let note = Notification::new().id::<Test>().title("Hermes Light");
                                let note = note.message(t("os.done")).system();
                                window.push_notification(note, cx);
                            },
                        )),
                );
        }

        let machines = self
            .section(t("set.connections"), &tk)
            .children(self.connections.clone().into_iter().enumerate().map(|(ix, connection)| {
                let current = connection.id == self.current;
                let (open, remove) = (connection.id.clone(), connection.id.clone());
                h_flex()
                    .min_h(px(40.))
                    .gap_2()
                    .text_size(rems(0.8438))
                    .child(dot(if current { tk.ok } else { tk.text_faint }))
                    .child(
                        v_flex().flex_1().min_w_0().child(div().truncate().child(connection.label.clone())).child(
                            div()
                                .truncate()
                                .text_size(rems(0.7))
                                .text_color(tk.text_faint)
                                .child(connection.endpoint.host().to_owned()),
                        ),
                    )
                    .when(current, |d| {
                        d.child(div().text_size(rems(0.75)).text_color(tk.text_faint).child(t("set.current")))
                    })
                    .when(!current, |d| {
                        d.child(quiet_button(("switch", ix), cx).label(t("set.switch")).on_click(cx.listener(
                            move |this, _, window, cx| (this.switch.clone())(Some(open.clone()), window, cx),
                        )))
                    })
                    .child(quiet_button(("remove", ix), cx).label(t("set.remove_machine")).on_click(cx.listener(
                        move |this, _, window, cx| {
                            if let Err(error) = this.store.remove(&remove) {
                                window.push_notification(Notification::error(error.to_string()), cx);
                                return;
                            }
                            this.connections.retain(|c| c.id != remove);
                            if current {
                                (this.switch.clone())(None, window, cx);
                            }
                            cx.notify();
                        },
                    )))
            }))
            .child(
                h_flex().pt_1().child(
                    quiet_button("add-machine", cx)
                        .outline()
                        .label(t("set.add_machine"))
                        .on_click(cx.listener(|this, _, window, cx| (this.switch.clone())(None, window, cx))),
                ),
            );

        let version = match &self.server.read(cx).state {
            ConnState::Online { version } => Some(ta("set.server_version", version)),
            _ => None,
        };
        let about = self
            .section(t("set.about"), &tk)
            .child(self.row(
                "Hermes Light Native",
                div().text_color(tk.text_soft2).child(ta("set.version", env!("CARGO_PKG_VERSION"))),
            ))
            .children(version.map(|v| div().text_size(rems(0.78)).text_color(tk.text_soft2).child(v)))
            .child(div().py_1().text_size(rems(0.72)).text_color(tk.text_faint).child(t("set.licences")))
            .child(h_flex().child(quiet_button("logs", cx).outline().label(t("set.log")).on_click(|_, _, cx| {
                cx.reveal_path(&Env::get(cx).dir.join("logs").join("app.log"));
            })));

        v_flex()
            .id("settings")
            .max_h(rems(36.))
            .overflow_y_scroll()
            .gap_5()
            .pr_2()
            .text_color(tk.text)
            .child(appearance)
            .child(notifications)
            .child(machines)
            .child(about)
    }
}
