//! Low-level keyboard hook (WH_KEYBOARD_LL) on a dedicated thread, plus a mouse hook that
//! only reports button presses (a click can move the caret behind the shadow buffer's back)
//! and turns of the wheel (they move the text away from under the ghost).
//!
//! Contract (see docs/PLAN.md §2):
//! - The hook callback ONLY classifies the key, consults [`SwallowState`], and sends a
//!   [`HookEvent`] on the channel. It never blocks, never touches UIA/HTTP/overlay.
//! - Swallowing: Tab / Ctrl+Tab / Esc are swallowed only while `ghost_visible` is true.
//!   Left / Backspace are swallowed only while `now_ms < revert_until_ms` (then reported as
//!   `RevertRequested`). Ctrl+Alt+Z is swallowed and reported as `RevertRequested` while there
//!   is a fix to undo, unless the keyboard layout types a letter with it.
//! - Our own SendInput is ignored, so it never echoes back. Another program's keys are
//!   reported as `Unseen`: they reach the app, but what they type is not followed.
//! - Every key and click that reaches the app is numbered, and each event carries that
//!   number, so the orchestrator can tell whether anything reached the app after the
//!   event it is handling ([`SwallowState::begin_capture`]).
//! - `ShadowBuffer` is a pure data structure; the orchestrator (not the hook) updates it.
//!
//! Implementation notes:
//! - Only key-down messages (`WM_KEYDOWN` / `WM_SYSKEYDOWN`) are examined; key-ups always
//!   pass through untouched.
//! - What becomes of a key press is decided in [`Router::press`], which needs no Windows, so
//!   tests can drive it with a keyboard of their own. Text keys are translated with `ToUnicodeEx` using the
//!   foreground thread's keyboard layout and the live modifier state. `ToUnicodeEx` is called
//!   with the "do not change keyboard state" flag so the hook never disturbs the dead-key
//!   state of the application being typed into; dead keys pass through with no event.
//! - A panic inside the hook procedure is caught and treated as "pass the key through".
//! - A timer on the hook thread puts the hooks back when Windows has dropped them ([`Watch`]),
//!   and gives held keys back when the orchestrator is stuck ([`SwallowState::keep_hold`]).

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::Instant;

use anyhow::Context as _;
use windows::core::w;
use windows::Win32::Foundation::{CloseHandle, HINSTANCE, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::System::Threading::{
    GetCurrentThread, GetCurrentThreadId, OpenMutexW, SetThreadPriority, SYNCHRONIZATION_SYNCHRONIZE,
    THREAD_PRIORITY_HIGHEST,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyState, GetKeyboardLayout, GetKeyboardState, GetLastInputInfo, ToUnicodeEx,
    LASTINPUTINFO,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetForegroundWindow, GetMessageW, GetWindowThreadProcessId, PeekMessageW,
    PostThreadMessageW, SetTimer, SetWindowsHookExW, UnhookWindowsHookEx, HC_ACTION, HHOOK,
    KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG, PM_NOREMOVE, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_KEYDOWN,
    WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_MOUSEHWHEEL, WM_MOUSEWHEEL, WM_QUIT, WM_RBUTTONDOWN,
    WM_SYSKEYDOWN, WM_TIMER, WM_USER,
};

/// How often the hook thread looks whether it is still called, and whether held keys are stuck.
const LOOK_EVERY_MS: u32 = 250;
/// Keys are held for at most this long after the orchestrator last showed that it goes on.
const HOLD_MS: u64 = 1000;
/// Without a key event for this long the release of Caps Lock may have been missed.
const CAPS_SILENT_MS: u64 = 20_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookEvent {
    /// A printable character (already translated with current layout/shift state).
    Char(char),
    Backspace,
    Enter,
    Tab,
    CtrlTab,
    Esc,
    Left,
    Right,
    /// Any other navigation key (Home/End/Up/Down/PgUp/PgDn) — orchestrator resyncs.
    Nav,
    /// Left/Backspace inside the revert window, or Ctrl+Alt+Z while there is a fix to undo.
    RevertRequested,
    /// A text key swallowed while capture was on, and its number among them
    /// ([`SwallowState::end_capture`]); the orchestrator must replay it after its own
    /// injection. '\u{8}' is Backspace, '\n' is Enter.
    Captured(char, u64),
    /// A mouse button went down: the caret may have moved or another field taken focus.
    Click,
    /// The wheel was turned: the text may have moved, the caret in it has not.
    Wheel,
    /// Something reached the app whose text is not known: another program's key, a key that
    /// steers the pointer, or keys that Windows did not report.
    Unseen,
    /// Non-text key we do not model (Ctrl+C etc.). Carries the virtual-key code.
    Other(u32),
}

/// Shared with the hook thread; the orchestrator flips these.
#[derive(Debug, Default)]
pub struct SwallowState {
    pub ghost_visible: AtomicBool,
    /// Milliseconds since process start; Left/Backspace revert until then. The hook clears
    /// it on the next key, which makes the fix no longer the last thing typed.
    revert_until_ms: AtomicU64,
    /// There is a fix to undo, so Ctrl+Alt+Z is ours. Cleared like `revert_until_ms`.
    undo: AtomicBool,
    /// The top-level window that the ghost and the revert belong to, 0 for any. Programs
    /// bring other windows to the front with no key or click, and keys there are not ours.
    window: AtomicIsize,
    /// Bit 0: capture is on, so text keys are swallowed and reported as `Captured` and
    /// cannot interleave with an injection in progress. Above it 31 bits that count the
    /// captured characters, and 32 that count the keys and clicks that reached the app. One
    /// word, so that a key cannot cross the start or the end of a capture.
    gate: AtomicU64,
    /// The captured characters up to this number are typed again, or being typed. Who raises
    /// it types them, so that neither the orchestrator nor the hook does it twice.
    typed: AtomicU64,
    /// Milliseconds since process start; a capture that is still on then is stuck.
    hold_until_ms: AtomicU64,
}

const CAPTURING: u64 = 1;
const ONE_CAPTURED: u64 = 1 << 1;
const ONE_PASSED: u64 = 1 << 32;

fn captured_in(gate: u64) -> u64 {
    gate % ONE_PASSED / ONE_CAPTURED
}

fn passed_in(gate: u64) -> u64 {
    gate / ONE_PASSED
}

/// What became of a text key.
enum Taken {
    /// It goes through to the app, with this number.
    Passed(u64),
    /// Swallowed; its first character has this number.
    Captured(u64),
}

impl SwallowState {
    pub fn set_ghost_visible(&self, v: bool) {
        self.ghost_visible.store(v, Ordering::SeqCst);
    }
    /// There is a fix to undo: with Left or Backspace until `until_ms`, with Ctrl+Alt+Z until
    /// the next key.
    pub fn offer_undo(&self, until_ms: u64) {
        self.revert_until_ms.store(until_ms, Ordering::SeqCst);
        self.undo.store(true, Ordering::SeqCst);
    }
    pub fn withdraw_undo(&self) {
        self.undo.store(false, Ordering::SeqCst);
        self.revert_until_ms.store(0, Ordering::SeqCst);
    }
    pub fn set_window(&self, hwnd: isize) {
        self.window.store(hwnd, Ordering::SeqCst);
    }
    fn is_for(&self, foreground: isize) -> bool {
        let window = self.window.load(Ordering::SeqCst);
        window == 0 || window == foreground
    }
    /// The orchestrator goes on with what it holds the keys for. When it has not said so for
    /// [`HOLD_MS`], the hook thread gives the keys back.
    pub fn keep_hold(&self) {
        self.hold_until_ms.store(now_ms() + HOLD_MS, Ordering::SeqCst);
    }
    /// Whether the captured character `number` is still to be typed again. Then the caller
    /// has to do it, and nobody else will.
    pub fn claim(&self, number: u64) -> bool {
        self.typed.fetch_max(number, Ordering::SeqCst) < number
    }
    /// Turns capture on, or keeps it on, if nothing has reached the app since the key or
    /// click numbered `seen`. False means something got through after it, so the text or
    /// the caret may no longer be where the orchestrator thinks.
    pub fn begin_capture(&self, seen: u64) -> bool {
        // First, so that the hook thread never sees a new capture with an old time.
        self.keep_hold();
        self.gate
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |g| (passed_in(g) == seen).then_some(g | CAPTURING))
            .is_ok()
    }
    /// Turns capture off if the captured character numbered `replayed` is the last one.
    /// False means a key was captured after it, which has to be replayed first: the next key
    /// goes straight to the app and would overtake it.
    pub fn end_capture(&self, replayed: u64) -> bool {
        self.gate
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |g| (captured_in(g) == replayed).then_some(g & !CAPTURING))
            .is_ok()
    }
    /// Turns capture off in any case, and returns the number of the last captured character.
    pub fn give_up_capture(&self) -> u64 {
        captured_in(self.gate.fetch_and(!CAPTURING, Ordering::SeqCst))
    }
    /// Ends a capture that the orchestrator has not touched for too long. Some: the number of
    /// the last captured character it has typed again; those after it are now the caller's.
    fn end_stuck_capture(&self, now: u64) -> Option<u64> {
        if !self.capturing() || now <= self.hold_until_ms.load(Ordering::SeqCst) {
            return None;
        }
        // Counted as input that reached the app, which stops an edit that is half done.
        self.pass();
        let last = self.give_up_capture();
        Some(self.typed.fetch_max(last, Ordering::SeqCst))
    }
    pub fn capturing(&self) -> bool {
        self.gate.load(Ordering::SeqCst) & CAPTURING != 0
    }
    /// Characters captured so far.
    pub fn captured(&self) -> u64 {
        captured_in(self.gate.load(Ordering::SeqCst))
    }
    /// Keys and clicks that have reached the app so far.
    pub fn passed(&self) -> u64 {
        passed_in(self.gate.load(Ordering::SeqCst))
    }
    /// Counts one key or click that goes through to the app and returns its number.
    fn pass(&self) -> u64 {
        passed_in(self.gate.fetch_add(ONE_PASSED, Ordering::SeqCst)) + 1
    }
    /// Counts a text key of `chars` characters, which capture swallows while it is on.
    fn take(&self, chars: usize) -> Taken {
        let counted = |g| if g & CAPTURING != 0 { g + chars as u64 * ONE_CAPTURED } else { g + ONE_PASSED };
        let before = self.gate.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |g| Some(counted(g)));
        let g = before.unwrap_or_else(|g| g);
        if g & CAPTURING != 0 {
            Taken::Captured(captured_in(g) + 1)
        } else {
            Taken::Passed(passed_in(g) + 1)
        }
    }
}

