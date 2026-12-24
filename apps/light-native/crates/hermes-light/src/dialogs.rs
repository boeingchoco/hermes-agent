//! Small modal questions.

use crate::{
    i18n::t,
    theme::Tokens,
    ui::{self, quiet_button},
};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::{Sizable as _, WindowExt as _, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::cell::Cell;
use std::rc::Rc;

/// The one filled button of a dialog or card.
pub fn main_button(id: impl Into<ElementId>, label: impl Into<SharedString>, danger: bool) -> Button {
    let button = Button::new(id).label(label).small();
    if danger { button.danger() } else { button.primary() }
}

type Run = Rc<dyn Fn(&mut Window, &mut App)>;

fn footer(ok: SharedString, danger: bool, run: Run, cx: &App) -> impl IntoElement + use<> {
    h_flex()
        .w_full()
        .justify_end()
        .gap_2()
        .child(
            quiet_button("dialog-cancel", cx)
                .label(t("common.cancel"))
                .on_click(|_, window, cx| window.close_dialog(cx)),
        )
        .child(main_button("dialog-ok", ok, danger).on_click(move |_, window, cx| {
            window.close_dialog(cx);
            run(window, cx);
        }))
}

/// Asks before `run`. Enter confirms, Escape cancels.
pub fn confirm(
    title: impl Into<SharedString>,
    text: impl Into<SharedString>,
    ok: &'static str,
    danger: bool,
    window: &mut Window,
    cx: &mut App,
    run: impl Fn(&mut Window, &mut App) + 'static,
) {
    let (title, text, run) = (title.into(), text.into(), Rc::new(run) as Run);
    window.open_dialog(cx, move |dialog, _, cx| {
        let tk = Tokens::get(cx);
        let on_ok = run.clone();
        dialog
            .title(ui::heading(title.clone()))
            .w(px(440.))
            .child(
                div()
                    .id("dialog-text")
                    .max_h(rems(18.))
                    .overflow_y_scroll()
                    .text_size(rems(0.875))
                    .line_height(relative(1.55))
                    .text_color(tk.text_soft)
                    .child(text.clone()),
            )
            .on_ok(move |_, window, cx| {
                on_ok(window, cx);
                true
            })
            .footer(footer(ok.into(), danger, run.clone(), cx))
    });
}

/// Asks for a text. `lines`: a tall box where Enter makes a new line.
pub fn edit_text(
    title: &'static str,
    text: &'static str,
    value: &str,
    lines: bool,
    window: &mut Window,
    cx: &mut App,
    run: impl Fn(String, &mut Window, &mut App) + 'static,
) {
    let value = value.to_owned();
    let run = Rc::new(run);
    let first = Cell::new(true);
    if lines {
        let state = cx.new(|cx| TextareaState::new(window, cx).auto_grow(3, 14).default_value(value));
        let enter = run.clone();
        // Ctrl+Enter sends. The subscription ends with the text box.
        window
            .subscribe(&state, cx, move |state, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { secondary: true, .. } = event {
                    let text = state.read(cx).value().to_string();
                    if !text.trim().is_empty() {
                        window.close_dialog(cx);
                        enter(text, window, cx);
                    }
                }
            })
            .detach();
        window.open_dialog(cx, move |dialog, window, cx| {
            if first.replace(false) {
                state.update(cx, |state, cx| state.focus(window, cx));
            }
            let (input, run) = (state.clone(), run.clone());
            let send = Rc::new(move |window: &mut Window, cx: &mut App| {
                let text = input.read(cx).value().to_string();
                if !text.trim().is_empty() {
                    run(text, window, cx);
                }
            });
            frame(dialog, title, text, Textarea::new(&state).into_any_element(), px(560.), cx).footer(footer(
                t("composer.send").into(),
                false,
                send,
                cx,
            ))
        });
    } else {
        let state = cx.new(|cx| InputState::new(window, cx).default_value(value));
        window.open_dialog(cx, move |dialog, window, cx| {
            if first.replace(false) {
                state.update(cx, |state, cx| state.focus(window, cx));
            }
            let (input, run) = (state.clone(), run.clone());
            let save: Run = Rc::new(move |window, cx| {
                let text = input.read(cx).value().to_string();
                run(text, window, cx);
            });
            let on_ok = save.clone();
            frame(dialog, title, text, Input::new(&state).into_any_element(), px(440.), cx)
                .on_ok(move |_, window, cx| {
                    on_ok(window, cx);
                    true
                })
                .footer(footer(t("common.save").into(), false, save, cx))
        });
    }
}

/// A picture as large as the window allows.
pub fn picture(image: std::sync::Arc<RenderImage>, window: &mut Window, cx: &mut App) {
    window.open_dialog(cx, move |dialog, window, _| {
        let (size, view) = (image.size(0), window.viewport_size());
        let (width, height) = (size.width.0 as f32, size.height.0 as f32);
        let room = (f32::from(view.width) - 120., f32::from(view.height) - 160.);
        let scale = (room.0 / width.max(1.)).min(room.1 / height.max(1.)).min(1.);
        dialog.w(px(width * scale + 48.)).child(img(image.clone()).w(px(width * scale)).h(px(height * scale)))
    });
}

fn frame(
    dialog: gpui_kit::component::dialog::Dialog,
    title: &'static str,
    text: &'static str,
    field: AnyElement,
    width: Pixels,
    cx: &App,
) -> gpui_kit::component::dialog::Dialog {
    let tk = Tokens::get(cx);
    dialog.title(ui::heading(title)).w(width).child(
        div()
            .flex()
            .flex_col()
            .gap_3()
            .when(!text.is_empty(), |d| d.child(div().text_size(rems(0.8125)).text_color(tk.text_soft2).child(text)))
            .child(field),
    )
}
