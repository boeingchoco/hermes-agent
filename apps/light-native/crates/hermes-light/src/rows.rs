//! Drawing of single transcript rows. State lives in [`Chat`]; this file only reads it.

use crate::{
    chat::Chat,
    i18n::{t, ta},
    theme::{FONT_MONO, Tokens},
    ui::{self, icon, icon_button, quiet_button},
};
use gpui_kit::assets::IconName;
use gpui_kit::component::clipboard::Clipboard;
use gpui_kit::component::text::{TextView, TextViewStyle};
use gpui_kit::component::{Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use hermes_client::model::*;

/// Longest tool output drawn before "Show all".
const OUTPUT_PREVIEW: usize = 6_000;

impl Chat {
    pub(crate) fn render_row(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        self.on_row_visible(ix, window, cx);
        let Some(row) = self.transcript.rows().get(ix).cloned() else {
            return Empty.into_any_element();
        };
        // Waiting messages are listed above the message box.
        if matches!(&row.kind, RowKind::User(user) if user.delivery == Delivery::Queued) {
            return Empty.into_any_element();
        }
        let tk = Tokens::get(cx);
        let group = self.group_at(ix);
        let hidden = group.as_ref().is_some_and(|g| !g.open);
        let header = group.as_ref().filter(|g| g.start == ix).map(|g| self.render_group(g, &tk, cx));
        let body = if hidden { None } else { Some(self.render_body(ix, &row, &tk, window, cx)) };
        if header.is_none() && body.is_none() {
            return Empty.into_any_element();
        }
        div()
            .w_full()
            .flex()
            .justify_center()
            .child(
                v_flex()
                    .w_full()
                    .max_w(rems(58.))
                    .px_4()
                    .when(ix == 0, |d| d.pt_4())
                    .when(ix + 1 == self.transcript.rows().len(), |d| d.pb_6())
                    .children(header)
                    .children(body),
            )
            .into_any_element()
    }

    fn render_body(
        &mut self,
        ix: usize,
        row: &Row,
        tk: &Tokens,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match &row.kind {
            RowKind::User(user) => self.render_user(row, user, tk, window, cx),
            RowKind::Text { streaming, .. } => self.render_text(ix, row, *streaming, tk, cx),
            RowKind::Reasoning { text, streaming } => self.render_reasoning(row, text, *streaming, tk, cx),
            RowKind::Tool(tool) => self.render_tool(row, tool, tk, cx),
            RowKind::Notice { title, body } => self.render_notice(row, title, body.as_deref(), tk, cx),
            RowKind::Error(error) => self.render_error(ix, error, tk, cx),
            RowKind::Stopped => h_flex()
                .py_2()
                .gap_2()
                .text_size(rems(0.75))
                .text_color(tk.text_soft2)
                .child(icon(IconName::CircleStop, 14.))
                .child(t("thread.stopped"))
                .into_any_element(),
        }
    }

    fn render_user(
        &mut self,
        row: &Row,
        user: &UserRow,
        tk: &Tokens,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (note, failed) = match &user.delivery {
            Delivery::Sent | Delivery::Sending | Delivery::Queued => (None, false),
            Delivery::Failed(reason) => (Some(format!("{}: {reason}", t("thread.send_failed"))), true),
        };
        let group: SharedString = format!("user-{}", row.id.0).into();
        let text = user.text.clone();
        let editable = self.transcript.stored_id(row.id).filter(|_| !user.steer && !self.read_only);
        let (submission, taken) = (user.submission_id.clone(), user.submission_id.clone());
        let whole = user.clone();
        v_flex()
            .group(group.clone())
            .w_full()
            .items_end()
            .pt_4()
            .gap_0p5()
            .when(!user.attachments.is_empty(), |d| {
                d.child(
                    h_flex().flex_wrap().justify_end().gap_2().max_w(relative(0.7)).children(
                        user.attachments
                            .iter()
                            .enumerate()
                            .map(|(n, a)| self.render_attachment(row.id, n, a, tk, window, cx)),
                    ),
                )
            })
            .when(!text.is_empty(), |d| {
                d.child(
                    div()
                        .max_w(relative(0.75))
                        .px(px(12.))
                        .py(px(7.))
                        .rounded(px(8.))
                        .bg(tk.fill_strong)
                        .when(user.delivery != Delivery::Sent, |d| d.opacity(0.7))
                        .text_size(rems(0.875))
                        .line_height(relative(1.6))
                        .child(TextView::new(&self.plain_text(row.id, &text, cx)).selectable(true)),
                )
            })
            .child(
                h_flex()
                    .h(px(24.))
                    .gap_1()
                    .text_size(rems(0.7))
                    .text_color(if failed { tk.bad } else { tk.text_soft2 })
                    .children(note)
                    .when(failed, |d| {
                        d.child(quiet_button(("resend", row.id.0), cx).label(t("common.retry")).xsmall().on_click(
                            cx.listener(move |this, _, window, cx| {
                                if let Some(id) = &submission {
                                    this.resend(id, window, cx);
                                }
                            }),
                        ))
                        .child(
                            quiet_button(("take-back", row.id.0), cx).label(t("thread.take_back")).xsmall().on_click(
                                cx.listener(move |this, _, window, cx| {
                                    if let Some(id) = &taken {
                                        this.take_back(id, window, cx);
                                    }
                                }),
                            ),
                        )
                    })
                    .child(
                        h_flex()
                            .invisible()
                            .group_hover(group, |d| d.visible())
                            .child(self.copy_button(("copy-user", row.id.0), text.clone(), cx))
                            .when_some(editable, |d, stored| {
                                d.child(
                                    icon_button(("edit", row.id.0), IconName::Pencil, t("thread.edit"), cx)
                                        .xsmall()
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.edit_message(stored, whole.clone(), window, cx)
                                        })),
                                )
                            }),
                    ),
            )
            .into_any_element()
    }

    fn render_attachment(
        &mut self,
        row: RowId,
        n: usize,
        chip: &AttachmentChip,
        tk: &Tokens,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if chip.image
            && let Some(image) = self.image(&chip.reference, window, cx)
        {
            let size = image.size(0);
            let (width, height) = (size.width.0 as f32, size.height.0 as f32);
            let scale = (320. / width.max(1.)).min(260. / height.max(1.)).min(1.);
            let full = image.clone();
            return img(image)
                .id(("image", row.0 * 64 + n as u64))
                .w(px(width * scale))
                .h(px(height * scale))
                .rounded(px(8.))
                .cursor_pointer()
                .on_click(move |_, window, cx| crate::dialogs::picture(full.clone(), window, cx))
                .into_any_element();
        }
        h_flex()
            .gap_2()
            .px_2()
            .h(px(28.))
            .rounded(px(6.))
            .bg(tk.fill_strong)
            .text_size(rems(0.75))
            .child(icon(if chip.image { IconName::Image } else { IconName::FileText }, 14.).text_color(tk.text_soft2))
            .child(div().max_w(rems(16.)).truncate().child(chip.name.clone()))
            .into_any_element()
    }

    fn render_text(
        &mut self,
        ix: usize,
        row: &Row,
        streaming: bool,
        tk: &Tokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let RowKind::Text { markdown, .. } = &row.kind else { return Empty.into_any_element() };
        let state = self.markdown_state(row.id, markdown, cx);
        let last = self.is_last_of_turn(ix) && !streaming;
        let branch = self.transcript.stored_id(row.id).filter(|_| last && !self.read_only);
        let group: SharedString = format!("text-{}", row.id.0).into();
        let after = &self.transcript.rows()[ix + 1..];
        let latest = after.iter().all(|r| matches!(r.kind, RowKind::Notice { .. } | RowKind::Stopped));
        let code_color = *tk;
        v_flex()
            .group(group.clone())
            .w_full()
            .py_1p5()
            .text_size(rems(0.9375))
            .line_height(relative(1.65))
            .child(TextView::new(&state).selectable(true).style(text_style(tk)).code_block_actions(
                move |block, _, cx| {
                    let code = block.code();
                    icon_button("copy-code", IconName::Copy, t("thread.copy_code"), cx)
                        .xsmall()
                        .icon(icon(IconName::Copy, 14.).text_color(code_color.text_soft2))
                        .on_click(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(code.to_string())))
                },
            ))
            .when(last, |d| {
                d.child(
                    h_flex()
                        .h(px(28.))
                        .mt_1()
                        .gap_1()
                        .when(!latest, |d| d.invisible().group_hover(group, |d| d.visible()))
                        .child(self.copy_button(("copy", row.id.0), self.answer_text(ix), cx))
                        .when_some(branch, |d, stored| {
                            d.child(
                                icon_button(("branch", row.id.0), IconName::GitBranch, t("thread.branch"), cx)
                                    .xsmall()
                                    .on_click(
                                        cx.listener(move |this, _, window, cx| this.branch(Some(stored), window, cx)),
                                    ),
                            )
                        })
                        .when(latest && !self.read_only, |d| {
                            d.child(
                                icon_button(("again", row.id.0), IconName::RefreshCw, t("thread.refresh"), cx)
                                    .xsmall()
                                    .on_click(cx.listener(|this, _, window, cx| this.regenerate(window, cx))),
                            )
                        })
                        .when_some(row.at, |d, at| {
                            d.child(
                                div()
                                    .pl_1()
                                    .text_size(rems(0.7))
                                    .text_color(tk.text_faint)
                                    .child(crate::time::clock(at)),
                            )
                        }),
                )
            })
            .into_any_element()
    }

    fn render_reasoning(
        &mut self,
        row: &Row,
        text: &str,
        streaming: bool,
        tk: &Tokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let open = self.open_rows.contains(&row.id);
        let first = text.lines().find(|l| !l.trim().is_empty()).unwrap_or_default().trim().trim_matches('*').to_owned();
        let id = row.id;
        v_flex()
            .w_full()
            .py(px(3.))
            .child(
                h_flex()
                    .id(("think", id.0))
                    .gap_2()
                    .cursor_pointer()
                    .text_size(rems(0.8))
                    .text_color(tk.text_soft2)
                    .child(if streaming {
                        ui::Spinner::new(14.).into_any_element()
                    } else {
                        icon(IconName::Lightbulb, 14.).into_any_element()
                    })
                    .child(div().flex_none().child(if streaming { t("thread.thinking") } else { t("thread.thought") }))
                    .when(!open, |d| d.child(div().flex_1().min_w_0().truncate().opacity(0.75).child(first)))
                    .child(icon(if open { IconName::ChevronDown } else { IconName::ChevronRight }, 13.).opacity(0.6))
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle(id, cx))),
            )
            .when(open, |d| {
                let state = self.markdown_state(id, text, cx);
                d.child(
                    div()
                        .mt_1()
                        .ml(px(6.))
                        .pl_4()
                        .border_l_1()
                        .border_color(tk.line_menu)
                        .text_size(rems(0.8125))
                        .line_height(relative(1.6))
                        .text_color(tk.text_soft2)
                        .child(TextView::new(&state).selectable(true).style(text_style(tk))),
                )
            })
            .into_any_element()
    }

    fn render_tool(&mut self, row: &Row, tool: &ToolRow, tk: &Tokens, cx: &mut Context<Self>) -> AnyElement {
        let open = self.open_rows.contains(&row.id);
        let id = row.id;
        let running = tool.status == ToolStatus::Running;
        let mark = match tool.status {
            ToolStatus::Running => ui::Spinner::new(14.).into_any_element(),
            ToolStatus::Error => icon(tool_icon(&tool.name), 14.).text_color(tk.bad).into_any_element(),
            ToolStatus::Warning => icon(tool_icon(&tool.name), 14.).text_color(tk.warn).into_any_element(),
            _ => icon(tool_icon(&tool.name), 14.).into_any_element(),
        };
        let elapsed = if running {
            self.tool_started.get(&id).map(|at| at.elapsed().as_secs_f64()).filter(|s| *s >= 1.)
        } else {
            tool.duration_s.filter(|s| *s >= 1.)
        };
        v_flex()
            .w_full()
            .py(px(3.))
            .child(
                h_flex()
                    .id(("tool", id.0))
                    .gap_2()
                    .cursor_pointer()
                    .text_size(rems(0.8))
                    .text_color(tk.text_soft2)
                    .child(mark)
                    .child(div().flex_none().font_weight(FontWeight::MEDIUM).child(tool_label(&tool.name)))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .opacity(0.8)
                            .when(matches!(tool.name.as_str(), "terminal" | "execute_code"), |d| {
                                d.font_family(FONT_MONO).text_size(rems(0.72))
                            })
                            .child(tool.summary.clone()),
                    )
                    .when_some(elapsed, |d, s| d.child(div().flex_none().text_size(rems(0.68)).child(ui::duration(s))))
                    .child(
                        icon(if open { IconName::ChevronDown } else { IconName::ChevronRight }, 13.)
                            .flex_none()
                            .opacity(0.6),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle(id, cx))),
            )
            .when(open, |d| d.child(self.render_tool_detail(row, tool, tk, cx)))
            .into_any_element()
    }

    fn render_tool_detail(&mut self, row: &Row, tool: &ToolRow, tk: &Tokens, cx: &mut Context<Self>) -> AnyElement {
        let id = row.id;
        let card = v_flex()
            .mt_2()
            .mb_2()
            .w_full()
            .rounded(px(10.))
            .border_1()
            .border_color(tk.line)
            .bg(tk.tool_card)
            .overflow_hidden()
            .text_size(rems(0.8));
        let technical = crate::prefs::Env::get(cx).prefs.technical_tools;
        let (command, body, copy) = match &tool.detail {
            ToolDetail::None => (None, String::new(), String::new()),
            ToolDetail::Terminal { command, output, .. } => (Some(command.clone()), output.clone(), output.clone()),
            ToolDetail::Todos(todos) => {
                return card.p_3().child(render_todos(todos, tk)).into_any_element();
            }
            ToolDetail::Diff(diff) => {
                return card.child(self.output_box(id, diff, true, tool, tk, cx)).into_any_element();
            }
            ToolDetail::Code { text, .. } | ToolDetail::Text(text) => (None, text.clone(), text.clone()),
        };
        let exit = match &tool.detail {
            ToolDetail::Terminal { exit_code: Some(code), .. } if *code != 0 => Some(*code),
            _ => None,
        };
        card.when_some(command, |d, command| {
            d.child(
                h_flex()
                    .items_start()
                    .gap_2()
                    .p_3()
                    .font_family(FONT_MONO)
                    .text_size(rems(0.72))
                    .child(div().flex_none().text_color(tk.accent_text).child("$"))
                    .child(div().flex_1().min_w_0().child(command))
                    .when_some(exit, |d, code| {
                        d.child(
                            div()
                                .flex_none()
                                .px_1p5()
                                .rounded(px(3.))
                                .bg(tk.fill_strong)
                                .text_color(tk.warn)
                                .child(ta("tool.exit", code)),
                        )
                    })
                    .child(self.copy_button(("copy-tool", id.0), copy.clone(), cx)),
            )
        })
        .when(technical && !tool.args.is_null(), |d| {
            let args = serde_json::to_string_pretty(&tool.args).unwrap_or_default();
            d.child(
                div()
                    .px_3()
                    .py_2()
                    .border_t_1()
                    .border_color(tk.line)
                    .font_family(FONT_MONO)
                    .text_size(rems(0.7))
                    .text_color(tk.text_soft2)
                    .child(clip(&args, OUTPUT_PREVIEW).to_owned()),
            )
        })
        .child(self.output_box(id, &body, false, tool, tk, cx))
        .into_any_element()
    }

    fn output_box(
        &mut self,
        id: RowId,
        text: &str,
        diff: bool,
        tool: &ToolRow,
        tk: &Tokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let all = self.full_rows.contains(&id);
        let shown = if all { text } else { clip(text, OUTPUT_PREVIEW) };
        let cut = shown.len() < text.len() || (tool.truncated_row.is_some() && !all);
        let mut styled =
            StyledText::new(if shown.trim().is_empty() { t("tool.empty").to_owned() } else { shown.to_owned() });
        if diff {
            styled = styled.with_highlights(diff_colors(shown, tk));
        }
        v_flex()
            .border_t_1()
            .border_color(tk.line)
            .child(
                div()
                    .id(("output", id.0))
                    .max_h(rems(22.))
                    .overflow_scroll()
                    .px_3()
                    .py_2()
                    .font_family(FONT_MONO)
                    .text_size(rems(0.7))
                    .line_height(relative(1.6))
                    .text_color(tk.text_soft)
                    .whitespace_nowrap()
                    .child(styled),
            )
            .when(cut, |d| {
                d.child(
                    h_flex().px_2().pb_2().child(
                        quiet_button(("all", id.0), cx)
                            .label(t("tool.show_all"))
                            .xsmall()
                            .on_click(cx.listener(move |this, _, window, cx| this.show_all(id, window, cx))),
                    ),
                )
            })
            .into_any_element()
    }

    fn render_notice(
        &mut self,
        row: &Row,
        title: &str,
        body: Option<&str>,
        tk: &Tokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let open = self.open_rows.contains(&row.id);
        let id = row.id;
        v_flex()
            .w_full()
            .items_center()
            .py_2()
            .gap_2()
            .text_size(rems(0.75))
            .text_color(tk.text_soft2)
            .child(
                h_flex()
                    .id(("notice", id.0))
                    .gap_1p5()
                    .max_w_full()
                    .child(div().min_w_0().truncate().child(title.to_owned()))
                    .when(body.is_some(), |d| {
                        d.cursor_pointer()
                            .child(icon(if open { IconName::ChevronDown } else { IconName::ChevronRight }, 12.))
                            .on_click(cx.listener(move |this, _, _, cx| this.toggle(id, cx)))
                    }),
            )
            .when_some(body.filter(|_| open), |d, body| {
                d.child(
                    div().w_full().p_3().rounded(px(8.)).bg(tk.fill).text_color(tk.text_soft).child(body.to_owned()),
                )
            })
            .into_any_element()
    }

    fn render_error(&mut self, ix: usize, error: &ErrorRow, tk: &Tokens, cx: &mut Context<Self>) -> AnyElement {
        let source =
            [error.provider.as_deref(), error.model.as_deref()].into_iter().flatten().collect::<Vec<_>>().join(" · ");
        v_flex()
            .my_2()
            .p_4()
            .gap_2()
            .rounded(px(8.))
            .border_1()
            .border_color(tk.error_line)
            .bg(tk.error_fill)
            .child(
                h_flex()
                    .gap_2()
                    .font_weight(FontWeight::BOLD)
                    .text_size(rems(0.875))
                    .child(icon(IconName::CircleAlert, 18.).text_color(tk.bad))
                    .child(t("err.generic")),
            )
            .child(div().text_size(rems(0.875)).line_height(relative(1.5)).child(error.message.clone()))
            .child(
                h_flex()
                    .justify_between()
                    .child(div().text_size(rems(0.72)).text_color(tk.text_soft2).child(source))
                    .when(ix + 1 == self.transcript.rows().len() && !self.read_only, |d| {
                        d.child(
                            quiet_button("retry-turn", cx)
                                .outline()
                                .label(t("err.send_again"))
                                .on_click(cx.listener(|this, _, window, cx| this.regenerate(window, cx))),
                        )
                    }),
            )
            .into_any_element()
    }

    fn render_group(&self, group: &Group, tk: &Tokens, cx: &mut Context<Self>) -> AnyElement {
        let start = group.key;
        let mut label = match group.tools {
            0 => ta("tools.steps", group.len),
            1 => t("tools.used_one").to_owned(),
            n => ta("tools.used", n),
        };
        if group.failed > 0 {
            label.push_str(&format!(" · {}", ta("tools.failed", group.failed)));
        }
        if group.seconds >= 1. {
            label.push_str(&format!(" · {}", ui::duration(group.seconds)));
        }
        h_flex()
            .id(("group", start.0))
            .py(px(3.))
            .gap_2()
            .cursor_pointer()
            .text_size(rems(0.8))
            .text_color(tk.text_soft2)
            .child(icon(IconName::Wrench, 14.))
            .child(label)
            .child(icon(if group.open { IconName::ChevronDown } else { IconName::ChevronRight }, 13.).opacity(0.6))
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_group(start, cx)))
            .into_any_element()
    }

    pub(crate) fn copy_button(&self, id: impl Into<ElementId>, text: String, _: &App) -> Clipboard {
        Clipboard::new(id).value(text).tooltip(t("thread.copy"))
    }
}