/// A hook event and how many keys and clicks had reached the app when it happened, its own
/// key included when that went through ([`SwallowState::passed`]).
pub type Stamped = (u64, HookEvent);

/// Keeps the hook alive; dropping it unhooks and stops the thread.
pub struct HookHandle {
    thread_id: u32,
    join: Option<JoinHandle<()>>,
}

impl Drop for HookHandle {
    fn drop(&mut self) {
        // WM_QUIT makes the hook thread's GetMessage loop return, after which the thread
        // calls UnhookWindowsHookEx and exits. The thread's message queue is guaranteed to
        // exist because `start` only returns after the thread signalled readiness.
        // SAFETY: plain Win32 call with a thread id obtained from GetCurrentThreadId.
        let posted = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
        if let Err(e) = posted {
            log::debug!("cc-hook: PostThreadMessageW(WM_QUIT) failed (thread already gone?): {e}");
        }
        if let Some(join) = self.join.take() {
            if join.join().is_err() {
                log::warn!("cc-hook: hook thread panicked");
            }
        }
    }
}

/// Install the hook on a new thread. Events arrive on `tx`. `type_keys` types held keys again
/// ('\u{8}' is Backspace, '\n' is Enter) when the orchestrator is stuck and does not; it is
/// called on the hook thread.
pub fn start(
    tx: crossbeam_channel::Sender<Stamped>,
    swallow: Arc<SwallowState>,
    type_keys: impl Fn(&str) + Send + 'static,
) -> anyhow::Result<HookHandle> {
    // Pin the shared clock origin before the first key can arrive.
    let _ = now_ms();

    let (ready_tx, ready_rx) = mpsc::channel::<Result<u32, String>>();
    let join = std::thread::Builder::new()
        .name("cc-hook".into())
        .spawn(move || hook_thread(Router::new(tx, swallow), type_keys, ready_tx))
        .context("failed to spawn cc-hook thread")?;

    match ready_rx.recv() {
        Ok(Ok(thread_id)) => Ok(HookHandle { thread_id, join: Some(join) }),
        Ok(Err(msg)) => {
            let _ = join.join();
            Err(anyhow::anyhow!(msg))
        }
        Err(_) => {
            let _ = join.join();
            Err(anyhow::anyhow!("cc-hook thread exited before installing the hook"))
        }
    }
}

/// Process-wide clock origin for [`now_ms`].
static CLOCK_START: OnceLock<Instant> = OnceLock::new();

