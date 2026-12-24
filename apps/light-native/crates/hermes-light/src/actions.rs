//! Keyboard shortcuts.

use gpui_kit::{App, KeyBinding, actions};

actions!(
    hermes,
    [
        NewChat,
        ToggleSidebar,
        SearchChats,
        FocusComposer,
        OpenSettings,
        NextChat,
        PreviousChat,
        PickModel,
        Larger,
        Smaller,
        NormalSize
    ]
);

pub fn bind(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("ctrl-n", NewChat, None),
        KeyBinding::new("ctrl-b", ToggleSidebar, None),
        KeyBinding::new("ctrl-shift-f", SearchChats, None),
        KeyBinding::new("ctrl-k", SearchChats, None),
        KeyBinding::new("ctrl-l", FocusComposer, None),
        KeyBinding::new("ctrl-,", OpenSettings, None),
        KeyBinding::new("ctrl-tab", NextChat, None),
        KeyBinding::new("ctrl-shift-tab", PreviousChat, None),
        KeyBinding::new("ctrl-pagedown", NextChat, None),
        KeyBinding::new("ctrl-pageup", PreviousChat, None),
        KeyBinding::new("ctrl-shift-m", PickModel, None),
        KeyBinding::new("ctrl-=", Larger, None),
        KeyBinding::new("ctrl-+", Larger, None),
        KeyBinding::new("ctrl--", Smaller, None),
        KeyBinding::new("ctrl-0", NormalSize, None),
    ]);
}