/// A run of tool and reasoning rows that can be folded into one line.
pub struct Group {
    pub start: usize,
    pub len: usize,
    pub key: RowId,
    pub open: bool,
    pub tools: usize,
    pub failed: usize,
    pub seconds: f64,
}

pub fn text_style(tk: &Tokens) -> TextViewStyle {
    TextViewStyle::default()
        .paragraph_gap(rems(0.7))
        .heading_font_size(|level, base| match level {
            1 => base * 1.3,
            2 => base * 1.15,
            _ => base * 1.05,
        })
        .code_block(
            StyleRefinement::default()
                .bg(tk.fill)
                .border_color(tk.line)
                .rounded(px(8.))
                .p(px(12.))
                .text_size(rems(0.78)),
        )
        .inline_code(HighlightStyle {
            background_color: Some(tk.fill_strong),
            color: Some(tk.code_text),
            ..Default::default()
        })
        .table_cell(StyleRefinement::default().px(px(10.)).py(px(7.)).text_size(rems(0.85)))
}

fn render_todos(todos: &[Todo], tk: &Tokens) -> impl IntoElement + use<> {
    let tk = *tk;
    v_flex().gap_1p5().children(todos.iter().map(move |todo| {
        let (name, color) = match todo.status.as_str() {
            "completed" => (IconName::CircleCheck, tk.ok),
            "in_progress" => (IconName::LoaderCircle, tk.accent_text),
            "cancelled" => (IconName::CircleX, tk.text_faint),
            _ => (IconName::Circle, tk.text_faint),
        };
        h_flex().items_start().gap_2().child(icon(name, 14.).mt(px(2.)).flex_none().text_color(color)).child(
            div()
                .flex_1()
                .min_w_0()
                .when(matches!(todo.status.as_str(), "completed" | "cancelled"), |d| d.text_color(tk.text_soft2))
                .child(todo.content.clone()),
        )
    }))
}