/// Milliseconds since process start (monotonic). Shared clock for the revert window.
pub fn now_ms() -> u64 {
    CLOCK_START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// Local model of the text typed into the focused field since the last resync.
#[derive(Debug, Default, Clone)]
pub struct ShadowBuffer {
    text: String,
    /// The text starts where the field's text starts, so its first word is a whole word.
    /// False when the caret sits after text we have not seen.
    anchored: bool,
}

impl ShadowBuffer {
    pub fn new() -> Self { Self::default() }
    /// Everything before the caret, as read from the field.
    pub fn reset(&mut self, text: &str) {
        self.text = text.to_string();
        self.anchored = true;
    }
    /// The caret is somewhere in text we have not seen.
    pub fn reset_unknown(&mut self) {
        self.text.clear();
        self.anchored = false;
    }
    pub fn push(&mut self, ch: char) { self.text.push(ch); }
    pub fn backspace(&mut self) {
        if self.text.pop().is_none() {
            self.anchored = false;
        }
    }
    pub fn text(&self) -> &str { &self.text }
    pub fn anchored(&self) -> bool { self.anchored }
    /// Characters after the last whitespace (the partial word being typed).
    pub fn current_word(&self) -> &str {
        // `char_indices` + `len_utf8` so multi-byte whitespace (e.g. U+00A0) cannot split a char.
        match self.text.char_indices().rev().find(|(_, c)| c.is_whitespace()) {
            Some((i, c)) => &self.text[i + c.len_utf8()..],
            None => &self.text,
        }
    }
    /// Text after the last sentence terminator (. ! ? or newline).
    pub fn last_sentence(&self) -> &str {
        match self.text.rfind(|c| matches!(c, '.' | '!' | '?' | '\n')) {
            Some(i) => self.text[i + 1..].trim_start(),
            None => &self.text,
        }
    }
    pub fn ends_with_word_boundary(&self) -> bool {
        self.text.chars().last().map_or(true, |c| c.is_whitespace() || c.is_ascii_punctuation())
    }
}

// ---------------------------------------------------------------------------------------
// Pure decision logic (no Windows calls)
// ---------------------------------------------------------------------------------------

/// Virtual-key codes used by the pure logic (plain `u32` so [`decide`] is platform-free).
mod vk {
    pub const BACK: u32 = 0x08;
    pub const TAB: u32 = 0x09;
    pub const RETURN: u32 = 0x0D;
    pub const SHIFT: u32 = 0x10;
    pub const CONTROL: u32 = 0x11;
    pub const MENU: u32 = 0x12;
    pub const CAPITAL: u32 = 0x14;
    pub const ESCAPE: u32 = 0x1B;
    pub const PRIOR: u32 = 0x21;
    pub const NEXT: u32 = 0x22;
    pub const END: u32 = 0x23;
    pub const HOME: u32 = 0x24;
    pub const LEFT: u32 = 0x25;
    pub const UP: u32 = 0x26;
    pub const RIGHT: u32 = 0x27;
    pub const DOWN: u32 = 0x28;
    pub const Z: u32 = 0x5A;
    pub const LWIN: u32 = 0x5B;
    pub const RWIN: u32 = 0x5C;
    pub const LSHIFT: u32 = 0xA0;
    pub const RSHIFT: u32 = 0xA1;
    pub const LCONTROL: u32 = 0xA2;
    pub const RCONTROL: u32 = 0xA3;
    pub const PACKET: u32 = 0xE7;
    pub const LMENU: u32 = 0xA4;
    pub const RMENU: u32 = 0xA5;
}

/// Classify a key-down for a NON-text interpretation and decide whether to swallow it.
///
/// Returns `(event, swallow)`. Printable keys are not recognised here: they come back as
/// `Other(vk)` and [`Router::press`] then upgrades them to `Char` via the keyboard layout.
///
/// Rules:
/// - Ctrl+Alt+Z: `RevertRequested`, swallowed, while there is a fix to undo.
/// - Any other Alt combination (Alt+Tab, Alt+Left, Alt+F4 ...): `Other(vk)`, never swallowed.
/// - Ctrl+Tab: `CtrlTab`, swallowed only while the ghost is visible.
/// - Ctrl+Left / Right / Backspace / Home / End / Up / Down / PgUp / PgDn move the caret or
///   delete by word, which the shadow buffer cannot model: `Nav`, never swallowed.
///   Every other Ctrl combination is `Other(vk)`, never swallowed.
/// - Tab / Esc: swallowed only while the ghost is visible.
/// - Left / Backspace: inside the revert window they are swallowed and reported as
///   `RevertRequested`; otherwise plain `Left` / `Backspace`, passed through.
fn decide(vk: u32, ctrl: bool, alt: bool, ghost_visible: bool, in_revert_window: bool, undo: bool) -> (HookEvent, bool) {
    use HookEvent as E;

    if ctrl && alt && vk == vk::Z && undo {
        return (E::RevertRequested, true);
    }
    if alt {
        return (E::Other(vk), false);
    }
    if ctrl {
        return match vk {
            vk::TAB => (E::CtrlTab, ghost_visible),
            vk::BACK | vk::LEFT | vk::RIGHT | vk::HOME | vk::END | vk::UP | vk::DOWN
            | vk::PRIOR | vk::NEXT => (E::Nav, false),
            _ => (E::Other(vk), false),
        };
    }
    match vk {
        vk::BACK if in_revert_window => (E::RevertRequested, true),
        vk::BACK => (E::Backspace, false),
        vk::LEFT if in_revert_window => (E::RevertRequested, true),
        vk::LEFT => (E::Left, false),
        vk::RIGHT => (E::Right, false),
        vk::RETURN => (E::Enter, false),
        vk::TAB => (E::Tab, ghost_visible),
        vk::ESCAPE => (E::Esc, ghost_visible),
        vk::HOME | vk::END | vk::UP | vk::DOWN | vk::PRIOR | vk::NEXT => (E::Nav, false),
        _ => (E::Other(vk), false),
    }
}

/// Whether a key press with this modifier state can produce text. Plain and Shift keys can;
/// Ctrl+x / Alt+x / Win+x are shortcuts. Ctrl+Alt together is how Windows reports AltGr, so
/// that combination is allowed to produce text.
fn may_translate(ctrl: bool, alt: bool, win: bool) -> bool {
    !win && ctrl == alt
}

fn is_modifier(vk: u32) -> bool {
    use vk::*;
    matches!(
        vk,
        SHIFT | LSHIFT | RSHIFT | CONTROL | LCONTROL | RCONTROL | MENU | LMENU | RMENU | LWIN | RWIN | CAPITAL
    )
}

/// A key going down, and what the decision about it needs to know.
#[derive(Debug, Clone, Copy)]
pub struct Press {
    pub vk: u32,
    pub ctrl: bool,
    pub alt: bool,
    pub win: bool,
    /// The top-level window in front.
    pub window: isize,
    /// [`now_ms`] when it went down.
    pub now: u64,
}

/// Up to four characters, since one key can type more than one.
#[derive(Debug, Clone, Copy)]
pub struct Chars {
    chars: [char; 4],
    len: usize,
}

impl From<char> for Chars {
    fn from(c: char) -> Chars {
        Chars { chars: [c, '\0', '\0', '\0'], len: 1 }
    }
}

/// What a key types under the keyboard layout.
#[derive(Debug, Clone, Copy)]
pub enum Typed {
    Text(Chars),
    /// Dead key (accent waiting for a base letter).
    Dead,
    /// No printable text (function keys, modifiers, control codes ...).
    Nothing,
}

/// Decides what becomes of each key and click, and reports it to the orchestrator.
pub struct Router {
    tx: crossbeam_channel::Sender<Stamped>,
    swallow: Arc<SwallowState>,
    /// The left and the right Ctrl are held, as the keyboard says. Windows' own key state
    /// also follows what cc-inject sends.
    ctrl_held: [Cell<bool>; 2],
    /// When the last key event came in while Caps Lock is held, None when it is not. Windows'
    /// own key state does not know it when another program swallows the key.
    caps: Cell<Option<u64>>,
    /// Captured characters by number, until the orchestrator has typed them again.
    held: RefCell<VecDeque<(u64, char)>>,
}

impl Router {
    pub fn new(tx: crossbeam_channel::Sender<Stamped>, swallow: Arc<SwallowState>) -> Router {
        Router { tx, swallow, ctrl_held: Default::default(), caps: Cell::new(None), held: RefCell::default() }
    }

    /// Drops the event when the channel is full: the hook must never block. The orchestrator
    /// notices the gap in the numbers.
    fn send(&self, seq: u64, ev: HookEvent) {
        let _ = self.tx.try_send((seq, ev));
    }

    /// Whether the key is to be swallowed. `text` says what it types. `pointer_keys` says
    /// whether a program runs that steers the pointer with keys while Caps Lock is held; it
    /// is asked only then.
    pub fn press(&self, p: Press, pointer_keys: impl FnOnce() -> bool, text: impl FnOnce() -> Typed) -> bool {
        let state = &self.swallow;
        if is_modifier(p.vk) {
            self.send(state.passed(), HookEvent::Other(p.vk));
            return false;
        }
        if self.caps_held(p.now) && pointer_keys() {
            // Its keys are not text, and it may swallow them after us.
            self.unseen();
            return false;
        }
        // The window first: the app turns these off before it names another window.
        let here = state.is_for(p.window);
        let ghost = here && state.ghost_visible.load(Ordering::SeqCst);
        let in_revert = here && p.now < state.revert_until_ms.load(Ordering::SeqCst);
        let undo = here && state.undo.load(Ordering::SeqCst);
        let (ev, swallow) = decide(p.vk, p.ctrl, p.alt, ghost, in_revert, undo);
        // Text keys (`decide` says Other), and Ctrl+Alt+Z in any case: Windows reports AltGr
        // that way, and AltGr+Z is a letter on some layouts (Polish).
        let altgr_z = p.vk == vk::Z && p.ctrl && p.alt && !p.win;
        let typed = if altgr_z || (matches!(ev, HookEvent::Other(_)) && may_translate(p.ctrl, p.alt, p.win)) {
            text()
        } else {
            Typed::Nothing
        };
        let swallow = swallow && matches!(typed, Typed::Nothing);
        if !(swallow && ev == HookEvent::RevertRequested) {
            state.withdraw_undo();
        }
        if swallow {
            self.send(state.passed(), ev);
            return true;
        }
        match typed {
            Typed::Text(text) => {
                let chars = &text.chars[..text.len];
                match state.take(chars.len()) {
                    Taken::Captured(first) => {
                        chars.iter().zip(first..).for_each(|(&c, number)| self.captured(c, number));
                        true
                    }
                    Taken::Passed(seq) => {
                        chars.iter().for_each(|&c| self.send(seq, HookEvent::Char(c)));
                        false
                    }
                }
            }
            // The app composes it with the next key, which the shadow cannot follow, so the
            // orchestrator is told an unknown key went through.
            Typed::Dead => {
                self.send(state.pass(), HookEvent::Other(p.vk));
                false
            }
            Typed::Nothing => {
                let held = match ev {
                    HookEvent::Backspace => Some('\u{8}'),
                    HookEvent::Enter => Some('\n'),
                    _ => None,
                };
                let seq = match held.map(|c| (c, state.take(1))) {
                    Some((c, Taken::Captured(number))) => {
                        self.captured(c, number);
                        return true;
                    }
                    Some((_, Taken::Passed(seq))) => seq,
                    None => state.pass(),
                };
                self.send(seq, ev);
                false
            }
        }
    }

    /// Reports a character that capture swallowed; '\u{8}' is Backspace, '\n' is Enter.
    fn captured(&self, c: char, number: u64) {
        let typed = self.swallow.typed.load(Ordering::SeqCst);
        let mut held = self.held.borrow_mut();
        while held.front().is_some_and(|(n, _)| *n <= typed) {
            held.pop_front();
        }
        held.push_back((number, c));
        drop(held);
        self.send(self.swallow.passed(), HookEvent::Captured(c, number));
    }

    /// Another program's key. It reaches the app like the user's.
    pub fn foreign(&self, vk: u32) {
        if !is_modifier(vk) {
            self.unseen();
        }
    }

    pub fn click(&self) {
        self.send(self.swallow.pass(), HookEvent::Click);
    }

    pub fn wheel(&self) {
        self.send(self.swallow.passed(), HookEvent::Wheel);
    }

    /// Input went to the app that cannot be followed.
    fn unseen(&self) {
        self.swallow.withdraw_undo();
        self.send(self.swallow.pass(), HookEvent::Unseen);
    }

    /// Any key event of the user, down or up, before [`Router::press`].
    pub fn follow_caps(&self, vk: u32, down: bool, now: u64) {
        let held = if vk == vk::CAPITAL { down } else { self.caps_held(now) };
        self.caps.set(held.then_some(now));
    }

    fn caps_held(&self, now: u64) -> bool {
        self.caps.get().is_some_and(|at| now.saturating_sub(at) <= CAPS_SILENT_MS)
    }

    /// The keys to type again because the orchestrator holds them and is stuck. None when it
    /// is not.
    pub fn free_stuck_keys(&self, now: u64) -> Option<String> {
        let typed = self.swallow.end_stuck_capture(now)?;
        let held = self.held.take();
        self.send(self.swallow.passed(), HookEvent::Unseen);
        Some(held.into_iter().filter(|(number, _)| *number > typed).map(|(_, c)| c).collect())
    }
}

/// What the hook procedures were called for so far.
#[derive(Debug, Clone, Copy, Default)]
struct Calls {
    /// `GetTickCount` at the last call of either hook.
    tick: u32,
    /// Calls of the keyboard hook.
    keys: u64,
}

/// Tells when Windows no longer calls the hooks. It drops a low-level hook that answered too
/// slowly a few times, and says nothing; the user's input then goes by with no call. That is
/// also so while a window of an administrator is in front, or when another program swallows the
/// input first. Putting the hooks back does no harm then, but it is tried less and less often.
#[derive(Debug, Default)]
struct Watch {
    /// The time of the user's last input at the look before, and whether it still has to be
    /// compared with the calls. One look later, its call has come in if there is one.
    input: u32,
    open: bool,
    missed: u32,
    keys: u64,
    not_before: u64,
    pause: u64,
}

impl Watch {
    /// Inputs without a call before the hooks count as dropped.
    const MISSES: u32 = 3;
    /// `GetTickCount` moves in steps of up to 16 ms, and the times come from two places.
    const SLACK_MS: i32 = 100;

    /// Whether to put the hooks back. `input` is the time of the user's last input.
    fn look(&mut self, now: u64, input: u32, calls: Calls) -> bool {
        if calls.keys != self.keys {
            self.keys = calls.keys;
            self.missed = 0;
            self.pause = 0;
            self.not_before = 0;
        }
        // The tick count starts over after 49 days, so only differences say something.
        if self.open && (calls.tick.wrapping_sub(self.input) as i32) < -Self::SLACK_MS {
            self.missed += 1;
        }
        self.open = input != self.input;
        self.input = input;
        if self.missed < Self::MISSES || now < self.not_before {
            return false;
        }
        self.missed = 0;
        self.pause = (self.pause * 2).clamp(1000, 60_000);
        self.not_before = now + self.pause;
        true
    }
}

// ---------------------------------------------------------------------------------------
// Windows plumbing
// ---------------------------------------------------------------------------------------

/// `dwExtraInfo` tag ("CCOM") used by our own SendInput calls.
const OWN_EXTRA_INFO: usize = 0x4343_4F4D;
/// Tag ("CCOB") of the Ctrl that cc-inject puts back down after it typed with Ctrl let go of.
const CTRL_BACK_EXTRA_INFO: usize = 0x4343_4F42;

/// `ToUnicodeEx` wFlags bit 2: do not change the keyboard (dead-key) state (Windows 10 1607+).
const TOUNICODE_NO_STATE_CHANGE: u32 = 0x4;

thread_local! {
    /// Low-level hook procedures run on the thread that installed the hook, so per-thread
    /// state needs no locking.
    static CTX: RefCell<Option<Router>> = const { RefCell::new(None) };
    static CALLS: Cell<Calls> = const { Cell::new(Calls { tick: 0, keys: 0 }) };
}

/// The two hooks, installed on this thread.
struct Hooks {
    keyboard: HHOOK,
    mouse: Option<HHOOK>,
}

impl Hooks {
    fn install() -> windows::core::Result<Hooks> {
        // SAFETY: plain Win32 calls; the procedures live as long as the module.
        unsafe {
            let module = HINSTANCE(GetModuleHandleW(None)?.0);
            let keyboard = SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook_proc), module, 0)?;
            let mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), module, 0)
                .inspect_err(|e| log::warn!("cc-hook: mouse hook not installed, clicks go unnoticed: {e}"))
                .ok();
            Ok(Hooks { keyboard, mouse })
        }
    }
}

