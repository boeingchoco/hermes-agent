//! Cards for what the agent waits for: approvals, questions, passwords.

use crate::{
    chat::{Chat, toast},
    dialogs::main_button,
    i18n::{t, ta, tab},
    theme::{FONT_MONO, Tokens},
    ui::{icon, quiet_button},
};
use gpui_kit::assets::IconName;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use hermes_client::model::{ApprovalChoice, Prompt, PromptKind, Question, SessionKey};

/// What the user has entered so far for one prompt.
pub struct PromptUi {
    /// An answer is on its way.
    sending: bool,
    /// Per question: the chosen labels.
    chosen: Vec<Vec<String>>,
    /// Per question the free text field; for a secret the masked field.
    fields: Vec<Entity<InputState>>,
    _subscriptions: Vec<Subscription>,
}

impl Chat {
    /// Creates and drops the fields that belong to the open prompts.
    pub(crate) fn sync_prompts(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let prompts = self.transcript.prompts();
        self.prompt_ui.retain(|id, _| prompts.iter().any(|p| p.id == *id));
        for prompt in prompts {
            if self.prompt_ui.contains_key(&prompt.id) {
                continue;
            }
            let (count, masked) = match &prompt.kind {
                PromptKind::Clarify { questions } => (questions.len(), false),
                PromptKind::Secret { .. } => (1, true),
                _ => (0, false),
            };
            let mut subscriptions = Vec::new();
            let fields = (0..count)
                .map(|_| {
                    let hint = if masked { t("connect.password") } else { t("clarify.placeholder") };
                    let field = cx.new(|cx| InputState::new(window, cx).placeholder(hint).masked(masked));
                    let id = prompt.id.clone();
                    subscriptions.push(cx.subscribe_in(
                        &field,
                        window,
                        move |this, _, event, window, cx| match event {
                            InputEvent::PressEnter { .. } => this.answer(&id, window, cx),
                            InputEvent::Change => cx.notify(),
                            _ => {}
                        },
                    ));
                    field
                })
                .collect();
            self.prompt_ui.insert(
                prompt.id.clone(),
                PromptUi { sending: false, chosen: vec![Vec::new(); count], fields, _subscriptions: subscriptions },
            );
        }
    }

    pub(crate) fn render_prompts(&self, tk: &Tokens, cx: &mut Context<Self>) -> Vec<AnyElement> {
        self.transcript
            .prompts()
            .iter()
            .map(|prompt| {
                let body = match &prompt.kind {
                    PromptKind::Approval { command, description, choices } => {
                        self.render_approval(&prompt.id, command, description, choices, tk, cx).into_any_element()
                    }
                    PromptKind::Clarify { questions } => {
                        self.render_questions(&prompt.id, questions, tk, cx).into_any_element()
                    }
                    PromptKind::Secret { title, detail } => {
                        self.render_secret(&prompt.id, title, detail, tk, cx).into_any_element()
                    }
                    PromptKind::Unsupported { title } => div().child(title.clone()).into_any_element(),
                };
                v_flex()
                    .id(SharedString::from(format!("prompt-{}", prompt.id)))
                    .p_4()
                    .gap_3()
                    .rounded(px(10.))
                    .border_1()
                    .border_color(tk.line_field)
                    .bg(tk.card)
                    .text_size(rems(0.875))
                    .child(body)
                    .into_any_element()
            })
            .collect()
    }