fn diff_colors(text: &str, tk: &Tokens) -> Vec<(std::ops::Range<usize>, HighlightStyle)> {
    let mut at = 0;
    let mut out = Vec::new();
    for line in text.split_inclusive('\n') {
        let color = match line.as_bytes() {
            [b'+', b'+', b'+', ..] | [b'-', b'-', b'-', ..] => Some(tk.text_faint),
            [b'@', b'@', ..] => Some(tk.accent_text),
            [b'+', ..] => Some(tk.ok),
            [b'-', ..] => Some(tk.bad),
            _ => None,
        };
        if let Some(color) = color {
            out.push((at..at + line.len(), HighlightStyle { color: Some(color), ..Default::default() }));
        }
        at += line.len();
    }
    out
}

/// At most `max` bytes, cut at a line end when one is near.
fn clip(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].rfind('\n').filter(|nl| *nl > end / 2).map_or(&text[..end], |nl| &text[..nl])
}

fn tool_icon(name: &str) -> IconName {
    match name {
        "terminal" | "process" | "execute_code" => IconName::Terminal,
        "read_file" | "write_file" | "patch" => IconName::FileText,
        "search_files" | "session_search" => IconName::Search,
        "todo_list" | "todo" => IconName::ListTodo,
        "clarify" => IconName::MessageCircleQuestionMark,
        "delegate_task" => IconName::Bot,
        "cronjob" => IconName::CalendarClock,
        n if n.starts_with("web") || n.starts_with("browser") => IconName::Globe,
        n if n.contains("image") || n.contains("vision") => IconName::Image,
        _ => IconName::Wrench,
    }
}