impl Drop for Hooks {
    fn drop(&mut self) {
        // SAFETY: handles from SetWindowsHookExW, given up here. It fails for a hook that
        // Windows has dropped itself.
        for hook in [Some(self.keyboard), self.mouse].into_iter().flatten() {
            if let Err(e) = unsafe { UnhookWindowsHookEx(hook) } {
                log::debug!("cc-hook: UnhookWindowsHookEx failed: {e}");
            }
        }
    }
}

fn hook_thread(router: Router, type_keys: impl Fn(&str), ready: mpsc::Sender<Result<u32, String>>) {
    CTX.with(|c| *c.borrow_mut() = Some(router));

    // SAFETY: straightforward Win32 calls on the current thread; `msg` outlives the loop.
    unsafe {
        let mut msg = MSG::default();
        // Force creation of this thread's message queue so PostThreadMessageW cannot fail
        // with ERROR_INVALID_THREAD_ID once `start` has returned.
        let _ = PeekMessageW(&mut msg, None, WM_USER, WM_USER, PM_NOREMOVE);
        // Windows silently drops a low-level hook that answers too slowly; keep this thread
        // responsive under load.
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);

        let mut hooks = match Hooks::install() {
            Ok(hooks) => hooks,
            Err(e) => {
                let _ = ready.send(Err(format!("SetWindowsHookExW(WH_KEYBOARD_LL) failed: {e}")));
                return;
            }
        };
        CALLS.set(Calls { tick: GetTickCount(), keys: 0 });
        let mut watch = Watch::default();
        if SetTimer(None, 0, LOOK_EVERY_MS, None) == 0 {
            log::warn!("cc-hook: no timer, so a dropped hook goes unnoticed");
        }
        let _ = ready.send(Ok(GetCurrentThreadId()));

        // The hook procedures are invoked from inside GetMessageW, so none of them runs while
        // the timer is handled. 0 = WM_QUIT, -1 = error.
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            if msg.message == WM_TIMER {
                free_stuck_keys(&type_keys);
                if watch.look(now_ms(), last_input(), CALLS.get()) {
                    put_back(&mut hooks);
                }
            }
        }
    }
    CTX.with(|c| *c.borrow_mut() = None);
}

fn free_stuck_keys(type_keys: &impl Fn(&str)) {
    let keys = CTX.with(|cell| cell.borrow().as_ref().and_then(|router| router.free_stuck_keys(now_ms())));
    if let Some(keys) = keys {
        log::warn!("cc-hook: {} held keys given back, the app did not go on", keys.chars().count());
        type_keys(&keys);
    }
}

/// Installs the hooks anew. The new ones are in place before the old ones go, and no call
/// comes in between, so no key is missed or seen twice.
fn put_back(hooks: &mut Hooks) {
    match Hooks::install() {
        Ok(new) => {
            log::info!("cc-hook: input went by without a call; hooks installed again");
            *hooks = new;
            CTX.with(|cell| {
                if let Some(router) = cell.borrow().as_ref() {
                    router.unseen();
                }
            });
        }
        Err(e) => log::warn!("cc-hook: hooks could not be installed again: {e}"),
    }
}

/// `GetTickCount` at the user's last input of any kind.
fn last_input() -> u32 {
    let mut info = LASTINPUTINFO { cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    // SAFETY: `info` is valid and says its size.
    let _ = unsafe { GetLastInputInfo(&mut info) };
    info.dwTime
}

fn note_call(key: bool) {
    // SAFETY: GetTickCount has no preconditions.
    let tick = unsafe { GetTickCount() };
    CALLS.set(Calls { tick, keys: CALLS.get().keys + u64::from(key) });
}

/// Another program steers the pointer with some letters while Caps Lock is held. It says so with
/// this mutex.
fn pointer_keys_in_use() -> bool {
    // SAFETY: plain Win32 calls; the handle is closed at once.
    unsafe {
        OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, w!("Local\\CapsLockPointerKeys"))
            .inspect(|mutex| {
                let _ = CloseHandle(*mutex);
            })
            .is_ok()
    }
}

unsafe extern "system" fn hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && lparam.0 != 0 {
        note_call(true);
        // SAFETY: for WH_KEYBOARD_LL with HC_ACTION, lParam points to a KBDLLHOOKSTRUCT that
        // is valid for the duration of this call.
        let kb = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let swallow =
            catch_unwind(AssertUnwindSafe(|| handle_key(wparam.0 as u32, kb))).unwrap_or(false);
        if swallow {
            return LRESULT(1);
        }
    }
    // SAFETY: forwarding the unchanged arguments; no locks or borrows are held here.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// Reports button presses and turns of the wheel; moves pass unreported.
unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        note_call(false);
        let report = match wparam.0 as u32 {
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN => Some(Router::click as fn(&Router)),
            WM_MOUSEWHEEL | WM_MOUSEHWHEEL => Some(Router::wheel as fn(&Router)),
            _ => None,
        };
        if let Some(report) = report {
            CTX.with(|cell| {
                if let Ok(Some(router)) = cell.try_borrow().as_deref() {
                    report(router);
                }
            });
        }
    }
    // SAFETY: forwarding the unchanged arguments; no locks or borrows are held here.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

fn accept_injected() -> bool {
    static FLAG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FLAG.get_or_init(|| std::env::var_os("CC_ACCEPT_INJECTED").is_some_and(|v| v == "1"))
}

/// Returns `true` when the key must be swallowed.
fn handle_key(msg: u32, kb: &KBDLLHOOKSTRUCT) -> bool {
    let down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
    if let Some(held) = follow_ctrl(kb, down) {
        // Keys reach this procedure in the order they happen, so this is the place to tell
        // whether the user let go of Ctrl before it was put back down. It would stay down.
        return !held;
    }
    if kb.dwExtraInfo == OWN_EXTRA_INFO {
        log::trace!("own key flags={:#x}", kb.flags.0);
        return false;
    }
    CTX.with(|cell| {
        let Ok(guard) = cell.try_borrow() else { return false };
        let Some(router) = guard.as_ref() else { return false };
        let vk = kb.vkCode;
        // Synthetic input from other processes is not followed unless the e2e flag is set
        // (CC_ACCEPT_INJECTED=1 lets a test harness drive the app with SendKeys).
        if kb.flags.0 & LLKHF_INJECTED.0 != 0 && !accept_injected() {
            if down {
                router.foreign(vk);
            }
            return false;
        }
        let now = now_ms();
        router.follow_caps(vk, down, now);
        if !down {
            return false;
        }
        let press = Press {
            vk,
            ctrl: key_down(vk::CONTROL),
            alt: key_down(vk::MENU),
            win: key_down(vk::LWIN) || key_down(vk::RWIN),
            // SAFETY: GetForegroundWindow has no preconditions.
            window: unsafe { GetForegroundWindow() }.0 as isize,
            now,
        };
        router.press(press, pointer_keys_in_use, || {
            if vk == vk::PACKET {
                // KEYEVENTF_UNICODE arrives as VK_PACKET with the UTF-16 unit in scanCode.
                // Calling ToUnicodeEx on it consumes the pending character and corrupts what
                // the target app receives, so read the unit directly instead. Half a surrogate
                // pair is not a char and goes through as an unknown key.
                char::from_u32(kb.scanCode).map_or(Typed::Nothing, |c| Typed::Text(c.into()))
            } else {
                translate(vk, kb.scanCode)
            }
        })
    })
}