    fn render_approval(
        &self,
        id: &str,
        command: &str,
        description: &str,
        choices: &[ApprovalChoice],
        tk: &Tokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let sending = self.prompt_ui.get(id).is_some_and(|ui| ui.sending);
        let has = |choice| choices.contains(&choice);
        let click = |choice: ApprovalChoice| {
            let id = id.to_owned();
            cx.listener(move |this, _: &ClickEvent, window, cx| this.approve(&id, choice, window, cx))
        };
        let (deny, run) = (click(ApprovalChoice::Deny), click(ApprovalChoice::Once));
        let more: Vec<_> =
            [(ApprovalChoice::Session, t("approval.session")), (ApprovalChoice::Always, t("approval.always_menu"))]
                .into_iter()
                .filter(|(choice, _)| has(*choice))
                .collect();
        let (this, prompt_id, pattern) = (cx.entity().downgrade(), id.to_owned(), description.to_owned());
        v_flex()
            .gap_3()
            .child(
                h_flex()
                    .gap_2()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(icon(IconName::ShieldAlert, 17.).text_color(tk.warn))
                    .child(t("approval.title")),
            )
            .when(!command.is_empty(), |d| {
                d.child(
                    div()
                        .id("approval-command")
                        .max_h(rems(14.))
                        .overflow_y_scroll()
                        .p_3()
                        .rounded(px(6.))
                        .bg(tk.fill)
                        .font_family(FONT_MONO)
                        .text_size(rems(0.78))
                        .line_height(relative(1.6))
                        .child(command.to_owned()),
                )
            })
            .when(!description.is_empty(), |d| {
                d.child(div().text_size(rems(0.8)).text_color(tk.text_soft).child(description.to_owned()))
            })
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .when(has(ApprovalChoice::Deny), |d| {
                        d.child(quiet_button("deny", cx).label(t("approval.reject")).disabled(sending).on_click(deny))
                    })
                    .when(!more.is_empty(), |d| {
                        d.child(
                            quiet_button("approve-more", cx)
                                .outline()
                                .label(t("approval.always_menu"))
                                .dropdown_caret(true)
                                .disabled(sending)
                                .dropdown_menu(move |menu, _, _| {
                                    more.iter().fold(menu, |menu, (choice, label)| {
                                        let (this, id, choice) = (this.clone(), prompt_id.clone(), *choice);
                                        let pattern = pattern.clone();
                                        menu.item(PopupMenuItem::new(*label).on_click(move |_, window, cx| {
                                            let (this, id) = (this.clone(), id.clone());
                                            let send = move |window: &mut Window, cx: &mut App| {
                                                let _ =
                                                    this.update(cx, |this, cx| this.approve(&id, choice, window, cx));
                                            };
                                            if choice == ApprovalChoice::Always {
                                                let text = ta("approval.always_desc", &pattern);
                                                let title = t("approval.always_title");
                                                crate::dialogs::confirm(
                                                    title,
                                                    text,
                                                    t("approval.always"),
                                                    false,
                                                    window,
                                                    cx,
                                                    send,
                                                );
                                            } else {
                                                send(window, cx);
                                            }
                                        }))
                                    })
                                }),
                        )
                    })
                    .when(has(ApprovalChoice::Once), |d| {
                        d.child(main_button("approve", t("approval.run"), false).disabled(sending).on_click(run))
                    }),
            )
    }

    fn approve(&mut self, id: &str, choice: ApprovalChoice, window: &mut Window, cx: &mut Context<Self>) {
        let Some((key, prompt)) = self.start_answer(id, cx) else { return };
        let (client, id) = (self.server.read(cx).client.clone(), id.to_owned());
        cx.spawn_in(window, async move |this, cx| {
            let result = client.answer_approval(&key, &prompt, choice).await;
            let _ = this.update_in(cx, |this, window, cx| this.answered(&id, result.map(drop), window, cx));
        })
        .detach();
    }

    fn start_answer(&mut self, id: &str, cx: &mut Context<Self>) -> Option<(SessionKey, Prompt)> {
        let prompt = self.transcript.prompts().iter().find(|p| p.id == id)?.clone();
        let ui = self.prompt_ui.get_mut(id).filter(|ui| !ui.sending)?;
        ui.sending = true;
        cx.notify();
        Some((self.key.clone()?, prompt))
    }

    /// The card goes away with the server's own event. After an error it can be answered again.
    fn answered(
        &mut self,
        id: &str,
        result: Result<(), hermes_client::error::Error>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Err(error) = result {
            if let Some(ui) = self.prompt_ui.get_mut(id) {
                ui.sending = false;
            }
            if error.reason() == "stale_generation" {
                self.load(window, cx);
            } else {
                toast(&error, t("approval.send_failed"), window, cx);
            }
        }
        cx.notify();
    }

    fn render_questions(
        &self,
        id: &str,
        questions: &[Question],
        tk: &Tokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let Some(ui) = self.prompt_ui.get(id) else { return v_flex() };
        let answered = (0..questions.len()).filter(|n| !self.answer_of(id, *n, cx).is_empty()).count();
        let head = if questions.len() == 1 {
            t("clarify.one").to_owned()
        } else {
            tab("clarify.progress", answered, questions.len())
        };
        let (skip, send) = (id.to_owned(), id.to_owned());
        v_flex()
            .gap_4()
            .child(
                h_flex()
                    .gap_2()
                    .text_size(rems(0.75))
                    .text_color(tk.text_soft2)
                    .child(icon(IconName::MessageCircleQuestionMark, 15.).text_color(tk.accent_text))
                    .child(head),
            )
            .child(v_flex().id("questions").gap_4().max_h(rems(24.)).overflow_y_scroll().children(
                questions.iter().enumerate().map(|(n, question)| {
                    let hint = if question.multiple { t("clarify.multi") } else { t("clarify.single") };
                    v_flex()
                        .gap_1p5()
                        .child(
                            h_flex()
                                .items_start()
                                .justify_between()
                                .gap_3()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .child(question.text.clone()),
                                )
                                .when(!question.choices.is_empty(), |d| {
                                    d.child(
                                        div().flex_none().text_size(rems(0.7)).text_color(tk.text_faint).child(hint),
                                    )
                                }),
                        )
                        .children(question.choices.iter().enumerate().map(|(c, choice)| {
                            let on = ui.chosen[n].contains(choice);
                            let (label, note) = match choice.strip_suffix(" (Recommended)") {
                                Some(label) => (label, Some("Recommended")),
                                None => (choice.as_str(), None),
                            };
                            let (id, choice, multiple) = (id.to_owned(), choice.clone(), question.multiple);
                            h_flex()
                                .id(("choice", n * 100 + c))
                                .min_h(px(32.))
                                .px_2()
                                .py_1()
                                .gap_2()
                                .rounded(px(5.))
                                .border_1()
                                .border_color(if on { tk.row_selected_line } else { transparent_black() })
                                .when(on, |d| d.bg(tk.row_selected))
                                .hover(|d| d.bg(tk.fill_strong))
                                .cursor_pointer()
                                .child(
                                    div()
                                        .flex_none()
                                        .size(px(18.))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .rounded(px(4.))
                                        .bg(if on { tk.accent } else { tk.fill_strong })
                                        .text_color(if on { white() } else { tk.text_soft2 })
                                        .text_size(rems(0.65))
                                        .child(char::from(b'A' + (c % 26) as u8).to_string()),
                                )
                                .child(div().min_w_0().child(label.to_owned()))
                                .children(note.map(|n| div().text_size(rems(0.75)).text_color(tk.text_faint).child(n)))
                                .on_click(cx.listener(move |this, _, _, cx| this.choose(&id, n, &choice, multiple, cx)))
                        }))
                        .child(Input::new(&ui.fields[n]).small().disabled(ui.sending))
                }),
            ))
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        quiet_button("skip", cx)
                            .label(t("clarify.skip"))
                            .disabled(ui.sending)
                            .on_click(cx.listener(move |this, _, window, cx| this.skip(&skip, window, cx))),
                    )
                    .child(
                        main_button("confirm-answers", t("clarify.confirm"), false)
                            .disabled(ui.sending || answered == 0)
                            .on_click(cx.listener(move |this, _, window, cx| this.answer(&send, window, cx))),
                    ),
            )
    }

    fn choose(&mut self, id: &str, question: usize, choice: &str, multiple: bool, cx: &mut Context<Self>) {
        if let Some(ui) = self.prompt_ui.get_mut(id).filter(|ui| !ui.sending) {
            let chosen = &mut ui.chosen[question];
            if let Some(at) = chosen.iter().position(|c| c == choice) {
                chosen.remove(at);
            } else {
                if !multiple {
                    chosen.clear();
                }
                chosen.push(choice.to_owned());
            }
            cx.notify();
        }
    }

    /// Typed text wins over a single choice and joins several choices.
    fn answer_of(&self, id: &str, question: usize, cx: &App) -> Vec<String> {
        let Some(ui) = self.prompt_ui.get(id) else { return Vec::new() };
        let typed = ui.fields[question].read(cx).value();
        let prompt = self.transcript.prompts().iter().find(|p| p.id == id);
        if prompt.is_some_and(|p| matches!(p.kind, PromptKind::Secret { .. })) {
            // A password may begin or end with a space.
            return if typed.is_empty() { Vec::new() } else { vec![typed.to_string()] };
        }
        let typed = typed.trim().to_owned();
        let multiple = self.transcript.prompts().iter().any(|p| {
            p.id == id && matches!(&p.kind, PromptKind::Clarify { questions } if questions.get(question).is_some_and(|q| q.multiple))
        });
        let mut answer = if multiple || typed.is_empty() { ui.chosen[question].clone() } else { Vec::new() };
        if !typed.is_empty() {
            answer.push(typed);
        }
        answer
    }

    fn answer(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(prompt) = self.transcript.prompts().iter().find(|p| p.id == id) else { return };
        let secret = matches!(prompt.kind, PromptKind::Secret { .. });
        let count = self.prompt_ui.get(id).map_or(0, |ui| ui.fields.len());
        let answers: Vec<_> = (0..count).map(|n| self.answer_of(id, n, cx)).collect();
        if answers.iter().all(Vec::is_empty) {
            return;
        }
        let Some((key, prompt)) = self.start_answer(id, cx) else { return };
        let (client, id) = (self.server.read(cx).client.clone(), id.to_owned());
        cx.spawn_in(window, async move |this, cx| {
            let result = if secret {
                let value = answers.into_iter().flatten().next().unwrap_or_default();
                client.answer_secret(&prompt, &value).await.map(drop)
            } else {
                client.answer_clarify(&key, &prompt, answers).await.map(drop)
            };
            let _ = this.update_in(cx, |this, window, cx| this.answered(&id, result, window, cx));
        })
        .detach();
    }

    fn skip(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some((key, prompt)) = self.start_answer(id, cx) else { return };
        let (client, id) = (self.server.read(cx).client.clone(), id.to_owned());
        cx.spawn_in(window, async move |this, cx| {
            let result = match prompt.kind {
                PromptKind::Secret { .. } => client.answer_secret(&prompt, "").await.map(drop),
                _ => client.cancel_clarify(&key, &prompt).await.map(drop),
            };
            let _ = this.update_in(cx, |this, window, cx| this.answered(&id, result, window, cx));
        })
        .detach();
    }

    fn render_secret(
        &self,
        id: &str,
        title: &str,
        detail: &str,
        tk: &Tokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let Some(ui) = self.prompt_ui.get(id) else { return v_flex() };
        let (skip, send) = (id.to_owned(), id.to_owned());
        let empty = ui.fields[0].read(cx).value().is_empty();
        let sudo = self.transcript.prompts().iter().any(|p| p.id == id && p.raw["method"] == "sudo");
        let head = if sudo { t("secret.title").to_owned() } else { ta("secret.key", title) };
        v_flex()
            .gap_3()
            .child(
                h_flex()
                    .gap_2()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(icon(IconName::KeyRound, 17.).text_color(tk.warn))
                    .child(head),
            )
            .when(!detail.is_empty(), |d| {
                d.child(
                    div()
                        .text_size(rems(0.78))
                        .text_color(tk.text_soft)
                        .when(sudo, |d| d.font_family(FONT_MONO))
                        .child(detail.to_owned()),
                )
            })
            .child(Input::new(&ui.fields[0]).disabled(ui.sending))
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        quiet_button("skip-secret", cx)
                            .label(t("clarify.skip"))
                            .disabled(ui.sending)
                            .on_click(cx.listener(move |this, _, window, cx| this.skip(&skip, window, cx))),
                    )
                    .child(
                        main_button("send-secret", t("secret.send"), false)
                            .disabled(ui.sending || empty)
                            .on_click(cx.listener(move |this, _, window, cx| this.answer(&send, window, cx))),
                    ),
            )
    }
}
