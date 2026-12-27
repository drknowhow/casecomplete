//! Everything outside the app that the main loop reads or changes: the clock, the focused
//! field, the keys it sends, what it draws, the tray and the language model. The app runs on
//! [`Windows`]; its tests run the same loop on a desktop of their own (`scenes`).

use std::time::{Duration, Instant};

use anyhow::Result;
use cc_context::{FocusInfo, Rect};
use cc_engine::{Answer, Engine};
use cc_hook::Turn;
use cc_inject::Put;
use cc_overlay::{GhostStyle, Overlay, Painted};
use cc_tray::{Tray, TrayEvent, TrayState};
use cc_ui::UiServer;
use tokio_util::sync::CancellationToken;

/// How text goes into a field.
#[derive(Debug, Clone, Copy)]
pub enum How {
    /// Real key presses.
    Keys,
    Unicode,
    /// Through the clipboard.
    Paste,
}

/// Asked before keys go in; they stop when it returns none. The turn lasts until they are in.
pub type GoOn<'a, 't> = &'a dyn Fn() -> Option<Turn<'t>>;

pub trait Desk {
    fn now(&self) -> Instant;
    /// The clock of the hook thread (`cc_hook::now_ms`).
    fn hook_ms(&self) -> u64;
    fn sleep(&self, time: Duration);

    fn focus_info(&self) -> Option<FocusInfo>;
    fn window_title(&self) -> String;
    fn foreground(&self) -> isize;
    fn focused_control(&self) -> isize;
    fn text_before_caret(&self, max_chars: usize) -> Option<String>;
    fn text_after_caret(&self, max_chars: usize) -> Option<String>;
    fn caret_rect(&self) -> Option<Rect>;
    fn font_at_caret(&self) -> Option<(String, f32)>;

    fn shortcut_modifier_held(&self) -> bool;
    fn alt_or_win_held(&self) -> bool;
    /// Deletes `delete` characters and types `text`, at once unless it is long. None when it is
    /// in, else after how many Backspaces it was stopped.
    fn retype<'t>(&self, delete: usize, text: &str, go_on: GoOn<'_, 't>) -> Result<Option<usize>>;
    /// Puts `text` in at the caret of `control`, in one go and without keys. That overtakes keys
    /// which have not arrived yet. None for a control that takes only keys.
    fn put<'t>(&self, control: isize, text: &str, go_on: GoOn<'_, 't>) -> Option<Put>;
    /// Returns how many Backspaces went in.
    fn backspace<'t>(&self, n: usize, gap: Duration, go_on: GoOn<'_, 't>) -> Result<usize>;
    /// False when it was stopped.
    fn type_text<'t>(&self, text: &str, how: How, gap: Duration, go_on: GoOn<'_, 't>) -> Result<bool>;

    /// Returns its number for `painted`.
    fn show_ghost(&self, text: &str, x: i32, y: i32, style: &GhostStyle) -> u64;
    /// Which ghost is on the screen. It gets there a moment after `show_ghost`.
    fn painted(&self) -> Painted;
    fn show_underline(&self, at: Rect, fade_ms: u32);
    fn hide_overlay(&self);

    fn set_status(&self, line: &str);
    fn set_tray(&self, state: &TrayState);
    fn tray_event(&self) -> Option<TrayEvent>;
    fn open_dashboard(&self, view: &str);
    fn toggle_flyout(&self);
    fn close_flyout(&self);

    fn load_model(&self, id: &str);
    fn complete(&self, gen: u64, prompt: String, n_predict: u32, cancel: CancellationToken);
    fn next_tokens(&self, prompt: String, n: u32, answer: Answer, cancel: CancellationToken);
}

/// The real desktop.
pub struct Windows {
    pub overlay: Overlay,
    pub tray: Tray,
    pub ui: UiServer,
    pub windows: cc_window::Windows,
    pub engine: Engine,
}

impl Desk for Windows {
    fn now(&self) -> Instant {
        Instant::now()
    }
    fn hook_ms(&self) -> u64 {
        cc_hook::now_ms()
    }
    fn sleep(&self, time: Duration) {
        std::thread::sleep(time);
    }

    fn focus_info(&self) -> Option<FocusInfo> {
        cc_context::focus_info()
    }
    fn window_title(&self) -> String {
        cc_context::window_title()
    }
    fn foreground(&self) -> isize {
        cc_context::foreground()
    }
    fn focused_control(&self) -> isize {
        cc_context::focused_control()
    }
    fn text_before_caret(&self, max_chars: usize) -> Option<String> {
        cc_context::text_before_caret(max_chars)
    }
    fn text_after_caret(&self, max_chars: usize) -> Option<String> {
        cc_context::text_after_caret(max_chars)
    }
    fn caret_rect(&self) -> Option<Rect> {
        cc_context::caret_rect()
    }
    fn font_at_caret(&self) -> Option<(String, f32)> {
        cc_context::font_at_caret()
    }

    fn shortcut_modifier_held(&self) -> bool {
        cc_inject::shortcut_modifier_held()
    }
    fn alt_or_win_held(&self) -> bool {
        cc_inject::alt_or_win_held()
    }
    fn retype<'t>(&self, delete: usize, text: &str, go_on: GoOn<'_, 't>) -> Result<Option<usize>> {
        cc_inject::retype(delete, text, go_on)
    }
    fn put<'t>(&self, control: isize, text: &str, go_on: GoOn<'_, 't>) -> Option<Put> {
        cc_inject::put(control, text, go_on)
    }
    fn backspace<'t>(&self, n: usize, gap: Duration, go_on: GoOn<'_, 't>) -> Result<usize> {
        cc_inject::backspace_slow(n, gap, go_on)
    }
    fn type_text<'t>(&self, text: &str, how: How, gap: Duration, go_on: GoOn<'_, 't>) -> Result<bool> {
        match how {
            How::Keys => cc_inject::type_text_keys(text, gap, go_on),
            How::Unicode => cc_inject::type_text_slow(text, gap, go_on),
            How::Paste => cc_inject::paste_text(text, go_on),
        }
    }

    fn show_ghost(&self, text: &str, x: i32, y: i32, style: &GhostStyle) -> u64 {
        self.overlay.show_ghost(text, x, y, style)
    }
    fn painted(&self) -> Painted {
        self.overlay.painted()
    }
    fn show_underline(&self, at: Rect, fade_ms: u32) {
        self.overlay.show_underline(cc_overlay::Rect { x: at.x, y: at.y, w: at.w, h: at.h }, fade_ms);
    }
    fn hide_overlay(&self) {
        self.overlay.hide();
    }

    fn set_status(&self, line: &str) {
        self.tray.set_status(line);
    }
    fn set_tray(&self, state: &TrayState) {
        self.tray.set_state(state);
    }
    fn tray_event(&self) -> Option<TrayEvent> {
        self.tray.events().try_recv().ok()
    }
    fn open_dashboard(&self, view: &str) {
        self.windows.open_dashboard(&self.ui.url(view));
    }
    fn toggle_flyout(&self) {
        self.windows.toggle_flyout(&self.ui.url("flyout"));
    }
    fn close_flyout(&self) {
        self.windows.close_flyout();
    }

    fn load_model(&self, id: &str) {
        self.engine.load(id);
    }
    fn complete(&self, gen: u64, prompt: String, n_predict: u32, cancel: CancellationToken) {
        self.engine.complete(gen, prompt, n_predict, cancel);
    }
    fn next_tokens(&self, prompt: String, n: u32, answer: Answer, cancel: CancellationToken) {
        self.engine.next_tokens(prompt, n, answer, cancel);
    }
}