/// Notes whether the user holds Ctrl. For the Ctrl that cc-inject puts back down, returns
/// whether the user still does.
fn follow_ctrl(kb: &KBDLLHOOKSTRUCT, down: bool) -> Option<bool> {
    let side = match kb.vkCode {
        vk::CONTROL | vk::LCONTROL => 0,
        vk::RCONTROL => 1,
        _ => return None,
    };
    CTX.with(|cell| {
        let guard = cell.try_borrow().ok()?;
        let held = &guard.as_ref()?.ctrl_held[side];
        match kb.dwExtraInfo {
            CTRL_BACK_EXTRA_INFO => return Some(held.get()),
            OWN_EXTRA_INFO => {}
            _ => held.set(down),
        }
        None
    })
}

/// High bit of GetAsyncKeyState = key currently down.
fn key_down(vk: u32) -> bool {
    // SAFETY: GetAsyncKeyState has no preconditions.
    unsafe { GetAsyncKeyState(vk as i32) < 0 }
}

/// Translate a key-down to text with the foreground thread's layout and the live modifier
/// state. Allocation-free.
fn translate(vk: u32, scan: u32) -> Typed {
    const MODIFIERS: [u32; 9] = [
        vk::SHIFT,
        vk::LSHIFT,
        vk::RSHIFT,
        vk::CONTROL,
        vk::LCONTROL,
        vk::RCONTROL,
        vk::MENU,
        vk::LMENU,
        vk::RMENU,
    ];

    let mut state = [0u8; 256];
    let mut wbuf = [0u16; 8];
    // SAFETY: all buffers are valid for the sizes the APIs expect.
    let n = unsafe {
        // Base: toggle keys (NumLock/ScrollLock). Its modifier bytes can be stale on a hook
        // thread, so overlay them from the real async state; CapsLock's toggle bit comes
        // from GetKeyState.
        let _ = GetKeyboardState(&mut state);
        for k in MODIFIERS {
            if let Some(slot) = state.get_mut(k as usize) {
                *slot = if key_down(k) { 0x80 } else { 0 };
            }
        }
        if let Some(slot) = state.get_mut(vk::CAPITAL as usize) {
            *slot = (GetKeyState(vk::CAPITAL as i32) & 1) as u8;
        }

        let fg = GetForegroundWindow();
        let tid = if fg.is_invalid() { 0 } else { GetWindowThreadProcessId(fg, None) };
        let hkl = GetKeyboardLayout(tid);

        ToUnicodeEx(vk, scan, &state, &mut wbuf, TOUNICODE_NO_STATE_CHANGE, hkl)
    };

    if n < 0 {
        return Typed::Dead;
    }
    let n = (n as usize).min(wbuf.len());
    let mut out = Chars { chars: ['\0'; 4], len: 0 };
    for c in char::decode_utf16(wbuf[..n].iter().copied()).filter_map(Result::ok) {
        // Control codes (Ctrl+letter, Esc, Backspace ...) are keys, not text.
        if c.is_control() || out.len == out.chars.len() {
            continue;
        }
        out.chars[out.len] = c;
        out.len += 1;
    }
    if out.len == 0 {
        Typed::Nothing
    } else {
        Typed::Text(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use HookEvent as E;

    // ---- decide ----

    fn d(vk: u32, ctrl: bool, alt: bool, ghost: bool, revert: bool) -> (Option<E>, bool) {
        let (event, swallow) = decide(vk, ctrl, alt, ghost, revert, true);
        (Some(event), swallow)
    }

    #[test]
    fn tab_swallowed_only_when_ghost_visible() {
        assert_eq!(d(vk::TAB, false, false, true, false), (Some(E::Tab), true));
        assert_eq!(d(vk::TAB, false, false, false, false), (Some(E::Tab), false));
    }

    #[test]
    fn ctrl_tab_swallowed_only_when_ghost_visible() {
        assert_eq!(d(vk::TAB, true, false, true, false), (Some(E::CtrlTab), true));
        assert_eq!(d(vk::TAB, true, false, false, false), (Some(E::CtrlTab), false));
    }

    #[test]
    fn esc_swallowed_only_when_ghost_visible() {
        assert_eq!(d(vk::ESCAPE, false, false, true, false), (Some(E::Esc), true));
        assert_eq!(d(vk::ESCAPE, false, false, false, false), (Some(E::Esc), false));
    }

    #[test]
    fn left_and_backspace_swallowed_only_in_revert_window() {
        assert_eq!(d(vk::LEFT, false, false, false, true), (Some(E::RevertRequested), true));
        assert_eq!(d(vk::BACK, false, false, false, true), (Some(E::RevertRequested), true));
        assert_eq!(d(vk::LEFT, false, false, false, false), (Some(E::Left), false));
        assert_eq!(d(vk::BACK, false, false, false, false), (Some(E::Backspace), false));
    }

    #[test]
    fn ghost_does_not_swallow_left_or_backspace_and_revert_does_not_swallow_tab() {
        assert_eq!(d(vk::LEFT, false, false, true, false), (Some(E::Left), false));
        assert_eq!(d(vk::BACK, false, false, true, false), (Some(E::Backspace), false));
        assert_eq!(d(vk::TAB, false, false, false, true), (Some(E::Tab), false));
        assert_eq!(d(vk::ESCAPE, false, false, false, true), (Some(E::Esc), false));
    }

    #[test]
    fn ghost_and_revert_together() {
        assert_eq!(d(vk::TAB, false, false, true, true), (Some(E::Tab), true));
        assert_eq!(d(vk::LEFT, false, false, true, true), (Some(E::RevertRequested), true));
    }

    #[test]
    fn ctrl_alt_z_undoes_only_when_there_is_something_to_undo() {
        for (ghost, revert) in [(false, false), (false, true), (true, false), (true, true)] {
            assert_eq!(decide(vk::Z, true, true, ghost, revert, true), (E::RevertRequested, true));
            assert_eq!(decide(vk::Z, true, true, ghost, revert, false), (E::Other(vk::Z), false));
        }
    }

    #[test]
    fn z_with_only_one_of_ctrl_alt_is_not_a_revert() {
        assert_eq!(d(vk::Z, true, false, false, false), (Some(E::Other(vk::Z)), false));
        assert_eq!(d(vk::Z, false, true, false, false), (Some(E::Other(vk::Z)), false));
        assert_eq!(d(vk::Z, false, false, false, false), (Some(E::Other(vk::Z)), false));
    }

    #[test]
    fn enter_and_right_never_swallowed() {
        for ghost in [false, true] {
            for revert in [false, true] {
                assert_eq!(d(vk::RETURN, false, false, ghost, revert), (Some(E::Enter), false));
                assert_eq!(d(vk::RIGHT, false, false, ghost, revert), (Some(E::Right), false));
            }
        }
    }

    #[test]
    fn nav_keys_map_to_nav_and_pass_through() {
        for k in [vk::HOME, vk::END, vk::UP, vk::DOWN, vk::PRIOR, vk::NEXT] {
            assert_eq!(d(k, false, false, true, true), (Some(E::Nav), false), "vk={k:#x}");
        }
    }

    #[test]
    fn unmodelled_keys_are_other() {
        // F5, Delete, 'A'
        for k in [0x74u32, 0x2E, 0x41] {
            assert_eq!(d(k, false, false, true, true), (Some(E::Other(k)), false));
        }
    }

    #[test]
    fn alt_combinations_are_never_swallowed() {
        // Alt+Tab, Alt+Esc, Alt+Left, Alt+Backspace must keep working with ghost/revert active.
        for k in [vk::TAB, vk::ESCAPE, vk::LEFT, vk::BACK] {
            assert_eq!(d(k, false, true, true, true), (Some(E::Other(k)), false), "vk={k:#x}");
        }
    }

    #[test]
    fn ctrl_caret_moves_are_nav_and_never_swallowed() {
        for k in [vk::LEFT, vk::RIGHT, vk::BACK, vk::HOME, vk::END] {
            assert_eq!(d(k, true, false, true, true), (Some(E::Nav), false), "vk={k:#x}");
        }
        // Ctrl+Esc (Start menu) and Ctrl+C are not swallowed either.
        assert_eq!(d(vk::ESCAPE, true, false, true, true), (Some(E::Other(vk::ESCAPE)), false));
        assert_eq!(d(0x43, true, false, true, true), (Some(E::Other(0x43)), false));
    }

    #[test]
    fn may_translate_matrix() {
        assert!(may_translate(false, false, false)); // plain / Shift
        assert!(may_translate(true, true, false)); // AltGr
        assert!(!may_translate(true, false, false)); // Ctrl+x
        assert!(!may_translate(false, true, false)); // Alt+x
        assert!(!may_translate(false, false, true)); // Win+x
        assert!(!may_translate(true, true, true));
    }

    // ---- now_ms ----

    #[test]
    fn now_ms_is_monotonic() {
        let a = now_ms();
        std::thread::sleep(std::time::Duration::from_millis(15));
        let b = now_ms();
        assert!(b >= a + 10, "a={a} b={b}");
    }

    // ---- ShadowBuffer ----

    fn buf(s: &str) -> ShadowBuffer {
        let mut b = ShadowBuffer::new();
        b.reset(s);
        b
    }

    #[test]
    fn push_backspace_reset_text() {
        let mut b = ShadowBuffer::new();
        assert_eq!(b.text(), "");
        b.push('h');
        b.push('i');
        assert_eq!(b.text(), "hi");
        b.backspace();
        assert_eq!(b.text(), "h");
        b.backspace();
        b.backspace(); // no-op on empty
        assert_eq!(b.text(), "");
        b.reset("abc");
        assert_eq!(b.text(), "abc");
        b.push('é');
        b.backspace();
        assert_eq!(b.text(), "abc");
    }

    #[test]
    fn anchoring_follows_what_is_known_before_the_caret() {
        let mut b = ShadowBuffer::new();
        assert!(!b.anchored());
        b.reset("");
        assert!(b.anchored());
        b.push('a');
        b.backspace();
        assert!(b.anchored());
        b.backspace();
        assert!(!b.anchored(), "deleting past the start reaches unseen text");
        b.reset("some text");
        assert!(b.anchored());
        b.reset_unknown();
        assert_eq!((b.text(), b.anchored()), ("", false));
    }

    #[test]
    fn backspace_removes_one_whole_char() {
        let mut b = buf("ab😀");
        b.backspace();
        assert_eq!(b.text(), "ab");
    }

    #[test]
    fn current_word_cases() {
        assert_eq!(buf("").current_word(), "");
        assert_eq!(buf("hello").current_word(), "hello");
        assert_eq!(buf("hello wor").current_word(), "wor");
        assert_eq!(buf("hello ").current_word(), "");
        assert_eq!(buf("a\tb\nc d").current_word(), "d");
        assert_eq!(buf("foo  bar").current_word(), "bar");
    }

    #[test]
    fn current_word_handles_multibyte_whitespace_and_text() {
        // U+00A0 (2 bytes) and U+3000 (3 bytes) are whitespace per char::is_whitespace.
        assert_eq!(buf("foo\u{a0}bar").current_word(), "bar");
        assert_eq!(buf("foo\u{3000}ba").current_word(), "ba");
        assert_eq!(buf("naïve café").current_word(), "café");
    }

    #[test]
    fn last_sentence_cases() {
        assert_eq!(buf("").last_sentence(), "");
        assert_eq!(buf("no terminator").last_sentence(), "no terminator");
        assert_eq!(buf("First one. Second one").last_sentence(), "Second one");
        assert_eq!(buf("Done! next").last_sentence(), "next");
        assert_eq!(buf("Really? yes").last_sentence(), "yes");
        assert_eq!(buf("line one\nline two").last_sentence(), "line two");
        assert_eq!(buf("ends with period.").last_sentence(), "");
        assert_eq!(buf("A. B. C").last_sentence(), "C");
        assert_eq!(buf("Hi. ünï").last_sentence(), "ünï");
    }

    #[test]
    fn ends_with_word_boundary_cases() {
        assert!(buf("").ends_with_word_boundary());
        assert!(buf("hello ").ends_with_word_boundary());
        assert!(buf("hello\n").ends_with_word_boundary());
        assert!(buf("hello,").ends_with_word_boundary());
        assert!(buf("hello.").ends_with_word_boundary());
        assert!(!buf("hello").ends_with_word_boundary());
        assert!(!buf("h").ends_with_word_boundary());
        assert!(!buf("café").ends_with_word_boundary());
    }

    // ---- hook_proc plumbing (called directly on the test thread; needs no real hook) ----

    fn install_ctx() -> (crossbeam_channel::Receiver<Stamped>, Arc<SwallowState>) {
        let (tx, rx) = crossbeam_channel::bounded(16);
        let swallow = Arc::new(SwallowState::default());
        CTX.with(|c| *c.borrow_mut() = Some(Router::new(tx, swallow.clone())));
        (rx, swallow)
    }

    fn kb(vk: u32, flags: u32, extra: usize) -> KBDLLHOOKSTRUCT {
        use windows::Win32::UI::WindowsAndMessaging::KBDLLHOOKSTRUCT_FLAGS;
        KBDLLHOOKSTRUCT {
            vkCode: vk,
            scanCode: 0,
            flags: KBDLLHOOKSTRUCT_FLAGS(flags),
            time: 0,
            dwExtraInfo: extra,
        }
    }

    /// Returns whether the key was swallowed.
    fn feed(msg: u32, k: &KBDLLHOOKSTRUCT) -> bool {
        let r = unsafe {
            hook_proc(HC_ACTION as i32, WPARAM(msg as usize), LPARAM(k as *const _ as isize))
        };
        r.0 == 1
    }

    // These assume no Ctrl/Alt/Win key is physically held while the tests run.

    /// A KEYEVENTF_UNICODE key carrying `c`, which the hook reads without the keyboard layout.
    fn packet(c: char) -> KBDLLHOOKSTRUCT {
        KBDLLHOOKSTRUCT { scanCode: c as u32, ..kb(vk::PACKET, 0, 0) }
    }

    #[test]
    fn proc_ghost_tab_swallowed_and_reported() {
        let (rx, swallow) = install_ctx();
        let k = kb(vk::TAB, 0, 0);
        assert!(!feed(WM_KEYDOWN, &k));
        assert_eq!(rx.try_recv(), Ok((1, E::Tab)), "a Tab that reaches the app is counted");
        swallow.set_ghost_visible(true);
        assert!(feed(WM_KEYDOWN, &k));
        assert_eq!(rx.try_recv(), Ok((1, E::Tab)));
        assert!(feed(WM_SYSKEYDOWN, &k));
        assert_eq!(rx.try_recv(), Ok((1, E::Tab)));
    }

    #[test]
    fn proc_revert_window_swallows_left_and_backspace() {
        let (rx, swallow) = install_ctx();
        let left = kb(vk::LEFT, 0, 0);
        let back = kb(vk::BACK, 0, 0);
        swallow.offer_undo(now_ms() + 60_000);
        assert!(feed(WM_KEYDOWN, &left));
        assert_eq!(rx.try_recv(), Ok((0, E::RevertRequested)));
        assert!(feed(WM_KEYDOWN, &back));
        assert_eq!(rx.try_recv(), Ok((0, E::RevertRequested)));
        swallow.withdraw_undo();
        assert!(!feed(WM_KEYDOWN, &left));
        assert_eq!(rx.try_recv(), Ok((1, E::Left)));
        assert!(!feed(WM_KEYDOWN, &back));
        assert_eq!(rx.try_recv(), Ok((2, E::Backspace)));
    }

    #[test]
    fn proc_keys_in_another_window_are_let_through() {
        let (rx, swallow) = install_ctx();
        swallow.set_window(-1); // no window has this handle, so another one is in front
        swallow.set_ghost_visible(true);
        for (n, (key, event)) in [(vk::TAB, E::Tab), (vk::ESCAPE, E::Esc), (vk::BACK, E::Backspace), (vk::LEFT, E::Left)].into_iter().enumerate() {
            swallow.offer_undo(now_ms() + 60_000);
            assert!(!feed(WM_KEYDOWN, &kb(key, 0, 0)));
            assert_eq!(rx.try_recv(), Ok((n as u64 + 1, event)));
        }
    }

    #[test]
    fn proc_any_key_after_a_fix_closes_the_revert_window() {
        let (rx, swallow) = install_ctx();
        swallow.offer_undo(now_ms() + 60_000);
        assert!(!feed(WM_KEYDOWN, &kb(vk::SHIFT, 0, 0)), "a modifier keeps it open");
        assert!(!feed(WM_KEYDOWN, &packet('x')));
        assert!(!feed(WM_KEYDOWN, &kb(vk::BACK, 0, 0)), "Backspace after a typed key is a Backspace");
        let events: Vec<_> = rx.try_iter().map(|(_, e)| e).collect();
        assert_eq!(events, [E::Other(vk::SHIFT), E::Char('x'), E::Backspace]);
    }

    #[test]
    fn proc_counts_captured_keys_and_keys_let_through_while_capturing() {
        let (rx, swallow) = install_ctx();
        assert!(swallow.begin_capture(0));
        assert!(feed(WM_KEYDOWN, &kb(vk::BACK, 0, 0)));
        assert_eq!(rx.try_recv(), Ok((0, E::Captured('\u{8}', 1))));
        assert!(feed(WM_KEYDOWN, &packet('a')));
        assert_eq!(rx.try_recv(), Ok((0, E::Captured('a', 2))));
        assert_eq!(swallow.captured(), 2);
        assert!(!feed(WM_KEYDOWN, &kb(vk::DOWN, 0, 0)));
        assert_eq!(rx.try_recv(), Ok((1, E::Nav)));
        assert!(!feed(WM_KEYDOWN, &kb(vk::SHIFT, 0, 0)));
        assert_eq!(swallow.passed(), 1, "a modifier alone changes nothing");
        assert!(swallow.end_capture(2));
        assert!(!feed(WM_KEYDOWN, &kb(vk::DOWN, 0, 0)));
        assert_eq!((swallow.captured(), swallow.passed()), (2, 2));
    }

    #[test]
    fn begin_capture_fails_once_something_got_through() {
        let (_rx, swallow) = install_ctx();
        assert!(swallow.begin_capture(0));
        assert!(swallow.begin_capture(0), "keeping capture on");
        assert!(swallow.end_capture(0));
        assert!(!feed(WM_KEYDOWN, &packet('t')));
        assert!(!swallow.begin_capture(0), "the t reached the app after event 0");
        assert!(!swallow.capturing());
        assert!(swallow.begin_capture(1));
        assert!(feed(WM_KEYDOWN, &packet('o')), "captured once capture is on");
    }

    #[test]
    fn capture_stays_on_while_a_captured_key_is_not_replayed() {
        let (rx, swallow) = install_ctx();
        assert!(swallow.begin_capture(0));
        let replayed = swallow.captured();
        assert!(feed(WM_KEYDOWN, &packet('x')), "typed after the look at the count");
        assert!(!swallow.end_capture(replayed));
        assert!(feed(WM_KEYDOWN, &packet('y')), "y must not overtake x");
        assert_eq!(rx.try_iter().map(|(_, e)| e).collect::<Vec<_>>(), [E::Captured('x', 1), E::Captured('y', 2)]);
        assert!(swallow.end_capture(2));
        assert!(!feed(WM_KEYDOWN, &packet('z')));
    }

    /// Keys typed as fast as this thread can, while another one starts and ends captures.
    #[test]
    fn keys_keep_their_order_across_captures() {
        const KEYS: u64 = 300_000;
        let state = Arc::new(SwallowState::default());
        let app = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (tx, rx) = crossbeam_channel::unbounded();
        let typing = std::thread::spawn({
            let (state, app) = (state.clone(), app.clone());
            move || {
                for key in 0..KEYS {
                    match state.take(1) {
                        Taken::Passed(_) => app.lock().unwrap().push(key),
                        Taken::Captured(number) => tx.send((key, number)).unwrap(),
                    }
                }
            }
        });
        let (mut replayed, mut captures) = (0, 0);
        while !typing.is_finished() || state.capturing() {
            if !state.begin_capture(state.passed()) {
                continue;
            }
            captures += 1;
            while !state.end_capture(replayed) {
                for (key, number) in rx.try_iter() {
                    app.lock().unwrap().push(key);
                    replayed = number;
                }
            }
        }
        typing.join().unwrap();
        assert!(rx.try_recv().is_err(), "a captured key was left behind");
        assert!(app.lock().unwrap().iter().copied().eq(0..KEYS), "keys are missing or out of order");
        assert!(captures > 100 && replayed > 100, "{captures} captures of {replayed} keys");
    }

    #[test]
    fn ctrl_goes_back_down_only_while_the_user_holds_it() {
        const WM_KEYUP: u32 = 0x0101;
        let (_rx, swallow) = install_ctx();
        let ctrl = |extra| kb(vk::LCONTROL, if extra == 0 { 0 } else { LLKHF_INJECTED.0 }, extra);
        let back = ctrl(CTRL_BACK_EXTRA_INFO);
        assert!(feed(WM_KEYDOWN, &back), "never held");
        assert!(!feed(WM_KEYDOWN, &ctrl(0)));
        assert!(!feed(WM_KEYUP, &ctrl(OWN_EXTRA_INFO)));
        assert!(!feed(WM_KEYDOWN, &back), "our own release is not the user's");
        assert!(feed(WM_KEYDOWN, &kb(vk::RCONTROL, LLKHF_INJECTED.0, CTRL_BACK_EXTRA_INFO)), "the other one");
        assert!(!feed(WM_KEYUP, &ctrl(0)));
        assert!(feed(WM_KEYDOWN, &back), "let go of meanwhile");
        assert_eq!(swallow.passed(), 0);
    }

    #[test]
    fn proc_reports_half_a_surrogate_pair_as_an_unknown_key() {
        let (rx, swallow) = install_ctx();
        assert!(swallow.begin_capture(0));
        let half = KBDLLHOOKSTRUCT { scanCode: 0xD83D, ..kb(vk::PACKET, 0, 0) };
        assert!(!feed(WM_KEYDOWN, &half));
        assert_eq!(rx.try_recv(), Ok((1, E::Other(vk::PACKET))));
    }

    #[test]
    fn mouse_proc_reports_button_presses_and_the_wheel() {
        const WM_MOUSEMOVE: u32 = 0x0200;
        let (rx, swallow) = install_ctx();
        let click = |msg: u32| unsafe { mouse_proc(HC_ACTION as i32, WPARAM(msg as usize), LPARAM(0)) };
        click(WM_MOUSEMOVE);
        assert!(rx.try_recv().is_err());
        click(WM_LBUTTONDOWN);
        assert_eq!(rx.try_recv(), Ok((1, E::Click)));
        assert!(swallow.begin_capture(1));
        click(WM_RBUTTONDOWN);
        assert_eq!(rx.try_recv(), Ok((2, E::Click)));
        click(WM_MOUSEWHEEL);
        click(WM_MOUSEHWHEEL);
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [(2, E::Wheel), (2, E::Wheel)], "the caret stays where it is");
        assert_eq!(swallow.passed(), 2);
    }

    #[test]
    fn proc_ignores_injected_own_tag_and_key_up() {
        let (rx, swallow) = install_ctx();
        swallow.set_ghost_visible(true);
        let injected = kb(vk::TAB, LLKHF_INJECTED.0, 0);
        assert!(!feed(WM_KEYDOWN, &injected));
        assert_eq!(rx.try_recv(), Ok((1, E::Unseen)), "another program's key still reaches the app");
        let tagged = kb(vk::TAB, 0, OWN_EXTRA_INFO);
        assert!(!feed(WM_KEYDOWN, &tagged));
        let plain = kb(vk::TAB, 0, 0);
        const WM_KEYUP: u32 = 0x0101;
        assert!(!feed(WM_KEYUP, &plain));
        assert!(rx.try_recv().is_err(), "no events expected");
        assert_eq!(swallow.passed(), 1);
    }

    #[test]
    fn proc_full_channel_drops_instead_of_blocking() {
        let (tx, rx) = crossbeam_channel::bounded(1);
        let swallow = Arc::new(SwallowState::default());
        CTX.with(|c| *c.borrow_mut() = Some(Router::new(tx, swallow.clone())));
        let k = kb(vk::RETURN, 0, 0);
        for _ in 0..5 {
            assert!(!feed(WM_KEYDOWN, &k));
        }
        assert_eq!(rx.try_recv(), Ok((1, E::Enter)));
        assert!(rx.try_recv().is_err());
        assert_eq!(swallow.passed(), 5, "dropped events still count, so the gap shows");
    }

    #[test]
    fn proc_without_ctx_passes_through() {
        CTX.with(|c| *c.borrow_mut() = None);
        let k = kb(vk::TAB, 0, 0);
        assert!(!feed(WM_KEYDOWN, &k));
    }

    #[test]
    fn proc_negative_code_passes_through() {
        let (rx, swallow) = install_ctx();
        swallow.set_ghost_visible(true);
        let k = kb(vk::TAB, 0, 0);
        let r = unsafe { hook_proc(-1, WPARAM(WM_KEYDOWN as usize), LPARAM(&k as *const _ as isize)) };
        assert_ne!(r.0, 1);
        assert!(rx.try_recv().is_err());
    }

    // ---- Router (no Windows calls at all) ----

    const HERE: isize = 7;

    fn router() -> (Router, crossbeam_channel::Receiver<Stamped>, Arc<SwallowState>) {
        let (tx, rx) = crossbeam_channel::unbounded();
        let swallow = Arc::new(SwallowState::default());
        swallow.set_window(HERE);
        (Router::new(tx, swallow.clone()), rx, swallow)
    }

    fn press(vk: u32, now: u64) -> Press {
        Press { vk, ctrl: false, alt: false, win: false, window: HERE, now }
    }

    fn altgr(vk: u32) -> Press {
        Press { ctrl: true, alt: true, ..press(vk, 0) }
    }

    fn no_text() -> Typed {
        Typed::Nothing
    }

    #[test]
    fn altgr_z_types_its_letter_even_after_a_fix() {
        let (router, rx, swallow) = router();
        let letter = || Typed::Text('\u{17c}'.into());
        assert!(!router.press(altgr(vk::Z), || false, letter));
        swallow.offer_undo(1000);
        assert!(!router.press(altgr(vk::Z), || false, letter), "a letter comes before the undo");
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [(1, E::Char('\u{17c}')), (2, E::Char('\u{17c}'))]);
    }

    #[test]
    fn ctrl_alt_z_reaches_the_app_when_there_is_nothing_to_undo() {
        let (router, rx, swallow) = router();
        let undo = || router.press(altgr(vk::Z), || false, no_text);
        assert!(!undo());
        swallow.offer_undo(0);
        assert!(undo(), "also after the time for Left and Backspace");
        assert!(undo(), "until the app has taken it back");
        assert!(!router.press(press(vk::HOME, 0), || false, no_text));
        assert!(!undo(), "a key came in between");
        swallow.offer_undo(0);
        assert!(!router.press(Press { window: 8, ..altgr(vk::Z) }, || false, no_text), "another window");
        let events: Vec<_> = rx.try_iter().map(|(_, e)| e).collect();
        let other = E::Other(vk::Z);
        assert_eq!(events, [other.clone(), E::RevertRequested, E::RevertRequested, E::Nav, other.clone(), other]);
    }

    #[test]
    fn letters_that_steer_the_pointer_are_neither_text_nor_captured() {
        const F: u32 = 0x46;
        let (router, rx, swallow) = router();
        let f = |now, runs| {
            router.follow_caps(F, true, now);
            router.press(press(F, now), move || runs, || Typed::Text('f'.into()))
        };
        assert!(!f(0, true));
        router.follow_caps(vk::CAPITAL, true, 10);
        assert!(!f(20, false), "Caps Lock is held, but no pointer keys are in use");
        assert!(swallow.begin_capture(2));
        assert!(!f(30, true), "not captured, or it would be typed later");
        assert_eq!(swallow.captured(), 0);
        swallow.give_up_capture();
        assert!(!f(30 + CAPS_SILENT_MS, true), "still held");
        assert!(!f(31 + 2 * CAPS_SILENT_MS, true), "the release was missed");
        router.follow_caps(vk::CAPITAL, true, 50_000);
        router.follow_caps(vk::CAPITAL, false, 50_010);
        assert!(!f(50_020, true));
        let text = |n| (n, E::Char('f'));
        assert_eq!(
            rx.try_iter().collect::<Vec<_>>(),
            [text(1), text(2), (3, E::Unseen), (4, E::Unseen), text(5), text(6)]
        );
    }

    #[test]
    fn keys_held_for_an_app_that_is_stuck_are_given_back_once() {
        let (router, rx, swallow) = router();
        let key = |c: char| router.press(press(0x41, 0), || false, move || Typed::Text(c.into()));
        assert!(router.free_stuck_keys(u64::MAX).is_none(), "nothing is held");
        assert!(swallow.begin_capture(0));
        assert!(key('a') && key('b') && key('c') && router.press(press(vk::BACK, 0), || false, no_text));
        assert!(router.free_stuck_keys(now_ms()).is_none(), "it has only just begun");
        assert!(swallow.claim(1), "the app types the first one and gets stuck");
        assert_eq!(router.free_stuck_keys(now_ms() + HOLD_MS + 1).as_deref(), Some("bc\u{8}"));
        assert!(!swallow.claim(2) && !swallow.claim(4), "the app must not type them again");
        assert!(!swallow.capturing() && !key('d'));
        assert_eq!(swallow.passed(), 2, "an edit half done sees that it must stop");
        assert_eq!(rx.try_iter().last(), Some((2, E::Char('d'))));
        assert!(swallow.begin_capture(2));
        assert!(key('e') && swallow.claim(5), "and all goes on as before");
        assert_eq!(router.free_stuck_keys(u64::MAX).as_deref(), Some(""));
    }

    #[test]
    fn holding_on_keeps_the_keys() {
        let (router, _rx, swallow) = router();
        assert!(swallow.begin_capture(0));
        let begun = now_ms();
        std::thread::sleep(std::time::Duration::from_millis(30));
        swallow.keep_hold();
        assert!(router.free_stuck_keys(begun + HOLD_MS + 10).is_none());
        assert!(router.free_stuck_keys(now_ms() + HOLD_MS + 1).is_some());
    }

    // ---- Watch ----

    /// Looks four times a second while the user presses `keys` keys a second from `from` on.
    /// Returns when the hooks were put back. `called` tells whether they get the key at a time.
    fn watched(watch: &mut Watch, calls: &mut Calls, from: u64, to: u64, called: impl Fn(u64) -> bool) -> Vec<u64> {
        let mut back = Vec::new();
        for now in (from..to).step_by(10) {
            if now % 170 == 0 && called(now) {
                *calls = Calls { tick: now as u32, keys: calls.keys + 1 };
            }
            if now % 250 == 0 && watch.look(now, (now - now % 170) as u32, *calls) {
                back.push(now);
            }
        }
        back
    }

    #[test]
    fn hooks_that_are_called_are_left_alone() {
        let (mut watch, mut calls) = (Watch::default(), Calls::default());
        assert_eq!(watched(&mut watch, &mut calls, 1000, 60_000, |_| true), []);
        // Nobody types for an hour.
        for now in (60_000..3_660_000).step_by(250) {
            assert!(!watch.look(now, 59_840, calls));
        }
    }

    #[test]
    fn dropped_hooks_are_put_back_within_two_seconds_and_then_less_often() {
        let (mut watch, mut calls) = (Watch::default(), Calls::default());
        assert_eq!(watched(&mut watch, &mut calls, 1000, 10_000, |_| true), []);
        let back = watched(&mut watch, &mut calls, 10_000, 200_000, |_| false);
        assert!(back[0] <= 12_000, "{back:?}");
        let gaps: Vec<_> = back.windows(2).map(|w| w[1] - w[0]).collect();
        assert!(gaps.is_sorted() && gaps.last() == Some(&60_000), "{gaps:?}");
        // The hooks work again, and are dropped again later.
        assert_eq!(watched(&mut watch, &mut calls, 200_000, 210_000, |_| true), []);
        assert!(watched(&mut watch, &mut calls, 210_000, 212_000, |_| false).len() == 1);
    }

    #[test]
    fn one_key_that_another_program_keeps_is_no_dropped_hook() {
        let (mut watch, mut calls) = (Watch::default(), Calls::default());
        assert_eq!(watched(&mut watch, &mut calls, 1000, 60_000, |now| now % 1700 != 0), []);
    }

    #[test]
    fn a_dropped_keyboard_hook_is_noticed_although_the_mouse_is_reported() {
        let (mut watch, mut tick, mut back) = (Watch::default(), 0, 0);
        for look in 1..=16u32 {
            let input = look * 250;
            // Half a second with the mouse, then half a second of typing.
            if look % 4 < 2 {
                tick = input;
            }
            back += u32::from(watch.look(u64::from(input), input, Calls { tick, keys: 0 }));
        }
        assert_eq!(back, 1);
    }

    #[test]
    fn the_tick_count_may_start_over() {
        let mut watch = Watch::default();
        for look in 0..40u32 {
            let input = (u32::MAX - 2000).wrapping_add(look * 250);
            assert!(!watch.look(u64::from(look) * 250, input, Calls { tick: input.wrapping_add(5), keys: 1 }));
        }
    }

    // ---- real hook install / teardown ----

    /// Sends the release of a key that no keyboard has (0xE8), which no program acts on.
    fn nudge() {
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, VIRTUAL_KEY,
        };
        let ki = KEYBDINPUT { wVk: VIRTUAL_KEY(0xE8), dwFlags: KEYEVENTF_KEYUP, ..Default::default() };
        let input = INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki } };
        unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) };
    }

    /// Needs a desktop with no window of an administrator in front:
    /// `cargo test -p cc-hook -- --ignored`.
    #[test]
    #[ignore]
    fn hooks_that_windows_dropped_come_back() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        CTX.with(|c| *c.borrow_mut() = Some(Router::new(tx, Arc::new(SwallowState::default()))));
        let mut hooks = Hooks::install().unwrap();
        let mut watch = Watch::default();
        let mut turn = |hooks: &mut Hooks, looks: u32| {
            let mut back = 0;
            for _ in 0..looks {
                nudge();
                let until = Instant::now() + std::time::Duration::from_millis(250);
                while Instant::now() < until {
                    let mut msg = MSG::default();
                    // SAFETY: plain message pump of this thread; it runs the hook procedures.
                    let _ = unsafe { PeekMessageW(&mut msg, None, 0, 0, windows::Win32::UI::WindowsAndMessaging::PM_REMOVE) };
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                if watch.look(now_ms(), last_input(), CALLS.get()) {
                    put_back(hooks);
                    back += 1;
                }
            }
            back
        };
        CALLS.set(Calls { tick: unsafe { GetTickCount() }, keys: 0 });
        assert_eq!(turn(&mut hooks, 8), 0, "the hooks are called");
        let before = CALLS.get().keys;
        assert!(before >= 8, "{before} calls");
        // As Windows does it: the app is not told.
        unsafe { UnhookWindowsHookEx(hooks.keyboard).unwrap() };
        unsafe { UnhookWindowsHookEx(hooks.mouse.unwrap()).unwrap() };
        assert_eq!(turn(&mut hooks, 8), 1, "put back once");
        let after = CALLS.get().keys;
        assert!(after > before, "and called again");
        assert_eq!(turn(&mut hooks, 4), 0);
        drop(hooks);
        CTX.with(|c| *c.borrow_mut() = None);
    }

    #[test]
    fn start_and_drop_installs_and_removes_hook() {
        let (tx, _rx) = crossbeam_channel::bounded(16);
        let handle = start(tx, Arc::new(SwallowState::default()), |_| {}).expect("hook should install");
        std::thread::sleep(std::time::Duration::from_millis(50));
        drop(handle); // joins the hook thread; must not hang
    }

    #[test]
    fn can_start_again_after_drop() {
        for _ in 0..3 {
            let (tx, _rx) = crossbeam_channel::bounded(16);
            let h = start(tx, Arc::new(SwallowState::default()), |_| {}).expect("hook should install");
            drop(h);
        }
    }
}