fn tool_label(name: &str) -> SharedString {
    let korean = crate::i18n::korean();
    let pair = match name {
        "terminal" => ("Ran", "실행"),
        "execute_code" => ("Ran code", "코드 실행"),
        "process" => ("Process", "프로세스"),
        "read_file" => ("Read", "파일 읽기"),
        "write_file" => ("Wrote", "파일 쓰기"),
        "patch" => ("Edited", "파일 수정"),
        "search_files" => ("Searched files", "파일 검색"),
        "web_search" => ("Searched the web", "웹 검색"),
        "web_extract" => ("Read page", "웹 페이지 읽기"),
        "todo_list" | "todo" => ("Updated tasks", "할 일 정리"),
        "clarify" => ("Asked", "질문"),
        "delegate_task" => ("Delegated", "작업 위임"),
        "memory" => ("Memory", "메모리"),
        "session_search" => ("Searched chats", "대화 검색"),
        "skill_view" | "skills_list" | "skill_manage" => ("Skill", "스킬"),
        "cronjob" => ("Schedule", "예약 작업"),
        _ => return name.replace('_', " ").into(),
    };
    if korean { pair.1.into() } else { pair.0.into() }
}

#[cfg(test)]
mod tests {
    use super::*;
    // GPUI has a `test` of its own.
    use std::prelude::v1::test;

    #[test]
    fn clip_keeps_characters_whole() {
        assert_eq!(clip("가나다", 4), "가");
        assert_eq!(clip("one\ntwo\nthree", 9), "one\ntwo");
        assert_eq!(clip("short", 9), "short");
    }
}
