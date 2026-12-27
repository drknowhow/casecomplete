//! Low-level keyboard hook (WH_KEYBOARD_LL) on a dedicated thread, plus a mouse hook that
//! only reports button presses (a click can move the caret behind the shadow buffer's back)
//! and turns of the wheel (they move the text away from under the ghost).
//!
//! Contract (see docs/PLAN.md §2):
//! - The hook callback ONLY classifies the key, consults [`SwallowState`], and reports a
//!   [`HookEvent`]. It never blocks, never touches UIA/HTTP/overlay.
//! - Swallowing: Tab / Ctrl+Tab / Esc are swallowed only while something is left of the ghost
//!   that Tab was armed with ([`SwallowState::arm_tab`]). The hook follows that itself, key by
//!   key, since the orchestrator hears of each key only later. Ctrl+Alt+Right is swallowed only
//!   where it asks for a sentence ([`SwallowState::take_sentence_key`]).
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
use std::sync::{mpsc, Arc, Mutex, MutexGuard, OnceLock, TryLockError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use cc_inject::{BACK_TAG, INJECT_TAG, NUMBER_SHIFT, SHIFT_ENTER};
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
    INPUT, LASTINPUTINFO,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetForegroundWindow, GetMessageW, GetWindowThreadProcessId, PeekMessageW,
    PostThreadMessageW, SetTimer, SetWindowsHookExW, UnhookWindowsHookEx, HC_ACTION, HHOOK,
    KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG, PM_NOREMOVE, PM_QS_SENDMESSAGE, WH_KEYBOARD_LL, WH_MOUSE_LL, WINDOWS_HOOK_ID, WM_KEYDOWN,
    WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_MOUSEHWHEEL, WM_MOUSEWHEEL, WM_QUIT, WM_RBUTTONDOWN,
    WM_SYSKEYDOWN, WM_TIMER, WM_USER,
};

/// How often the hook thread looks whether it is still called, and whether held keys are stuck.
const LOOK_EVERY_MS: u32 = 250;
/// Keys are held for at most this long after the orchestrator last showed that it goes on.
const HOLD_MS: u64 = 1000;
/// A key or click waits this long at most for the orchestrator to say what it is sending, and
/// the orchestrator for Ctrl, Shift and the like to go down.
const TURN_WAIT_MS: u64 = 100;
/// The orchestrator waits this long at most for the hooks to be put back.
const BACK_WAIT_MS: u64 = 2 * LOOK_EVERY_MS as u64;
/// What the hook thread types from inside a hook should be in by then. Windows waits 300 ms
/// for an answer.
const HOOK_MS: u64 = 200;
/// Without a key event for this long the release of Caps Lock may have been missed.
const CAPS_SILENT_MS: u64 = 20_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookEvent {
    /// A printable character (already translated with current layout/shift state).
    Char(char),
    Backspace,
    Enter,
    /// With the number that Tab was armed with when it was pressed ([`SwallowState::arm_tab`]),
    /// 0 when it went to the app.
    Tab(u64),
    /// Like `Tab`; taken only while a sentence is on show.
    CtrlTab(u64),
    /// Ctrl+Alt+Right: the user wants the rest of the sentence.
    Sentence,
    /// With a number like `Tab`.
    Esc(u64),
    Left,
    Right,
    /// Any other navigation key (Home/End/Up/Down/PgUp/PgDn) — orchestrator resyncs.
    Nav,
    /// Left/Backspace inside the revert window, or Ctrl+Alt+Z while there is a fix to undo.
    RevertRequested,
    /// A text key swallowed while capture was on, its number among them
    /// ([`SwallowState::end_capture`]), and the window in front that it was typed into. The
    /// orchestrator must replay it there after its own injection. '\u{8}' is Backspace, '\n'
    /// is Enter, '\t' is Tab, and [`SHIFT_ENTER`] is what it says.
    Captured(char, u64, isize),
    /// A mouse button went down: the caret may have moved or another field taken focus.
    Click,
    /// The wheel was turned: the text may have moved, the caret in it has not.
    Wheel,
    /// Something reached the app whose text is not known: another program's key, a key that
    /// steers the pointer, or keys that Windows did not report.
    Unseen,
    /// Ctrl+Z, with which most apps take back what went in last.
    AppUndo,
    /// Non-text key we do not model (Ctrl+C etc.). Carries the virtual-key code.
    Other(u32),
}

impl HookEvent {
    /// Nothing reached the app and no text is held: the wheel, or a key that is ours. Counted in
    /// [`Seen::aside`].
    pub fn is_aside(&self) -> bool {
        use HookEvent::*;
        matches!(self, Wheel | Sentence | RevertRequested) || matches!(self, Tab(n) | CtrlTab(n) | Esc(n) if *n != 0)
    }
}

/// How much the user has done, or how much of it the orchestrator has heard of.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Seen {
    /// See [`SwallowState::passed`].
    pub passed: u64,
    /// See [`SwallowState::captured`].
    pub captured: u64,
    /// Events that are neither ([`HookEvent::is_aside`]).
    pub aside: u64,
}

/// What the keys of the user are for in the field that has the focus. The hook thread keeps it
/// in step with each of them.
#[derive(Debug, Default)]
struct Field {
    /// The number of the picture that shows the ghost.
    picture: u64,
    /// The ghost is a sentence, so Ctrl+Tab takes a word of it.
    sentence: bool,
    /// What the user has neither typed nor taken of what that picture shows. Without any, no
    /// key is taken for it.
    left: String,
    /// A sentence can be asked for, so Ctrl+Alt+Right is ours.
    asks: bool,
    /// See [`Seen::aside`].
    aside: u64,
}

impl Field {
    /// The user typed `c`.
    fn typed(&mut self, c: char) {
        match self.left.strip_prefix(c) {
            Some(left) => self.left = left.into(),
            None => self.left.clear(),
        }
        // Enter may have sent a message, Tab have moved the focus and Backspace emptied the field.
        self.asks &= !matches!(c, '\n' | SHIFT_ENTER | '\t' | '\u{8}');
    }
    /// The caret or the focus may be elsewhere.
    fn leave(&mut self) {
        self.left.clear();
        self.asks = false;
    }
    /// `ev` ([`HookEvent::is_aside`]) happened.
    fn take(&mut self, ev: &HookEvent) {
        self.aside += 1;
        match ev {
            HookEvent::CtrlTab(_) => drop(self.left.drain(..next_word(&self.left))),
            // It takes the place of a word. A sentence that is on show stays.
            HookEvent::Sentence if self.sentence => {}
            _ => self.left.clear(),
        }
    }
    /// The picture that Tab takes something of, 0 for none.
    fn on_show(&self) -> u64 {
        if self.left.trim().is_empty() { 0 } else { self.picture }
    }
}

/// How many bytes of `ghost` Ctrl+Tab takes: the whitespace before its next word, the word, and
/// one whitespace character after it.
pub fn next_word(ghost: &str) -> usize {
    let start = ghost.len() - ghost.trim_start().len();
    ghost[start..]
        .char_indices()
        .find(|(_, c)| c.is_whitespace())
        .map_or(ghost.len(), |(at, c)| start + at + c.len_utf8())
}

/// Shared with the hook thread; the orchestrator flips these.
#[derive(Debug, Default)]
pub struct SwallowState {
    /// Locked only for a moment at a time: the hook thread must not wait.
    field: Mutex<Field>,
    /// Milliseconds since process start; Left/Backspace revert until then. The hook clears
    /// it on the next key, which makes the fix no longer the last thing typed.
    revert_until_ms: AtomicU64,
    /// There is a fix to undo, so Ctrl+Alt+Z is ours. Cleared like `revert_until_ms`.
    undo: AtomicBool,
    /// The top-level window that the ghost and the revert belong to, 0 for any. Programs
    /// bring other windows to the front with no key or click, and keys there are not ours.
    window: AtomicIsize,
    /// Bit 0: capture is on, so text keys are swallowed and reported as `Captured` and
    /// cannot interleave with an injection in progress. Bit 1: it is on for an undo that the
    /// orchestrator is not done with yet. Above them 30 bits that count the captured characters,
    /// and 32 that count the keys and clicks that reached the app. One word, so that a key
    /// cannot cross the start or the end of a capture.
    gate: AtomicU64,
    /// Held by the thread that types, see [`Turn`].
    hands: Mutex<()>,
    /// What it is sending in this turn.
    sending: Mutex<Sending>,
    /// A key or click of the user waits for its turn.
    waiting: AtomicBool,
    /// The Ctrl, Shift or the like that the user has just pressed, 0 for none, and above it the
    /// number of that press. The hook is asked before Windows takes the key for held, so a text
    /// made in between would be typed with it.
    coming: AtomicU64,
    is_down: IsDown,
    /// None of the records of a turn came by the hook, and it has not been put back yet. What
    /// the hook thread sends in the place of the orchestrator would then go in twice.
    unheard: AtomicBool,
    /// The captured characters up to this number are typed again. Raised only during a turn.
    typed: AtomicU64,
    /// Milliseconds since process start; a capture that is still on then is stuck.
    hold_until_ms: AtomicU64,
}

/// Whether Windows takes a key for held.
#[derive(Debug, Clone, Copy)]
struct IsDown(fn(u32) -> bool);

impl Default for IsDown {
    fn default() -> Self {
        IsDown(key_down)
    }
}

const CAPTURING: u64 = 1;
const UNDO_ASKED: u64 = 1 << 1;
const ONE_CAPTURED: u64 = 1 << 2;
const ONE_PASSED: u64 = 1 << 32;

fn captured_in(gate: u64) -> u64 {
    gate % ONE_PASSED / ONE_CAPTURED
}

fn passed_in(gate: u64) -> u64 {
    gate / ONE_PASSED
}

/// One thread's turn to type. The orchestrator and the hook thread both do; whether a key may
/// still go in is decided and the key sent in the same turn, so that neither types what the
/// other already has, nor in between.
#[derive(Debug)]
pub struct Turn<'a> {
    state: &'a SwallowState,
    _hands: MutexGuard<'a, ()>,
}

impl cc_inject::Turn for Turn<'_> {
    fn sends(&self, records: &mut [INPUT]) {
        let mut sending = self.state.sending();
        sending.first = next(sending.last);
        for r in records.iter_mut() {
            sending.last = next(sending.last);
            // SAFETY: cc-inject sends nothing but keyboard records.
            unsafe { r.Anonymous.ki.dwExtraInfo |= (sending.last as usize) << NUMBER_SHIFT };
        }
        sending.left = records.iter().copied().collect();
        sending.open = true;
        sending.heard = records.is_empty();
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        // Windows has asked the hooks about every record by the time that the call returns.
        let mut sending = self.state.sending();
        if std::mem::take(&mut sending.open) && !sending.heard {
            // Counted at once, which stops an edit of several pieces.
            self.state.pass(None);
            self.state.unheard.store(true, Ordering::SeqCst);
        }
    }
}

/// The records that the orchestrator sends with one call. Each of them comes by the hook before
/// it reaches the app, so the hook thread knows which are still to come. It does not wait for
/// them when a key or click is about to pass: while the hook is asked about a click, Windows
/// takes no key of another thread. It sends them itself and stops the late ones.
#[derive(Default)]
struct Sending {
    left: VecDeque<INPUT>,
    open: bool,
    /// One of them has come by.
    heard: bool,
    /// The numbers of the first record of this call and of the last one so far. They count on
    /// from one call to the next.
    first: u32,
    last: u32,
    /// Records up to this number are late: the hook thread has sent what was left of them.
    late: u32,
}

/// The number of a record, 0 for none, and its tag. None for a key that cc-inject did not send.
fn own_key(extra: usize) -> Option<(u32, usize)> {
    let (number, tag) = ((extra >> NUMBER_SHIFT) as u32, extra & u32::MAX as usize);
    (tag == INJECT_TAG || tag == BACK_TAG).then_some((number, tag))
}

fn next(number: u32) -> u32 {
    number.wrapping_add(1).max(1)
}

/// Whether record `a` is `b` or one before it. The numbers may start over.
fn up_to(a: u32, b: u32) -> bool {
    a.wrapping_sub(b) as i32 <= 0
}

impl std::fmt::Debug for Sending {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{} left, open: {}, last: {}, late: {}", self.left.len(), self.open, self.last, self.late)
    }
}

/// As long as it lives, the orchestrator leaves the next turn to the hook thread. It can be
/// begun again meanwhile, for a key of another program, and ends also with a panic.
struct Waiting<'a> {
    flag: &'a AtomicBool,
    before: bool,
}

impl Waiting<'_> {
    fn begin(flag: &AtomicBool) -> Waiting<'_> {
        Waiting { flag, before: flag.swap(true, Ordering::SeqCst) }
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.flag.store(self.before, Ordering::SeqCst);
    }
}

/// The hook thread goes first: what the orchestrator was sending is in, and it sends no more as
/// long as this lives.
struct First<'a> {
    _turn: Option<Turn<'a>>,
    _waiting: Waiting<'a>,
    /// When the hook was asked.
    begun: Instant,
}

#[cfg(test)]
impl Drop for First<'_> {
    fn drop(&mut self) {
        tests::LONGEST_MS.fetch_max(self.begun.elapsed().as_millis() as u64, Ordering::SeqCst);
    }
}

/// What became of a text key.
enum Taken {
    /// It goes through to the app, with this number.
    Passed(u64),
    /// Swallowed; its first character has this number.
    Captured(u64),
}

impl SwallowState {
    /// For a keyboard other than the one of this PC: `is_down` tells whether a key is held.
    pub fn with_keys(is_down: fn(u32) -> bool) -> SwallowState {
        SwallowState { is_down: IsDown(is_down), ..Default::default() }
    }
    /// Tab takes, and Esc puts away, `left`, which is what picture `number` shows and the user
    /// has not typed yet; when that is a `sentence`, Ctrl+Tab takes a word of it. False, and
    /// nothing changes, when the user has done something since `seen`.
    pub fn arm_tab(&self, number: u64, sentence: bool, left: &str, seen: Seen) -> bool {
        self.tell(seen, |field| (field.picture, field.sentence, field.left) = (number, sentence, left.into()))
    }
    pub fn disarm_tab(&self) {
        self.field().left.clear();
    }
    /// Ctrl+Alt+Right asks for a sentence here, as long as the user stays in this field. False,
    /// and nothing changes, when they have done something since `seen`.
    pub fn take_sentence_key(&self, seen: Seen) -> bool {
        self.tell(seen, |field| field.asks = true)
    }
    /// Ctrl+Alt+Right is the app's.
    pub fn leave_sentence_key(&self) {
        self.field().asks = false;
    }
    /// Changes what the keys are for unless the user has done something since `seen`. The hook
    /// thread counts a key first and then goes by it here, so none is missed.
    fn tell(&self, seen: Seen, change: impl FnOnce(&mut Field)) -> bool {
        let mut field = self.field();
        let current = Seen { aside: field.aside, passed: self.passed(), captured: self.captured() } == seen;
        if current {
            change(&mut field);
        }
        current
    }
    fn field(&self) -> MutexGuard<'_, Field> {
        self.field.lock().unwrap_or_else(|e| e.into_inner())
    }
    /// What the user has done so far.
    pub fn seen(&self) -> Seen {
        Seen { passed: self.passed(), captured: self.captured(), aside: self.field().aside }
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
    /// Waits until the hook thread does not type, until Windows knows of the Ctrl, Shift or the
    /// like that the user has just pressed, and until dropped hooks are back. Not to be called on that thread: it would keep
    /// the keys from arriving that the other one waits for.
    pub fn turn(&self) -> Turn<'_> {
        let begun = Instant::now();
        let mut awaited = (0, begun);
        loop {
            let unheard = self.unheard.load(Ordering::SeqCst) && begun.elapsed() < Duration::from_millis(BACK_WAIT_MS);
            // What the user does goes first: the hook only looks now and then whether it may,
            // and would never find a gap in a long text.
            if !unheard && !self.waiting.load(Ordering::SeqCst) {
                let turn = Turn { state: self, _hands: self.hands.lock().unwrap_or_else(|e| e.into_inner()) };
                // During the turn, since the hook thread says so before it looks for one.
                let coming = self.coming.load(Ordering::SeqCst);
                if coming != awaited.0 {
                    awaited = (coming, Instant::now());
                }
                let arrived = coming == 0 || (self.is_down.0)(coming as u32);
                // Another program can have swallowed it.
                if arrived || awaited.1.elapsed() >= Duration::from_millis(TURN_WAIT_MS) {
                    let _ = self.coming.compare_exchange(coming, 0, Ordering::SeqCst, Ordering::SeqCst);
                    return turn;
                }
            }
            std::thread::sleep(Duration::from_micros(200));
        }
    }
    fn try_turn(&self) -> Option<Turn<'_>> {
        match self.hands.try_lock() {
            Ok(_hands) => Some(Turn { state: self, _hands }),
            Err(TryLockError::Poisoned(e)) => Some(Turn { state: self, _hands: e.into_inner() }),
            Err(TryLockError::WouldBlock) => None,
        }
    }
    fn sending(&self) -> MutexGuard<'_, Sending> {
        self.sending.lock().unwrap_or_else(|e| e.into_inner())
    }
    /// Record `number` of the orchestrator's comes by, or is `done`: the hooks of the other
    /// programs have answered too. Until then it is still to come, since this hook can be asked
    /// about a click before they have. Whether it is late.
    fn is_late(&self, number: u32, done: bool) -> bool {
        let mut sending = self.sending();
        sending.heard |= up_to(sending.first, number);
        // Together with those before it that did not come by: another program has kept them.
        // SAFETY: as in `sends`.
        let of = |r: &INPUT| (unsafe { r.Anonymous.ki.dwExtraInfo } >> NUMBER_SHIFT) as u32;
        while sending.left.front().is_some_and(|r| up_to(of(r), number) && (done || of(r) != number)) {
            sending.left.pop_front();
        }
        up_to(number, sending.late)
    }
    /// Takes what the orchestrator has not sent yet; from here on it is late. None when it is
    /// not sending, or has not said what.
    fn finish_sending(&self) -> Option<Vec<INPUT>> {
        let mut sending = self.sending();
        if !sending.open {
            return None;
        }
        sending.late = sending.last;
        let mut left: Vec<INPUT> = sending.left.drain(..).collect();
        // SAFETY: as in `sends`.
        left.iter_mut().for_each(|r| unsafe { r.Anonymous.ki.dwExtraInfo &= u32::MAX as usize });
        Some(left)
    }
    /// Whether the captured character `number` is still to be typed again. Then it has to be
    /// typed, or given up, in this turn: nobody else will.
    pub fn claim(&self, _turn: &Turn, number: u64) -> bool {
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
    /// goes straight to the app and would overtake it. Or an undo was asked for, which the
    /// capture goes on for.
    pub fn end_capture(&self, replayed: u64) -> bool {
        let over = |g| captured_in(g) == replayed && g & UNDO_ASKED == 0;
        self.gate
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |g| over(g).then_some(g & !CAPTURING))
            .is_ok()
    }
    /// The orchestrator is done with the undo, or finds that there is none. From here on it ends
    /// the capture as usual.
    pub fn take_undo(&self) {
        self.gate.fetch_and(!UNDO_ASKED, Ordering::SeqCst);
    }
    /// Turns capture off in any case, and returns the number of the last captured character.
    pub fn give_up_capture(&self) -> u64 {
        captured_in(self.gate.fetch_and(!(CAPTURING | UNDO_ASKED), Ordering::SeqCst))
    }
    /// Ends the capture from the hook thread. Returns the number of the last captured
    /// character that was typed again; those after it are now the caller's.
    fn take_over(&self, first: &First) -> u64 {
        // Counted as input that reached the app, which stops an edit that is half done.
        self.pass(Some(first));
        let last = self.give_up_capture();
        self.typed.fetch_max(last, Ordering::SeqCst)
    }
    /// Holds the keys typed after the one that asked for an undo, so that they come after it.
    fn hold_for_undo(&self) {
        self.withdraw_undo();
        self.keep_hold();
        self.gate.fetch_or(CAPTURING | UNDO_ASKED, Ordering::SeqCst);
    }
    /// An undo was asked for and is not over.
    fn undoing(&self) -> bool {
        self.gate.load(Ordering::SeqCst) & UNDO_ASKED != 0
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
    /// Counts one key or click that goes through to the app and returns its number. While keys
    /// are held that is done before the orchestrator can have its next turn: hence `_first`.
    fn pass(&self, _first: Option<&First>) -> u64 {
        passed_in(self.gate.fetch_add(ONE_PASSED, Ordering::SeqCst)) + 1
    }
    /// Counts a text key of `chars` characters, which capture swallows while it is on, if the
    /// key is typed into the window it is on for (`here`).
    fn take(&self, chars: usize, here: bool) -> Taken {
        let held = |g| here && g & CAPTURING != 0;
        let counted = |g| if held(g) { g + chars as u64 * ONE_CAPTURED } else { g + ONE_PASSED };
        let before = self.gate.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |g| Some(counted(g)));
        let g = before.unwrap_or_else(|g| g);
        if held(g) {
            Taken::Captured(captured_in(g) + 1)
        } else {
            Taken::Passed(passed_in(g) + 1)
        }
    }
}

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

/// Install the hook on a new thread. `report` is called there with each event and how many keys
/// and clicks had reached the app when it happened, its own key included when that went through
/// ([`SwallowState::passed`]). It must not block. `type_keys` types held keys again, as long as
/// the window it is given is in front
/// ('\u{8}' is Backspace, '\n' is Enter, '\t' is Tab) when the orchestrator is stuck, or when something else
/// is about to overtake them. It is called on the hook thread, also from inside a hook, and
/// should be done in the time it is given.
pub fn start(
    report: impl Fn(u64, HookEvent) + Send + 'static,
    swallow: Arc<SwallowState>,
    type_keys: impl Fn(&str, isize, Duration) + Send + 'static,
) -> anyhow::Result<HookHandle> {
    // Pin the shared clock origin before the first key can arrive.
    let _ = now_ms();

    let (ready_tx, ready_rx) = mpsc::channel::<Result<u32, String>>();
    let join = std::thread::Builder::new()
        .name("cc-hook".into())
        .spawn(move || hook_thread(|| Router::new(report, swallow, type_keys, answer_the_hook), ready_tx))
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
/// - Ctrl+Alt+Right: `Sentence`, swallowed, where a sentence can be asked for.
/// - Any other Alt combination (Alt+Tab, Alt+Left, Alt+F4 ...): `Other(vk)`, never swallowed.
/// - Ctrl+Tab: `CtrlTab`, swallowed only while a sentence is on show. For a single word there is
///   Tab, and Ctrl+Tab stays the browser's.
/// - Ctrl+Left / Right / Backspace / Home / End / Up / Down / PgUp / PgDn move the caret or
///   delete by word, which the shadow buffer cannot model: `Nav`, never swallowed.
///   Every other Ctrl combination is `Other(vk)`, never swallowed.
/// - Tab / Esc: swallowed only while something is left of a ghost. With Shift they are the
///   app's: Tab then goes back to the field before.
/// - Left / Backspace: inside the revert window they are swallowed and reported as
///   `RevertRequested`; otherwise plain `Left` / `Backspace`, passed through.
/// - Ctrl+Z alone: `AppUndo`, passed through.
fn decide(p: &Press, ours: Ours) -> (HookEvent, bool) {
    use HookEvent as E;

    let Ours { ghost, sentence, asks, in_revert_window, undo } = ours;
    let &Press { vk, ctrl, alt, .. } = p;
    let ghost = if p.shift || p.win { 0 } else { ghost };
    if ctrl && alt && vk == vk::Z && undo {
        return (E::RevertRequested, true);
    }
    if ctrl && alt && vk == vk::RIGHT && asks && !p.shift && !p.win {
        return (E::Sentence, true);
    }
    if alt {
        return (E::Other(vk), false);
    }
    if ctrl {
        return match vk {
            vk::TAB if sentence => (E::CtrlTab(ghost), ghost != 0),
            vk::TAB => (E::CtrlTab(0), false),
            vk::BACK | vk::LEFT | vk::RIGHT | vk::HOME | vk::END | vk::UP | vk::DOWN
            | vk::PRIOR | vk::NEXT => (E::Nav, false),
            vk::Z if !p.shift && !p.win => (E::AppUndo, false),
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
        vk::TAB => (E::Tab(ghost), ghost != 0),
        vk::ESCAPE => (E::Esc(ghost), ghost != 0),
        vk::HOME | vk::END | vk::UP | vk::DOWN | vk::PRIOR | vk::NEXT => (E::Nav, false),
        _ => (E::Other(vk), false),
    }
}

/// Which keys belong to this program at the moment.
#[derive(Debug, Clone, Copy, Default)]
struct Ours {
    /// `Field::on_show`.
    ghost: u64,
    sentence: bool,
    asks: bool,
    in_revert_window: bool,
    undo: bool,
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
    pub shift: bool,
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

/// What is known of Caps Lock. Windows' own key state does not know it when another program
/// swallows the key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Caps {
    Up,
    /// Held; the time of the last key event since.
    Held(u64),
    /// Its press may have been missed, before this time.
    Unknown(u64),
}

/// A captured character that may still have to be typed again.
#[derive(Debug, Clone, Copy)]
struct Held {
    c: char,
    number: u64,
    window: isize,
}

/// Decides what becomes of each key and click, and reports it to the orchestrator.
pub struct Router {
    report: Box<dyn Fn(u64, HookEvent)>,
    swallow: Arc<SwallowState>,
    type_keys: Box<dyn Fn(&str, isize, Duration)>,
    /// Lets the orchestrator go on, see `go_first`.
    let_go_on: fn(),
    /// Sends records and tells whether they went in.
    send: Box<dyn Fn(&[INPUT]) -> bool>,
    /// The left and the right Ctrl and Shift are held, as the keyboard says. Windows' own key
    /// state also follows what cc-inject sends.
    really_held: [Cell<bool>; 4],
    caps: Cell<Caps>,
    /// The key that was taken from the app last, for as long as it is down, else 0: when it
    /// repeats, that is no second wish, and not for the app either.
    taken_down: Cell<u32>,
    /// The captured characters that the orchestrator has not typed yet, as far as is known.
    held: RefCell<VecDeque<Held>>,
    /// The key that went down last, 0 when it is up again, and how many went down.
    last_down: Cell<(u32, u32)>,
    /// How often in a row the keyboard hook could not be put back.
    failures: Cell<u32>,
}

impl Router {
    /// `report` and `type_keys`: see [`start`]. `let_go_on` is called again and again while the
    /// hook waits for the orchestrator.
    pub fn new(
        report: impl Fn(u64, HookEvent) + 'static,
        swallow: Arc<SwallowState>,
        type_keys: impl Fn(&str, isize, Duration) + 'static,
        let_go_on: fn(),
    ) -> Router {
        Router {
            report: Box::new(report),
            swallow,
            type_keys: Box::new(type_keys),
            let_go_on,
            send: Box::new(|records| {
                let sent = cc_inject::send_batch(records);
                sent.inspect_err(|e| log::warn!("cc-hook: the rest of an edit did not go in: {e:#}")).is_ok()
            }),
            really_held: Default::default(),
            caps: Cell::new(Caps::Up),
            taken_down: Cell::default(),
            held: RefCell::default(),
            last_down: Cell::default(),
            failures: Cell::default(),
        }
    }

    /// Whether the key is to be swallowed. `text` says what it types. `pointer_keys` says
    /// whether a program runs that steers the pointer with keys while Caps Lock is held; it
    /// is asked only when that may be so.
    pub fn press(&self, p: Press, pointer_keys: impl FnOnce() -> bool, text: impl FnOnce() -> Typed) -> bool {
        let state = &self.swallow;
        if is_modifier(p.vk) {
            let shift = matches!(p.vk, vk::SHIFT | vk::LSHIFT | vk::RSHIFT);
            let ctrl = matches!(p.vk, vk::CONTROL | vk::LCONTROL | vk::RCONTROL);
            // Giving the held keys back would stop an undo half way. They come out right with
            // Ctrl held too, see `cc_inject`.
            if shift || p.vk == vk::CAPITAL || (ctrl && state.undoing()) {
                // In the middle of what is just going in it would change the letters after it.
                drop(state.capturing().then(|| self.go_first()));
            } else {
                // With Ctrl, Alt or Win down, the held keys would become shortcuts.
                self.let_held_keys_go_first(p.window);
            }
            (self.report)(state.passed(), HookEvent::Other(p.vk));
            return false;
        }
        if self.may_steer(p.vk, p.now) && pointer_keys() {
            // Its keys are not text, and it may swallow them after us.
            let first = self.let_held_keys_go_first(p.window);
            self.unseen(first.as_ref());
            return false;
        }
        // The window first: the app turns these off before it names another window.
        let here = state.is_for(p.window);
        // Text keys (`decide` says Other), and Ctrl+Alt+Z in any case: Windows reports AltGr
        // that way, and AltGr+Z is a letter on some layouts (Polish).
        let altgr_z = p.vk == vk::Z && p.ctrl && p.alt && !p.win;
        let repeats = self.taken_down.get() == p.vk;
        if repeats && !altgr_z {
            return true;
        }
        let (ev, swallow, undo) = {
            let mut field = state.field();
            let ours = if here {
                Ours {
                    ghost: field.on_show(),
                    sentence: field.sentence,
                    asks: field.asks,
                    in_revert_window: p.now < state.revert_until_ms.load(Ordering::SeqCst),
                    undo: state.undo.load(Ordering::SeqCst),
                }
            } else {
                Ours::default()
            };
            let (ev, swallow) = decide(&p, ours);
            // With AltGr it may still be a letter.
            let undo = ev == HookEvent::RevertRequested;
            if swallow && !undo {
                field.take(&ev);
            }
            (ev, swallow, undo)
        };
        if swallow && !undo {
            self.taken_down.set(p.vk);
            state.withdraw_undo();
            (self.report)(state.passed(), ev);
            return true;
        }
        let typed = if altgr_z || (matches!(ev, HookEvent::Other(_)) && may_translate(p.ctrl, p.alt, p.win)) {
            text()
        } else {
            Typed::Nothing
        };
        if matches!(typed, Typed::Nothing) {
            if undo {
                if altgr_z {
                    self.taken_down.set(p.vk);
                }
                state.field().take(&ev);
                state.hold_for_undo();
                (self.report)(state.passed(), ev);
                return true;
            }
            if repeats {
                return true;
            }
        }
        state.withdraw_undo();
        let chars = match (&typed, &ev) {
            (Typed::Text(text), _) => &text.chars[..text.len],
            (Typed::Nothing, HookEvent::Backspace) => &['\u{8}'],
            (Typed::Nothing, HookEvent::Enter) => if p.shift { &[SHIFT_ENTER] } else { &['\n'] },
            // Held like a letter behind an undo: going ahead of it, it would call the undo off.
            (Typed::Nothing, HookEvent::Tab(0)) if !p.shift && !p.win && state.undoing() => &['\t'],
            _ => &[][..],
        };
        if chars.is_empty() {
            let first = self.let_held_keys_go_first(p.window);
            // The app composes a dead key with the next one, which the shadow cannot follow,
            // so the orchestrator is told an unknown key went through.
            let ev = if matches!(typed, Typed::Dead) { HookEvent::Other(p.vk) } else { ev };
            let seq = state.pass(first.as_ref());
            state.field().leave();
            (self.report)(seq, ev);
            return false;
        }
        let taken = state.take(chars.len(), here);
        {
            // Counted first, see `tell`.
            let mut field = state.field();
            if here { chars.iter().for_each(|&c| field.typed(c)) } else { field.leave() }
        }
        match taken {
            Taken::Captured(first) => {
                chars.iter().zip(first..).for_each(|(&c, number)| self.captured(Held { c, number, window: p.window }));
                true
            }
            Taken::Passed(seq) => {
                if matches!(typed, Typed::Text(_)) {
                    chars.iter().for_each(|&c| (self.report)(seq, HookEvent::Char(c)));
                } else {
                    (self.report)(seq, ev);
                }
                false
            }
        }
    }

    fn captured(&self, key: Held) {
        let typed = self.swallow.typed.load(Ordering::SeqCst);
        let mut held = self.held.borrow_mut();
        held.retain(|k| k.number > typed);
        held.push_back(key);
        drop(held);
        (self.report)(self.swallow.passed(), HookEvent::Captured(key.c, key.number, key.window));
    }

    /// Something is about to pass that moves the caret or the focus, or that keys must not come
    /// after. Sends what is left of the edit that is just going in, and then the keys that are
    /// held, so that they still go where they were typed. The caller needs what it gets to count
    /// what passes (`SwallowState::pass`).
    fn let_held_keys_go_first(&self, window: isize) -> Option<First<'_>> {
        if !self.swallow.capturing() {
            return None;
        }
        let Some(first) = self.go_first() else {
            log::warn!("cc-hook: a key or click passes ahead of held keys, the app is stuck typing");
            return None;
        };
        let typed = self.swallow.typed.load(Ordering::SeqCst);
        if self.held.borrow().iter().any(|k| k.number > typed) {
            self.type_held_keys(&first, window);
        }
        Some(first)
    }

    /// On the hook thread, with an event waiting. The orchestrator can have its turn and not yet
    /// have said what it sends; while it is waited for, this thread has to answer the hook, which
    /// `let_go_on` does. None when it takes too long.
    fn go_first(&self) -> Option<First<'_>> {
        let begun = Instant::now();
        let _waiting = Waiting::begin(&self.swallow.waiting);
        loop {
            let _turn = self.swallow.try_turn();
            if _turn.is_some() {
                return Some(First { _turn, _waiting, begun });
            }
            if let Some(left) = self.swallow.finish_sending() {
                let first = First { _turn, _waiting, begun };
                if !left.is_empty() {
                    #[cfg(test)]
                    tests::FINISHED.fetch_add(1, Ordering::SeqCst);
                    if !(self.send)(&left) {
                        // The orchestrator takes the edit for done.
                        self.unseen(Some(&first));
                    }
                }
                return Some(first);
            }
            if begun.elapsed().as_millis() as u64 >= TURN_WAIT_MS {
                return None;
            }
            (self.let_go_on)();
        }
    }

    /// Types the held keys again when the orchestrator holds them and is stuck. Returns how
    /// many, None when it is not stuck.
    pub fn free_stuck_keys(&self, now: u64, window: isize) -> Option<usize> {
        let state = &self.swallow;
        let deadline = state.hold_until_ms.load(Ordering::SeqCst);
        if !state.capturing() || now <= deadline {
            return None;
        }
        let (_waiting, begun) = (Waiting::begin(&state.waiting), Instant::now());
        let Some(turn) = state.try_turn() else {
            // Stuck in the middle of sending a key. Nothing can be typed again as long as that
            // is so, but the keyboard must not stay dead.
            if now > deadline + 3 * HOLD_MS {
                state.give_up_capture();
                self.unseen(None);
                log::warn!("cc-hook: the app is stuck typing; keys are no longer held");
            }
            return None;
        };
        // Once more: it may have gone on before this turn.
        let stuck = state.capturing() && now > state.hold_until_ms.load(Ordering::SeqCst);
        stuck.then(|| self.type_held_keys(&First { _turn: Some(turn), _waiting, begun }, window))
    }

    fn type_held_keys(&self, first: &First, window: isize) -> usize {
        let typed = self.swallow.take_over(first);
        let held = self.held.take();
        // Its text is not known to the orchestrator from here on.
        (self.report)(self.swallow.passed(), HookEvent::Unseen);
        let (here, elsewhere): (Vec<Held>, Vec<Held>) =
            held.into_iter().filter(|k| k.number > typed).partition(|k| k.window == window);
        if !elsewhere.is_empty() {
            log::warn!("cc-hook: {} held keys dropped, their window is no longer in front", elsewhere.len());
        }
        if !here.is_empty() {
            let time = Duration::from_millis(HOOK_MS).saturating_sub(first.begun.elapsed());
            (self.type_keys)(&here.iter().map(|k| k.c).collect::<String>(), window, time);
        }
        here.len()
    }

    /// Another program's key. It reaches the app like the user's.
    pub fn foreign(&self, vk: u32) {
        if !is_modifier(vk) {
            self.unseen(None);
        }
    }

    /// `window`: the one in front before the click does anything.
    pub fn click(&self, window: isize) {
        let first = self.let_held_keys_go_first(window);
        let seq = self.swallow.pass(first.as_ref());
        self.swallow.field().leave();
        self.swallow.withdraw_undo();
        (self.report)(seq, HookEvent::Click);
    }

    pub fn wheel(&self) {
        // At once: a Tab that comes before the orchestrator knows is the app's.
        self.swallow.field().take(&HookEvent::Wheel);
        (self.report)(self.swallow.passed(), HookEvent::Wheel);
    }

    /// Input went to the app that cannot be followed.
    fn unseen(&self, first: Option<&First>) {
        let seq = self.swallow.pass(first);
        self.swallow.field().leave();
        self.swallow.withdraw_undo();
        (self.report)(seq, HookEvent::Unseen);
    }

    /// Any key event of the user, down or up, before [`Router::press`].
    pub fn follow(&self, vk: u32, down: bool, now: u64) {
        let (last, presses) = self.last_down.get();
        // One that another program swallows repeats too, and must not be awaited each time.
        if !(down && vk == last) {
            let presses = presses.wrapping_add(1);
            self.last_down.set((if down { vk } else { 0 }, presses));
            // The keys of the user come one after the other, so the one before has arrived. This
            // is said before the look at the capture in `press`, so the orchestrator either has
            // it seen or is seen capturing.
            let coming = if down && is_modifier(vk) { u64::from(presses) << 32 | u64::from(vk) } else { 0 };
            self.swallow.coming.store(coming, Ordering::SeqCst);
        }
        if down != (vk == self.taken_down.get()) {
            // Let go of, or another one was pressed.
            self.taken_down.set(0);
        }
        self.caps.set(match self.caps.get() {
            _ if vk == vk::CAPITAL => if down { Caps::Held(now) } else { Caps::Up },
            Caps::Held(at) if now.saturating_sub(at) <= CAPS_SILENT_MS => Caps::Held(now),
            Caps::Unknown(since) if now.saturating_sub(since) <= CAPS_SILENT_MS => Caps::Unknown(since),
            _ => Caps::Up,
        });
    }

    /// The hooks were not called for a while, or never yet.
    pub fn lost_track(&self, now: u64) {
        self.caps.set(Caps::Unknown(now));
        self.last_down.set((0, self.last_down.get().1));
        self.taken_down.set(0);
    }

    /// The hooks were put back, or were to be: `keyboard` tells whether that one is there. If
    /// not, the next look tries again, but after a second only as often as `Watch` says.
    fn start_over(&self, now: u64, keyboard: bool) {
        self.lost_track(now);
        self.unseen(None);
        self.failures.set(if keyboard { 0 } else { self.failures.get() + 1 });
        if keyboard || self.failures.get() * LOOK_EVERY_MS >= 1000 {
            self.failures.set(0);
            self.swallow.unheard.store(false, Ordering::SeqCst);
        }
    }

    /// Whether the key steers the pointer if pointer keys are in use. While it is not known whether
    /// Caps Lock is held, that is assumed of the letters that are usual for it.
    fn may_steer(&self, vk: u32, now: u64) -> bool {
        const POINTER_KEYS: &[u8] = b"DEFRSW";
        let fresh = |at: u64| now.saturating_sub(at) <= CAPS_SILENT_MS;
        match self.caps.get() {
            Caps::Up => false,
            Caps::Held(at) => fresh(at),
            Caps::Unknown(since) => fresh(since) && POINTER_KEYS.iter().any(|k| u32::from(*k) == vk),
        }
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

/// `ToUnicodeEx` wFlags bit 2: do not change the keyboard (dead-key) state (Windows 10 1607+).
const TOUNICODE_NO_STATE_CHANGE: u32 = 0x4;

thread_local! {
    /// Low-level hook procedures run on the thread that installed the hook, so per-thread
    /// state needs no locking.
    static CTX: RefCell<Option<Router>> = const { RefCell::new(None) };
    static CALLS: Cell<Calls> = const { Cell::new(Calls { tick: 0, keys: 0 }) };
}

/// A hook installed on this thread.
struct Hook(HHOOK);

impl Hook {
    fn keyboard() -> windows::core::Result<Hook> {
        Hook::install(WH_KEYBOARD_LL, hook_proc)
    }

    fn mouse() -> windows::core::Result<Hook> {
        Hook::install(WH_MOUSE_LL, mouse_proc)
    }

    fn install(
        kind: WINDOWS_HOOK_ID,
        procedure: unsafe extern "system" fn(i32, WPARAM, LPARAM) -> LRESULT,
    ) -> windows::core::Result<Hook> {
        // SAFETY: plain Win32 calls; the procedures live as long as the module.
        unsafe {
            let module = HINSTANCE(GetModuleHandleW(None)?.0);
            SetWindowsHookExW(kind, Some(procedure), module, 0).map(Hook)
        }
    }
}

impl Drop for Hook {
    fn drop(&mut self) {
        // SAFETY: a handle from SetWindowsHookExW, given up here. It fails for a hook that
        // Windows has dropped itself.
        if let Err(e) = unsafe { UnhookWindowsHookEx(self.0) } {
            log::debug!("cc-hook: UnhookWindowsHookEx failed: {e}");
        }
    }
}

struct Hooks {
    keyboard: Hook,
    mouse: Option<Hook>,
}

impl Hooks {
    fn install() -> windows::core::Result<Hooks> {
        let keyboard = Hook::keyboard()?;
        let mouse = Hook::mouse()
            .inspect_err(|e| log::warn!("cc-hook: mouse hook not installed, clicks go unnoticed: {e}"))
            .ok();
        Ok(Hooks { keyboard, mouse })
    }

    /// Installs both anew. A new one is in place before the old one goes, and no call comes in
    /// between, so no key is missed or seen twice. An old one stays when there is no new one.
    fn put_back(&mut self) {
        log::info!("cc-hook: input went by without a call; installing the hooks again");
        let keyboard = Hook::keyboard()
            .map(|new| self.keyboard = new)
            .inspect_err(|e| log::warn!("cc-hook: the keyboard hook could not be installed again: {e}"));
        match Hook::mouse() {
            Ok(new) => self.mouse = Some(new),
            Err(e) => log::warn!("cc-hook: the mouse hook could not be installed again: {e}"),
        }
        with_router(|router| router.start_over(now_ms(), keyboard.is_ok()));
    }
}

fn with_router<T>(f: impl FnOnce(&Router) -> T) -> Option<T> {
    CTX.with(|cell| cell.try_borrow().ok()?.as_ref().map(f))
}

/// Answers the hook for the keys that another thread is sending, from inside a call of the hook.
/// No event of the user comes in meanwhile: Windows waits for this call.
fn answer_the_hook() {
    let mut msg = MSG::default();
    // SAFETY: plain Win32 call; it runs the hook procedures and leaves the queue as it is.
    let _ = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE | PM_QS_SENDMESSAGE) };
    std::thread::sleep(Duration::from_micros(200));
}

fn front_window() -> isize {
    // SAFETY: GetForegroundWindow has no preconditions.
    unsafe { GetForegroundWindow() }.0 as isize
}

fn hook_thread(router: impl FnOnce() -> Router, ready: mpsc::Sender<Result<u32, String>>) {
    let router = router();
    router.lost_track(now_ms());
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
            log::warn!("cc-hook: no timer: a dropped hook goes unnoticed, and keys held by a stuck app are not given back");
        }
        let _ = ready.send(Ok(GetCurrentThreadId()));

        // The hook procedures are invoked from inside GetMessageW, so none of them runs while
        // the timer is handled, except for keys sent there. 0 = WM_QUIT, -1 = error.
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            if msg.message == WM_TIMER {
                if let Some(Some(keys)) = with_router(|router| router.free_stuck_keys(now_ms(), front_window())) {
                    log::warn!("cc-hook: the app did not go on; {keys} held keys given back");
                }
                let unheard = with_router(|router| router.swallow.unheard.load(Ordering::SeqCst)) == Some(true);
                if watch.look(now_ms(), last_input(), CALLS.get()) || unheard {
                    hooks.put_back();
                }
            }
        }
    }
    CTX.with(|c| *c.borrow_mut() = None);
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
        // SAFETY: forwarding the unchanged arguments; no locks or borrows are held here.
        let answer = unsafe { CallNextHookEx(None, code, wparam, lparam) };
        // A click can have come by meanwhile, ahead of which this key was sent once more.
        return if is_late(kb, true) { LRESULT(1) } else { answer };
    }
    // SAFETY: as above.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// Reports button presses and turns of the wheel; moves pass unreported.
unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        note_call(false);
        match wparam.0 as u32 {
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN => drop(with_router(|r| r.click(front_window()))),
            WM_MOUSEWHEEL | WM_MOUSEHWHEEL => drop(with_router(Router::wheel)),
            _ => {}
        }
    }
    // SAFETY: forwarding the unchanged arguments; no locks or borrows are held here.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

fn accept_injected() -> bool {
    static FLAG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FLAG.get_or_init(|| std::env::var_os("CC_ACCEPT_INJECTED").is_some_and(|v| v == "1"))
}

/// Whether it is a key of the orchestrator's that the hook thread has sent in its place.
fn is_late(kb: &KBDLLHOOKSTRUCT, done: bool) -> bool {
    let number = own_key(kb.dwExtraInfo).map_or(0, |(number, _)| number);
    number != 0 && with_router(|router| router.swallow.is_late(number, done)) == Some(true)
}

/// Returns `true` when the key must be swallowed.
fn handle_key(msg: u32, kb: &KBDLLHOOKSTRUCT) -> bool {
    let down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
    if is_late(kb, false) {
        return true;
    }
    let own = own_key(kb.dwExtraInfo);
    let tag = own.map(|(_, tag)| tag);
    if let Some(held) = follow_held(kb.vkCode, tag, down) {
        // Keys reach this procedure in the order they happen, so this is the place to tell
        // whether the user let go of it before it was put back down. It would stay down.
        return !held;
    }
    if own.is_some() {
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
        router.follow(vk, down, now);
        if !down {
            return false;
        }
        let press = Press {
            vk,
            ctrl: key_down(vk::CONTROL),
            alt: key_down(vk::MENU),
            win: key_down(vk::LWIN) || key_down(vk::RWIN),
            shift: key_down(vk::SHIFT),
            window: front_window(),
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

/// Notes whether the user holds Ctrl and Shift. For one that cc-inject puts back down, returns
/// whether the user still does.
fn follow_held(vk: u32, tag: Option<usize>, down: bool) -> Option<bool> {
    let side = match vk {
        vk::CONTROL | vk::LCONTROL => 0,
        vk::RCONTROL => 1,
        vk::SHIFT | vk::LSHIFT => 2,
        vk::RSHIFT => 3,
        _ => return None,
    };
    CTX.with(|cell| {
        let guard = cell.try_borrow().ok()?;
        let held = &guard.as_ref()?.really_held[side];
        match tag {
            Some(BACK_TAG) => return Some(held.get()),
            Some(_) => {}
            None => held.set(down),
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

    /// How many edits the hook thread finished.
    pub(super) static FINISHED: AtomicU64 = AtomicU64::new(0);
    /// The longest that it kept a key or click waiting.
    pub(super) static LONGEST_MS: AtomicU64 = AtomicU64::new(0);

    // ---- decide ----

    fn d(vk: u32, ctrl: bool, alt: bool, ghost: bool, revert: bool) -> (Option<E>, bool) {
        let ours = Ours { ghost: ghost.into(), sentence: true, asks: false, in_revert_window: revert, undo: true };
        let (event, swallow) = decide(&Press { vk, ctrl, alt, ..press(vk, 0) }, ours);
        (Some(event), swallow)
    }

    #[test]
    fn tab_swallowed_only_when_ghost_visible() {
        assert_eq!(d(vk::TAB, false, false, true, false), (Some(E::Tab(1)), true));
        assert_eq!(d(vk::TAB, false, false, false, false), (Some(E::Tab(0)), false));
    }

    #[test]
    fn ctrl_tab_swallowed_only_when_ghost_visible() {
        assert_eq!(d(vk::TAB, true, false, true, false), (Some(E::CtrlTab(1)), true));
        assert_eq!(d(vk::TAB, true, false, false, false), (Some(E::CtrlTab(0)), false));
    }

    #[test]
    fn ctrl_tab_is_the_browsers_while_only_a_word_is_on_show() {
        let word = Ours { ghost: 1, ..Ours::default() };
        assert_eq!(decide(&Press { ctrl: true, ..press(vk::TAB, 0) }, word), (E::CtrlTab(0), false));
        assert_eq!(decide(&press(vk::TAB, 0), word), (E::Tab(1), true));
    }

    #[test]
    fn tab_with_shift_goes_to_the_app() {
        let ours = Ours { ghost: 1, sentence: true, ..Ours::default() };
        let back = Press { shift: true, ..press(vk::TAB, 0) };
        assert_eq!(decide(&back, ours), (E::Tab(0), false));
        assert_eq!(decide(&Press { ctrl: true, ..back }, ours), (E::CtrlTab(0), false));
    }

    #[test]
    fn ctrl_alt_right_asks_for_a_sentence_only_where_there_can_be_one() {
        let asks = Ours { asks: true, ..Ours::default() };
        let key = altgr(vk::RIGHT);
        assert_eq!(decide(&key, asks), (E::Sentence, true));
        assert_eq!(decide(&key, Ours::default()), (E::Other(vk::RIGHT), false));
        for other in [Press { shift: true, ..key }, Press { win: true, ..key }, Press { ctrl: false, ..key }] {
            assert_eq!(decide(&other, asks), (E::Other(vk::RIGHT), false), "{other:?}");
        }
        assert_eq!(decide(&Press { alt: false, ..key }, asks), (E::Nav, false));
    }

    #[test]
    fn esc_swallowed_only_when_ghost_visible() {
        assert_eq!(d(vk::ESCAPE, false, false, true, false), (Some(E::Esc(1)), true));
        assert_eq!(d(vk::ESCAPE, false, false, false, false), (Some(E::Esc(0)), false));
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
        assert_eq!(d(vk::TAB, false, false, false, true), (Some(E::Tab(0)), false));
        assert_eq!(d(vk::ESCAPE, false, false, false, true), (Some(E::Esc(0)), false));
    }

    #[test]
    fn ghost_and_revert_together() {
        assert_eq!(d(vk::TAB, false, false, true, true), (Some(E::Tab(1)), true));
        assert_eq!(d(vk::LEFT, false, false, true, true), (Some(E::RevertRequested), true));
    }

    #[test]
    fn ctrl_alt_z_undoes_only_when_there_is_something_to_undo() {
        for (ghost, revert) in [(false, false), (false, true), (true, false), (true, true)] {
            let ours = |undo| Ours { ghost: ghost.into(), in_revert_window: revert, undo, ..Ours::default() };
            assert_eq!(decide(&altgr(vk::Z), ours(true)), (E::RevertRequested, true));
            assert_eq!(decide(&altgr(vk::Z), ours(false)), (E::Other(vk::Z), false));
        }
    }

    #[test]
    fn z_with_only_one_of_ctrl_alt_is_not_a_revert() {
        assert_eq!(d(vk::Z, true, false, false, false), (Some(E::AppUndo), false));
        let ctrl_z = Press { ctrl: true, ..press(vk::Z, 0) };
        for other in [Press { shift: true, ..ctrl_z }, Press { win: true, ..ctrl_z }] {
            assert_eq!(decide(&other, Ours::default()), (E::Other(vk::Z), false), "{other:?}");
        }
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
        std::thread::sleep(Duration::from_millis(15));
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

    type Stamped = (u64, HookEvent);

    /// Drops the event when the channel is full.
    fn sends(tx: crossbeam_channel::Sender<Stamped>) -> impl Fn(u64, HookEvent) {
        move |seq, ev| drop(tx.try_send((seq, ev)))
    }

    impl SwallowState {
        /// A ghost is on show, and the orchestrator knows of everything so far.
        fn shows(&self, number: u64, sentence: bool, left: &str) {
            assert!(self.arm_tab(number, sentence, left, self.seen()));
        }
    }

    fn install_ctx() -> (crossbeam_channel::Receiver<Stamped>, Arc<SwallowState>) {
        let (tx, rx) = crossbeam_channel::bounded(16);
        let swallow = Arc::new(SwallowState::default());
        CTX.with(|c| *c.borrow_mut() = Some(Router::new(sends(tx), swallow.clone(), |_, _, _| {}, std::thread::yield_now)));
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

    fn captured(event: Result<Stamped, crossbeam_channel::TryRecvError>) -> (u64, char, u64) {
        match event {
            Ok((seq, E::Captured(c, number, _))) => (seq, c, number),
            other => panic!("{other:?}"),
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
        assert_eq!(rx.try_recv(), Ok((1, E::Tab(0))), "a Tab that reaches the app is counted");
        const WM_KEYUP: u32 = 0x0101;
        for (number, down) in [(7, WM_KEYDOWN), (8, WM_SYSKEYDOWN)] {
            swallow.shows(number, true, "brown fox");
            assert!(feed(down, &k));
            assert_eq!(rx.try_recv(), Ok((1, E::Tab(number))));
            assert!(feed(down, &k), "it repeats while it is held down");
            assert!(rx.try_recv().is_err());
            assert!(!feed(WM_KEYUP, &k));
        }
        assert!(!feed(WM_KEYDOWN, &k));
        assert_eq!(rx.try_recv(), Ok((2, E::Tab(0))), "all of it is taken, so this one is the app's");
    }

    #[test]
    fn proc_revert_window_swallows_left_and_backspace() {
        let (rx, swallow) = install_ctx();
        let left = kb(vk::LEFT, 0, 0);
        let back = kb(vk::BACK, 0, 0);
        for key in [&left, &back] {
            swallow.offer_undo(now_ms() + 60_000);
            assert!(feed(WM_KEYDOWN, key));
            assert_eq!(rx.try_recv(), Ok((0, E::RevertRequested)));
            assert!(swallow.capturing(), "what comes next has to wait for the undo");
            swallow.take_undo();
            assert!(swallow.end_capture(0));
        }
        assert!(!feed(WM_KEYDOWN, &left));
        assert_eq!(rx.try_recv(), Ok((1, E::Left)));
        assert!(!feed(WM_KEYDOWN, &back));
        assert_eq!(rx.try_recv(), Ok((2, E::Backspace)));
    }

    #[test]
    fn proc_keys_in_another_window_are_let_through() {
        let (rx, swallow) = install_ctx();
        swallow.set_window(-1); // no window has this handle, so another one is in front
        swallow.shows(1, true, "brown fox");
        for (n, (key, event)) in [(vk::TAB, E::Tab(0)), (vk::ESCAPE, E::Esc(0)), (vk::BACK, E::Backspace), (vk::LEFT, E::Left)].into_iter().enumerate() {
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
        assert_eq!(captured(rx.try_recv()), (0, '\u{8}', 1));
        assert!(feed(WM_KEYDOWN, &packet('a')));
        assert_eq!(captured(rx.try_recv()), (0, 'a', 2));
        assert_eq!(swallow.captured(), 2);
        assert!(!feed(WM_KEYDOWN, &kb(vk::SHIFT, 0, 0)));
        assert_eq!((swallow.passed(), swallow.capturing()), (0, true), "a modifier alone changes nothing");
        assert!(rx.try_recv().is_ok());
        assert!(!feed(WM_KEYDOWN, &kb(vk::DOWN, 0, 0)));
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [(1, E::Unseen), (2, E::Nav)], "the held keys went first");
        assert!(!swallow.capturing());
        assert!(!feed(WM_KEYDOWN, &kb(vk::DOWN, 0, 0)));
        assert_eq!((swallow.captured(), swallow.passed()), (2, 3));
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
        assert_eq!([captured(rx.try_recv()), captured(rx.try_recv())], [(0, 'x', 1), (0, 'y', 2)]);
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
                    match state.take(1, true) {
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
    fn shift_goes_back_down_only_while_the_user_holds_it() {
        const WM_KEYUP: u32 = 0x0101;
        let _ctx = install_ctx();
        for (vk, other) in [(vk::LSHIFT, vk::RSHIFT), (vk::RSHIFT, vk::LCONTROL)] {
            let back = kb(vk, LLKHF_INJECTED.0, BACK_TAG);
            assert!(!feed(WM_KEYDOWN, &kb(vk, 0, 0)));
            assert!(!feed(WM_KEYUP, &kb(vk, LLKHF_INJECTED.0, INJECT_TAG)));
            assert!(!feed(WM_KEYDOWN, &back), "still held");
            assert!(feed(WM_KEYDOWN, &kb(other, LLKHF_INJECTED.0, BACK_TAG)), "the other one is not");
            assert!(!feed(WM_KEYUP, &kb(vk, 0, 0)));
            assert!(feed(WM_KEYDOWN, &back), "let go of meanwhile");
        }
    }

    #[test]
    fn ctrl_goes_back_down_only_while_the_user_holds_it() {
        const WM_KEYUP: u32 = 0x0101;
        let (_rx, swallow) = install_ctx();
        let ctrl = |extra| kb(vk::LCONTROL, if extra == 0 { 0 } else { LLKHF_INJECTED.0 }, extra);
        let back = ctrl(BACK_TAG);
        assert!(feed(WM_KEYDOWN, &back), "never held");
        assert!(!feed(WM_KEYDOWN, &ctrl(0)));
        assert!(!feed(WM_KEYUP, &ctrl(INJECT_TAG)));
        assert!(!feed(WM_KEYDOWN, &back), "our own release is not the user's");
        assert!(feed(WM_KEYDOWN, &kb(vk::RCONTROL, LLKHF_INJECTED.0, BACK_TAG)), "the other one");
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
        swallow.shows(1, true, "brown fox");
        let injected = kb(vk::TAB, LLKHF_INJECTED.0, 0);
        assert!(!feed(WM_KEYDOWN, &injected));
        assert_eq!(rx.try_recv(), Ok((1, E::Unseen)), "another program's key still reaches the app");
        let tagged = kb(vk::TAB, 0, INJECT_TAG);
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
        CTX.with(|c| *c.borrow_mut() = Some(Router::new(sends(tx), swallow.clone(), |_, _, _| {}, std::thread::yield_now)));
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
        swallow.shows(1, true, "brown fox");
        let k = kb(vk::TAB, 0, 0);
        let r = unsafe { hook_proc(-1, WPARAM(WM_KEYDOWN as usize), LPARAM(&k as *const _ as isize)) };
        assert_ne!(r.0, 1);
        assert!(rx.try_recv().is_err());
    }

    // ---- Router (no Windows calls at all) ----

    const HERE: isize = 7;
    const ELSEWHERE: isize = 8;

    /// A router and what it typed itself.
    struct Rig {
        router: Router,
        rx: crossbeam_channel::Receiver<Stamped>,
        swallow: Arc<SwallowState>,
        typed: std::rc::Rc<RefCell<String>>,
    }

    fn rig() -> Rig {
        let (tx, rx) = crossbeam_channel::unbounded();
        let swallow = Arc::new(SwallowState::default());
        swallow.set_window(HERE);
        let typed = std::rc::Rc::new(RefCell::new(String::new()));
        let type_keys = {
            let typed = typed.clone();
            move |keys: &str, _, _| typed.borrow_mut().push_str(keys)
        };
        let router = Router::new(sends(tx), swallow.clone(), type_keys, std::thread::yield_now);
        Rig { router, rx, swallow, typed }
    }

    impl Rig {
        fn key(&self, c: char) -> bool {
            self.router.press(press(0x41, 0), || false, move || Typed::Text(c.into()))
        }
        fn plain(&self, p: Press) -> bool {
            self.router.press(p, || false, || Typed::Nothing)
        }
        fn events(&self) -> Vec<Stamped> {
            self.rx.try_iter().collect()
        }
        fn typed(&self) -> String {
            self.typed.take()
        }
    }

    fn press(vk: u32, now: u64) -> Press {
        Press { vk, ctrl: false, alt: false, win: false, shift: false, window: HERE, now }
    }

    /// A modifier goes down, as `handle_key` has it.
    fn goes_down(router: &Router, vk: u32) {
        router.follow(vk, true, 0);
        assert!(!router.press(press(vk, 0), || false, || Typed::Nothing));
    }

    fn altgr(vk: u32) -> Press {
        Press { ctrl: true, alt: true, ..press(vk, 0) }
    }

    #[test]
    fn altgr_z_types_its_letter_even_after_a_fix() {
        let r = rig();
        let letter = || Typed::Text('\u{17c}'.into());
        assert!(!r.router.press(altgr(vk::Z), || false, letter));
        r.swallow.offer_undo(1000);
        assert!(!r.router.press(altgr(vk::Z), || false, letter), "a letter comes before the undo");
        assert_eq!(r.events(), [(1, E::Char('\u{17c}')), (2, E::Char('\u{17c}'))]);
    }

    #[test]
    fn ctrl_alt_z_reaches_the_app_when_there_is_nothing_to_undo() {
        let r = rig();
        let undo = || r.plain(altgr(vk::Z));
        assert!(!undo());
        r.swallow.offer_undo(0);
        assert!(undo(), "also after the time for Left and Backspace");
        assert!(undo(), "the key repeats");
        r.router.follow(vk::Z, false, 0);
        assert!(!undo(), "one fix, one undo");
        r.swallow.give_up_capture();
        r.swallow.offer_undo(0);
        assert!(!r.plain(press(vk::HOME, 0)));
        assert!(!undo(), "a key came in between");
        r.swallow.offer_undo(0);
        assert!(!r.plain(Press { window: ELSEWHERE, ..altgr(vk::Z) }), "another window");
        let events: Vec<_> = r.events().into_iter().map(|(_, e)| e).collect();
        let other = E::Other(vk::Z);
        assert_eq!(events, [other.clone(), E::RevertRequested, other.clone(), E::Nav, other.clone(), other]);
    }

    #[test]
    fn keys_after_an_undo_wait_for_it() {
        let r = rig();
        r.swallow.offer_undo(1000);
        assert!(r.plain(press(vk::BACK, 0)), "asks for the undo");
        assert!(r.plain(press(vk::BACK, 0)), "a Backspace that has to come after it");
        assert_eq!(r.events(), [(0, E::RevertRequested), (0, E::Captured('\u{8}', 1, HERE))]);
    }

    #[test]
    fn the_end_of_an_older_fix_does_not_end_the_hold_for_an_undo() {
        let r = rig();
        assert!(r.swallow.begin_capture(0));
        r.swallow.offer_undo(1000);
        assert!(r.plain(press(vk::BACK, 0)), "asks for the undo");
        assert!(!r.swallow.end_capture(0), "the fix before is over, the undo has not begun");
        assert!(r.plain(press(vk::BACK, 0)), "still held");
        r.swallow.take_undo();
        assert!(r.swallow.begin_capture(0) && r.swallow.end_capture(1));
    }

    #[test]
    fn letters_that_steer_the_pointer_are_neither_text_nor_captured() {
        const F: u32 = 0x46;
        let r = rig();
        let f = |now, runs| {
            r.router.follow(F, true, now);
            r.router.press(press(F, now), move || runs, || Typed::Text('f'.into()))
        };
        assert!(!f(0, true));
        r.router.follow(vk::CAPITAL, true, 10);
        assert!(!f(20, false), "Caps Lock is held, but no pointer keys are in use");
        assert!(r.swallow.begin_capture(2));
        assert!(!f(30, true), "not captured, or it would be typed later");
        assert_eq!(r.swallow.captured(), 0);
        r.swallow.give_up_capture();
        assert!(!f(30 + CAPS_SILENT_MS, true), "still held");
        assert!(!f(31 + 2 * CAPS_SILENT_MS, true), "the release was missed");
        r.router.follow(vk::CAPITAL, true, 50_000);
        r.router.follow(vk::CAPITAL, false, 50_010);
        assert!(!f(50_020, true));
        let text = |n| (n, E::Char('f'));
        assert_eq!(r.events(), [text(1), text(2), (3, E::Unseen), (4, E::Unseen), text(5), text(6)]);
    }

    #[test]
    fn hooks_put_back_while_caps_lock_is_held_do_not_take_its_letters_for_text() {
        let r = rig();
        let key = |vk: u32, now| {
            r.router.follow(vk, true, now);
            r.router.press(press(vk, now), || true, move || Typed::Text((vk as u8 as char).into()));
            r.events().pop().unwrap().1
        };
        // The other program has swallowed the press of Caps Lock while we were not called.
        r.router.lost_track(1000);
        assert_eq!(key(u32::from(b'F'), 1100), E::Unseen);
        assert_eq!(key(u32::from(b'A'), 1200), E::Char('A'), "not one of its keys");
        assert_eq!(key(u32::from(b'F'), 1001 + CAPS_SILENT_MS), E::Char('F'), "typing does not make this last");
        r.router.lost_track(50_000);
        r.router.follow(vk::CAPITAL, false, 50_100);
        assert_eq!(key(u32::from(b'F'), 50_200), E::Char('F'), "now it is known");
    }

    #[test]
    fn keys_held_for_an_app_that_is_stuck_are_given_back_once() {
        let r = rig();
        assert!(r.router.free_stuck_keys(u64::MAX, HERE).is_none(), "nothing is held");
        assert!(r.swallow.begin_capture(0));
        assert!(r.key('a') && r.key('b') && r.key('c') && r.plain(press(vk::BACK, 0)));
        assert!(r.router.free_stuck_keys(now_ms(), HERE).is_none(), "it has only just begun");
        let turn = r.swallow.turn();
        assert!(r.swallow.claim(&turn, 1));
        assert!(r.router.free_stuck_keys(now_ms() + HOLD_MS + 1, HERE).is_none(), "stuck before `a` is in: nothing may overtake it");
        drop(turn);
        assert_eq!(r.router.free_stuck_keys(now_ms() + HOLD_MS + 1, HERE), Some(3));
        assert_eq!(r.typed(), "bc\u{8}");
        let turn = r.swallow.turn();
        assert!(!r.swallow.claim(&turn, 2) && !r.swallow.claim(&turn, 4), "the app must not type them again");
        drop(turn);
        assert!(!r.swallow.capturing() && !r.key('d'));
        assert_eq!(r.swallow.passed(), 2, "an edit half done sees that it must stop");
        assert_eq!(r.events().last(), Some(&(2, E::Char('d'))));
        assert!(r.swallow.begin_capture(2) && r.key('e'));
        let turn = r.swallow.turn();
        assert!(r.swallow.claim(&turn, 5), "and all goes on as before");
        drop(turn);
        assert_eq!(r.router.free_stuck_keys(u64::MAX, HERE), Some(0));
    }

    #[test]
    fn holding_on_keeps_the_keys() {
        let r = rig();
        assert!(r.swallow.begin_capture(0));
        let begun = now_ms();
        std::thread::sleep(Duration::from_millis(30));
        r.swallow.keep_hold();
        assert!(r.router.free_stuck_keys(begun + HOLD_MS + 10, HERE).is_none());
        assert!(r.router.free_stuck_keys(now_ms() + HOLD_MS + 1, HERE).is_some());
    }

    #[test]
    fn held_keys_go_in_before_what_would_overtake_them() {
        let ctrl = |vk| Press { ctrl: true, ..press(vk, 0) };
        let passing: [(&str, &dyn Fn(&Rig)); 6] = [
            ("click", &|r| r.router.click(HERE)),
            ("Tab", &|r| assert!(!r.plain(press(vk::TAB, 0)))),
            ("Home", &|r| assert!(!r.plain(press(vk::HOME, 0)))),
            ("Ctrl going down", &|r| assert!(!r.plain(press(vk::LCONTROL, 0)))),
            ("Alt going down", &|r| assert!(!r.plain(press(vk::LMENU, 0)))),
            ("Ctrl+S", &|r| assert!(!r.plain(ctrl(0x53)))),
        ];
        for (name, pass) in passing {
            let r = rig();
            assert!(r.swallow.begin_capture(0) && r.key('x') && r.key('y'));
            assert!(r.plain(press(vk::SHIFT, 0)) || r.typed().is_empty(), "Shift overtakes nothing");
            pass(&r);
            assert_eq!(r.typed(), "xy", "{name}");
            assert!(!r.swallow.capturing(), "{name}");
            let turn = r.swallow.turn();
            assert!(!r.swallow.claim(&turn, 2), "{name}");
        }
    }

    #[test]
    fn held_keys_stay_with_their_window() {
        let r = rig();
        assert!(r.swallow.begin_capture(0) && r.key('x'));
        let there = Press { window: ELSEWHERE, ..press(0x41, 0) };
        assert!(!r.router.press(there, || false, || Typed::Text('y'.into())), "typed there, so not held");
        r.router.click(ELSEWHERE);
        assert_eq!(r.typed(), "", "x was not meant for that window");
        assert_eq!(r.router.free_stuck_keys(u64::MAX, ELSEWHERE), None);
    }

    #[test]
    fn a_tab_right_after_the_wheel_is_the_apps() {
        for take_away in [Router::wheel as fn(&Router), |r| r.click(HERE), |r| r.foreign(0x41)] {
            let r = rig();
            let seen = r.swallow.seen();
            r.swallow.shows(1, true, "brown fox");
            take_away(&r.router);
            assert!(!r.plain(press(vk::TAB, 0)));
            // The orchestrator has not heard of it yet and has just seen the picture painted.
            assert!(!r.swallow.arm_tab(2, true, "brown fox", seen));
            assert!(!r.plain(press(vk::TAB, 0)));
        }
    }

    #[test]
    fn a_key_is_taken_only_for_what_is_left_of_the_ghost() {
        let ctrl_tab = Press { ctrl: true, ..press(vk::TAB, 0) };
        // After the letters; whether the key is ours then.
        for (letters, tab) in [("", true), ("br", true), ("x", false), ("bx", false), ("brown", true), ("brown fox", false), ("b\u{8}", false)] {
            for held in [false, true] {
                let r = rig();
                r.swallow.shows(7, true, "brown fox");
                assert!(!held || r.swallow.begin_capture(0));
                for c in letters.chars() {
                    assert_eq!(if c == '\u{8}' { r.plain(press(vk::BACK, 0)) } else { r.key(c) }, held);
                }
                r.events();
                assert_eq!(r.plain(ctrl_tab), tab, "{letters:?}, held: {held}");
                assert_eq!(r.events().last().unwrap().1, E::CtrlTab(if tab { 7 } else { 0 }), "{letters:?}");
            }
        }
        // Word by word, and then the rest.
        let r = rig();
        let again = |p: Press| {
            r.router.follow(p.vk, true, 0);
            let ours = r.plain(p);
            r.router.follow(p.vk, false, 0);
            ours
        };
        r.swallow.shows(7, true, "brown fox jumps over");
        assert!(again(ctrl_tab) && !r.key('f') && again(ctrl_tab) && again(press(vk::TAB, 0)));
        assert!(!again(press(vk::TAB, 0)));
        r.swallow.shows(8, true, "brown ");
        assert!(again(ctrl_tab) && !again(ctrl_tab), "that was all");
        r.swallow.shows(9, false, "brown");
        assert!(again(press(vk::ESCAPE, 0)) && !again(press(vk::TAB, 0)), "put away");
        for (sentence, stays) in [(false, false), (true, true)] {
            r.swallow.shows(10, sentence, "brown fox");
            assert!(r.swallow.take_sentence_key(r.swallow.seen()));
            assert!(again(altgr(vk::RIGHT)));
            assert_eq!(again(press(vk::TAB, 0)), stays, "after the sentence key, sentence: {sentence}");
        }
        r.swallow.shows(11, false, "brown");
        r.swallow.offer_undo(1000);
        assert!(again(press(vk::BACK, 0)) && again(press(vk::TAB, 0)));
        assert!(matches!(r.events().last(), Some((_, E::Captured('\t', ..)))), "held behind the undo, and for the app");
        r.swallow.take_undo();
        assert!(!again(press(vk::TAB, 0)), "after the undo it goes to the app");
        r.swallow.shows(12, false, " ");
        assert!(!again(press(vk::TAB, 0)), "nothing to be seen");
    }

    #[test]
    fn what_the_keys_are_for_is_not_set_from_an_old_state() {
        let does: [fn(&Rig); 7] = [
            |r| { r.key('x'); },
            |r| assert!(r.swallow.begin_capture(0) && r.key('x')),
            |r| r.router.wheel(),
            |r| r.router.click(HERE),
            |r| { r.plain(press(vk::TAB, 0)); },
            |r| { r.plain(altgr(vk::RIGHT)); },
            |r| {
                r.swallow.offer_undo(1000);
                assert!(r.plain(press(vk::BACK, 0)));
            },
        ];
        for (n, act) in does.into_iter().enumerate() {
            let r = rig();
            r.swallow.shows(1, true, "brown fox");
            assert!(r.swallow.take_sentence_key(r.swallow.seen()));
            let seen = r.swallow.seen();
            act(&r);
            assert!(!r.swallow.arm_tab(2, true, "rown fox", seen), "{n}");
            assert!(!r.swallow.take_sentence_key(seen), "{n}");
            assert!(r.swallow.arm_tab(3, true, "rown fox", r.swallow.seen()), "{n}");
        }
    }

    #[test]
    fn a_sentence_can_be_asked_for_until_the_caret_may_be_elsewhere() {
        type Act = (&'static str, fn(&Rig));
        let away: [Act; 9] = [
            ("click", |r| r.router.click(HERE)),
            ("another program's key", |r| r.router.foreign(0x41)),
            ("Tab", |r| { r.plain(press(vk::TAB, 0)); }),
            ("Enter", |r| { r.plain(press(vk::RETURN, 0)); }),
            ("Shift+Enter", |r| { r.plain(Press { shift: true, ..press(vk::RETURN, 0) }); }),
            ("Backspace", |r| { r.plain(press(vk::BACK, 0)); }),
            ("Home", |r| { r.plain(press(vk::HOME, 0)); }),
            ("Ctrl+L", |r| { r.plain(Press { ctrl: true, ..press(0x4C, 0) }); }),
            ("a letter in another window", |r| { r.router.press(Press { window: ELSEWHERE, ..press(0x41, 0) }, || false, || Typed::Text('y'.into())); }),
        ];
        let stays: [Act; 4] = [
            ("a letter", |r| { r.key('x'); }),
            ("Ctrl", |r| { r.plain(press(vk::CONTROL, 0)); }),
            ("the wheel", |r| r.router.wheel()),
            ("the key itself", |r| {
                r.router.follow(vk::RIGHT, true, 0);
                assert!(r.plain(altgr(vk::RIGHT)));
                r.router.follow(vk::RIGHT, false, 0);
            }),
        ];
        for ((name, act), ours) in away.map(|a| (a, false)).into_iter().chain(stays.map(|s| (s, true))) {
            let r = rig();
            assert!(r.swallow.take_sentence_key(r.swallow.seen()));
            act(&r);
            assert_eq!(r.plain(altgr(vk::RIGHT)), ours, "{name}");
        }
        let r = rig();
        assert!(r.swallow.take_sentence_key(r.swallow.seen()));
        r.swallow.leave_sentence_key();
        assert!(!r.plain(altgr(vk::RIGHT)));
    }

    #[test]
    fn the_next_word_takes_its_spaces_along() {
        for (ghost, word) in [
            (" quick brown fox", " quick "),
            ("ick brown", "ick "),
            (" end.", " end."),
            ("", ""),
            ("  ", "  "),
        ] {
            assert_eq!(&ghost[..next_word(ghost)], word, "{ghost:?}");
        }
    }

    #[test]
    fn a_wide_space_after_the_next_word_is_not_cut_in_half() {
        assert_eq!(next_word("10\u{a0}km"), "10\u{a0}".len());
        assert_eq!(next_word(" caf\u{e9}\u{202f}noir"), " caf\u{e9}\u{202f}".len());
    }

    #[test]
    fn ctrl_and_shift_do_not_stop_an_undo() {
        for (vk, stops) in [(vk::LSHIFT, false), (vk::RCONTROL, false), (vk::LMENU, true), (vk::LWIN, true)] {
            let r = rig();
            r.swallow.offer_undo(1000);
            assert!(r.plain(press(vk::BACK, 0)) && r.plain(press(vk::TAB, 0)));
            goes_down(&r.router, vk);
            assert_eq!((r.swallow.passed(), r.typed().as_str()), if stops { (1, "\t") } else { (0, "") }, "{vk:#x}");
        }
    }

    #[test]
    fn enter_is_held_with_or_without_its_shift() {
        for (shift, held) in [(false, '\n'), (true, SHIFT_ENTER)] {
            let r = rig();
            assert!(r.swallow.begin_capture(0));
            assert!(r.plain(Press { shift, ..press(vk::RETURN, 0) }));
            assert!(matches!(r.events()[..], [(0, E::Captured(c, 1, HERE))] if c == held));
            // Also when the hook thread has to type it.
            r.router.click(HERE);
            assert_eq!(r.typed(), held.to_string());
        }
    }

    /// Two threads type held keys into one app, one of them getting stuck at random; at the end
    /// comes a Tab, which must not overtake any of them.
    #[test]
    fn held_keys_and_what_follows_keep_their_order_on_two_threads() {
        let mut by_hook = 0;
        for round in 0..400u64 {
            let app = Arc::new(Mutex::new(String::new()));
            let swallow = Arc::new(SwallowState::default());
            let type_keys = {
                let app = app.clone();
                move |keys: &str, _, _| app.lock().unwrap().push_str(keys)
            };
            let router = Router::new(|_, _| {}, swallow.clone(), type_keys, std::thread::yield_now);
            assert!(swallow.begin_capture(0));
            let text = "abcdefgh";
            for c in text.chars() {
                assert!(router.press(press(0x41, 0), || false, move || Typed::Text(c.into())));
            }
            let pause = move |n: u64| std::thread::sleep(Duration::from_micros((round * 31 + n * 17) % 120));
            let main_loop = std::thread::spawn({
                let (swallow, app) = (swallow.clone(), app.clone());
                move || {
                    for (number, c) in (1..).zip(text.chars()) {
                        let turn = swallow.turn();
                        if swallow.claim(&turn, number) {
                            pause(number);
                            app.lock().unwrap().push(c);
                        }
                    }
                }
            });
            pause(9);
            if round % 3 == 0 {
                by_hook += router.free_stuck_keys(now_ms() + HOLD_MS + 1, HERE).unwrap_or(0);
            }
            assert!(!router.press(press(vk::TAB, 0), || false, || Typed::Nothing));
            app.lock().unwrap().push('|');
            main_loop.join().unwrap();
            assert_eq!(*app.lock().unwrap(), "abcdefgh|", "round {round}");
        }
        assert!(by_hook > 0, "the hook thread never got to type");
    }

    /// A key-down of each character, as cc-inject sends them.
    fn records(text: &str) -> Vec<INPUT> {
        use windows::Win32::UI::Input::KeyboardAndMouse::*;
        let key = |c| KEYBDINPUT { wScan: c as u16, dwFlags: KEYEVENTF_UNICODE, dwExtraInfo: INJECT_TAG, ..Default::default() };
        text.chars().map(|c| INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki: key(c) } }).collect()
    }

    fn typed_by(records: &[INPUT]) -> String {
        let key = |r: &INPUT| unsafe { r.Anonymous.ki };
        assert!(records.iter().all(|r| key(r).dwExtraInfo == INJECT_TAG), "the hook's own keys carry no mark");
        records.iter().map(|r| char::from_u32(key(r).wScan.into()).unwrap()).collect()
    }

    /// The hook as Windows calls it: the orchestrator's keys come by one after the other.
    #[test]
    fn what_is_left_of_an_edit_goes_in_before_a_click_and_its_late_keys_are_stopped() {
        use cc_inject::Turn as _;
        let app = std::rc::Rc::new(RefCell::new(String::new()));
        let swallow = Arc::new(SwallowState::default());
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut router = Router::new(sends(tx), swallow.clone(), {
            let app = app.clone();
            move |keys: &str, _, _| app.borrow_mut().push_str(keys)
        }, || panic!("nothing to wait for"));
        router.send = Box::new({
            let app = app.clone();
            move |left| {
                app.borrow_mut().push_str(&typed_by(left));
                true
            }
        });
        CTX.with(|c| *c.borrow_mut() = Some(router));
        let come_by = |edit: &[INPUT]| for r in edit {
            let key = unsafe { r.Anonymous.ki };
            assert!(matches!(own_key(key.dwExtraInfo), Some((1.., INJECT_TAG))));
            if !feed(WM_KEYDOWN, &KBDLLHOOKSTRUCT { dwExtraInfo: key.dwExtraInfo, ..packet(char::from_u32(key.wScan.into()).unwrap()) }) {
                app.borrow_mut().push(char::from_u32(key.wScan.into()).unwrap());
            }
        };
        let click = |mark| {
            with_router(|r| r.click(HERE));
            app.borrow_mut().push(mark);
        };
        assert!(swallow.begin_capture(0));
        assert_eq!(with_router(|r| r.press(press(0x41, 0), || false, || Typed::Text('x'.into()))), Some(true), "held");
        let turn = swallow.turn();
        let mut edit = records("the ");
        turn.sends(&mut edit);
        come_by(&edit[..1]);
        click('|');
        assert_eq!(*app.borrow(), "the x|", "the edit, the held key, the click");
        click('|');
        come_by(&edit[1..]);
        assert_eq!(*app.borrow(), "the x||");
        drop(turn);
        // The next edit has nothing to do with it.
        let turn = swallow.turn();
        let mut edit = records("so ");
        turn.sends(&mut edit);
        come_by(&edit);
        drop(turn);
        click('|');
        assert_eq!(*app.borrow(), "the x||so |");
        assert!(rx.try_iter().all(|(_, ev)| !matches!(ev, E::Char(_))), "none of them is taken for the user's");
        CTX.with(|c| *c.borrow_mut() = None);
    }

    const PIECES: [&str; 4] = ["brown fox ", "jumps over ", "the lazy ", "dog"];

    /// What becomes of a text that is sent in pieces, and stopped when something has passed.
    struct Raced {
        text: String,
        whole: bool,
        by_hook: bool,
    }

    /// One thread sends the text, the other one is the hook: it is asked about each key, and at
    /// some time about something of the user, which arrives a little later. That can be while
    /// the hooks of other programs are asked about a key. While `blocked`, Windows lets it
    /// answer for no key as long as it is asked about that. A key that was made before Shift
    /// `is_down` and comes after it is a capital.
    fn race(round: u64, blocked: bool, is_down: fn(u32) -> bool, asked_about: impl FnOnce(&Router), arrives: impl FnOnce(&Mutex<String>)) -> Raced {
        use cc_inject::Turn as _;
        type Asked = (INPUT, mpsc::Sender<()>);
        type Keys = (mpsc::Receiver<Asked>, Arc<Mutex<String>>, fn(u32) -> bool);
        type User<'a> = &'a mut dyn FnMut();
        thread_local! {
            static KEYS: RefCell<Option<Keys>> = const { RefCell::new(None) };
        }
        fn letter(key: &INPUT, is_down: fn(u32) -> bool) -> char {
            let key = unsafe { key.Anonymous.ki };
            let c = char::from_u32(key.wScan.into()).unwrap();
            if key.time == 0 && is_down(vk::LSHIFT) { c.to_ascii_uppercase() } else { c }
        }
        /// Answers for the keys that have come by. One that is let through is in the app when
        /// the hooks of the other programs have answered too, for which the user can do `then`.
        fn answer_then(then: User) {
            KEYS.with_borrow(|keys| {
                let (asked, app, is_down) = keys.as_ref().unwrap();
                for (key, reply) in asked.try_iter() {
                    let (number, _) = own_key(unsafe { key.Anonymous.ki.dwExtraInfo }).unwrap();
                    let late = |done| with_router(|r| r.swallow.is_late(number, done)).unwrap();
                    if !late(false) {
                        then();
                        if !late(true) {
                            app.lock().unwrap().push(letter(&key, *is_down));
                        }
                    }
                    reply.send(()).unwrap();
                }
            });
        }
        fn answer() {
            answer_then(&mut || {});
        }
        let app = Arc::new(Mutex::new(String::new()));
        let swallow = Arc::new(SwallowState::with_keys(is_down));
        let go_on = if blocked { std::thread::yield_now } else { answer };
        let mut router = Router::new(|_, _| {}, swallow.clone(), |_, _, _| {}, go_on);
        let by_hook = std::rc::Rc::new(Cell::new(false));
        router.send = Box::new({
            let (app, by_hook) = (app.clone(), by_hook.clone());
            move |left| {
                by_hook.set(true);
                left.iter().for_each(|r| {
                    app.lock().unwrap().push(letter(r, is_down));
                    if !blocked {
                        answer();
                    }
                });
                true
            }
        });
        CTX.with(|c| *c.borrow_mut() = Some(router));
        let (ask, asked) = mpsc::channel::<Asked>();
        KEYS.set(Some((asked, app.clone(), is_down)));
        assert!(swallow.begin_capture(0));
        let typist = std::thread::spawn({
            let swallow = swallow.clone();
            move || {
                let begun = Instant::now();
                for piece in PIECES {
                    let turn = swallow.turn();
                    if swallow.passed() != 0 {
                        return false;
                    }
                    let mut keys = records(piece);
                    let held = is_down(vk::LSHIFT);
                    keys.iter_mut().for_each(|r| r.Anonymous.ki.time = held.into());
                    turn.sends(&mut keys);
                    for key in keys {
                        let (reply, replied) = mpsc::channel();
                        ask.send((key, reply)).unwrap();
                        replied.recv().unwrap();
                    }
                }
                assert!(begun.elapsed().as_millis() < 1000);
                true
            }
        });
        let answer_for = |us| {
            let until = Instant::now() + Duration::from_micros(us);
            while Instant::now() < until {
                answer();
            }
        };
        // After so many keys of 33: in the middle of the next one, or a little later.
        let (after, inside) = (round as usize * 7 % 34, round % 3 == 0);
        let mut user = Some(|| {
            with_router(asked_about);
            if !blocked {
                // The hooks of other programs are asked too.
                answer_for(round * 53 % 700);
            }
            arrives(&app);
        });
        while user.is_some() && !(typist.is_finished() || !inside && app.lock().unwrap().len() >= after) {
            answer_then(&mut || {
                if inside && app.lock().unwrap().len() >= after {
                    user.take().into_iter().for_each(|user| user());
                }
            });
        }
        if let Some(user) = user {
            answer_for(round % 5 * 10);
            user();
        }
        while !typist.is_finished() {
            answer();
        }
        let whole = typist.join().unwrap();
        CTX.with(|c| *c.borrow_mut() = None);
        let text = app.lock().unwrap().clone();
        Raced { text, whole, by_hook: by_hook.get() }
    }

    #[test]
    fn a_text_ends_after_a_whole_piece_when_a_click_comes() {
        let ends: Vec<String> = (0..=4).map(|n| PIECES[..n].concat() + "|").collect();
        let (mut finished, mut stopped) = (0, 0);
        for round in 0..600 {
            let raced = race(round, round % 2 == 0, |_| false, |r| r.click(HERE), |app| app.lock().unwrap().push('|'));
            assert!(ends.contains(&raced.text), "round {round}: {:?}", raced.text);
            assert_eq!(raced.whole, raced.text == ends[4], "round {round}: {:?}", raced.text);
            finished += u32::from(raced.by_hook);
            stopped += u32::from(!raced.whole);
        }
        assert!(finished > 50 && stopped > 50, "{finished} finished by the hook, {stopped} stopped");
    }

    /// Windows takes Shift for held only after all hooks have been asked about it.
    #[test]
    fn a_text_is_not_typed_with_a_shift_that_goes_down_meanwhile() {
        static DOWN: AtomicBool = AtomicBool::new(false);
        let mut finished = 0;
        for round in 0..600 {
            DOWN.store(false, Ordering::SeqCst);
            let shift = |r: &Router| goes_down(r, vk::LSHIFT);
            let raced = race(round, false, |_| DOWN.load(Ordering::SeqCst), shift, |_| DOWN.store(true, Ordering::SeqCst));
            assert_eq!(raced.text, PIECES.concat(), "round {round}");
            assert!(raced.whole);
            finished += u32::from(raced.by_hook);
        }
        assert!(finished > 50, "{finished} finished by the hook");
    }

    #[test]
    fn the_app_waits_for_a_modifier_but_not_for_one_that_never_arrives() {
        let swallow = Arc::new(SwallowState::with_keys(|_| false));
        let router = Router::new(|_, _| {}, swallow.clone(), |_, _, _| {}, std::thread::yield_now);
        let waits = || {
            let begun = Instant::now();
            drop(swallow.turn());
            begun.elapsed().as_millis() as u64
        };
        for key in [vk::LSHIFT, vk::LCONTROL, vk::LMENU, vk::LWIN, vk::CAPITAL] {
            goes_down(&router, key);
            assert!((TURN_WAIT_MS..HOLD_MS).contains(&waits()), "another program has swallowed it");
            goes_down(&router, key);
            assert!(waits() < TURN_WAIT_MS, "once only, also when it repeats");
            router.follow(key, false, 0);
            // Its release says that it did arrive.
            goes_down(&router, key);
            router.follow(key, false, 0);
            assert!(waits() < TURN_WAIT_MS);
        }
    }

    #[test]
    fn a_modifier_is_awaited_from_its_own_press_on() {
        static CTRL: AtomicBool = AtomicBool::new(false);
        let ms = Duration::from_millis;
        let swallow = Arc::new(SwallowState::with_keys(|vk| vk == vk::LCONTROL && CTRL.load(Ordering::SeqCst)));
        let router = Router::new(|_, _| {}, swallow.clone(), |_, _, _| {}, std::thread::yield_now);
        // The other program swallows Caps Lock, and shortly before that is given up comes a Ctrl.
        goes_down(&router, vk::CAPITAL);
        std::thread::scope(|s| {
            let app = s.spawn(|| {
                drop(swallow.turn());
                CTRL.load(Ordering::SeqCst)
            });
            std::thread::sleep(ms(TURN_WAIT_MS * 7 / 10));
            goes_down(&router, vk::LCONTROL);
            std::thread::sleep(ms(TURN_WAIT_MS * 6 / 10));
            CTRL.store(true, Ordering::SeqCst);
            assert!(app.join().unwrap(), "it went on before Ctrl had arrived");
        });
    }

    #[test]
    fn a_modifier_counts_also_for_a_turn_that_is_already_waited_for() {
        let swallow = SwallowState::with_keys(|_| false);
        std::thread::scope(|s| {
            let of_the_hook = swallow.try_turn().unwrap();
            let app = s.spawn(|| {
                drop(swallow.turn());
                Instant::now()
            });
            std::thread::sleep(Duration::from_millis(20));
            swallow.coming.store(vk::LSHIFT.into(), Ordering::SeqCst);
            let over = Instant::now();
            drop(of_the_hook);
            assert!(app.join().unwrap() - over >= Duration::from_millis(TURN_WAIT_MS));
        });
    }

    /// The numbers of `records` as the hook gets them.
    fn numbers(records: &[INPUT]) -> Vec<u32> {
        records.iter().map(|r| own_key(unsafe { r.Anonymous.ki.dwExtraInfo }).unwrap().0).collect()
    }

    #[test]
    fn each_key_of_the_app_is_known_by_its_number() {
        use cc_inject::Turn as _;
        for start in [0, u32::MAX - 3, u32::MAX - 1] {
            let swallow = SwallowState::default();
            {
                let mut sending = swallow.sending();
                (sending.last, sending.late) = (start, start);
            }
            let sends = |text: &str| {
                let (turn, mut keys) = (swallow.turn(), records(text));
                turn.sends(&mut keys);
                assert!(!numbers(&keys).contains(&0), "that is no number");
                (turn, numbers(&keys))
            };
            // A key is still to come until all hooks have answered.
            let (turn, abcd) = sends("abcd");
            assert!(!swallow.is_late(abcd[1], false));
            assert_eq!(typed_by(&swallow.finish_sending().unwrap()), "bcd");
            assert!(swallow.is_late(abcd[1], true));
            drop(turn);
            // Another program keeps the first two: they are not sent again.
            let (turn, abcd) = sends("abcd");
            assert!(!swallow.is_late(abcd[2], true));
            assert_eq!(typed_by(&swallow.finish_sending().unwrap()), "d");
            assert!(swallow.is_late(abcd[3], false));
            drop(turn);
            // One that comes by after all, during the next call, does not count for that.
            let (turn, xy) = sends("xy");
            assert!(swallow.is_late(abcd[3], false) && !swallow.is_late(xy[0], true));
            assert_eq!(typed_by(&swallow.finish_sending().unwrap()), "y");
            drop(turn);
            assert!(!swallow.unheard.load(Ordering::SeqCst));
            let (turn, _) = sends("z");
            assert!(swallow.is_late(xy[1], false));
            drop(turn);
            assert!(swallow.unheard.load(Ordering::SeqCst), "only an old one was heard");
        }
    }

    #[test]
    fn keys_of_other_programs_are_left_alone_whatever_they_carry() {
        use cc_inject::Turn as _;
        use windows::Win32::UI::WindowsAndMessaging::WM_KEYUP;
        let (rx, swallow) = install_ctx();
        let foreign = |extra| {
            let key = kb(0x41, LLKHF_INJECTED.0, extra);
            assert!(!feed(WM_KEYDOWN, &key) && !feed(WM_KEYUP, &key), "{extra:#x}");
            assert_eq!(rx.try_iter().map(|(_, ev)| ev).collect::<Vec<_>>(), [E::Unseen], "{extra:#x}");
        };
        let all = || [0x123, 1 << NUMBER_SHIFT | 0x123, 1 << NUMBER_SHIFT, usize::MAX].into_iter().for_each(foreign);
        all();
        let turn = swallow.turn();
        turn.sends(&mut records("ab"));
        all();
        assert_eq!(swallow.finish_sending().unwrap().len(), 2, "still to come");
        all();
        drop(turn);
        all();
        CTX.with(|c| *c.borrow_mut() = None);
    }

    #[test]
    fn the_app_hears_when_the_rest_of_an_edit_did_not_go_in() {
        use cc_inject::Turn as _;
        for goes_in in [true, false] {
            let mut r = rig();
            r.router.send = Box::new(move |_| goes_in);
            assert!(r.swallow.begin_capture(0));
            let turn = r.swallow.turn();
            turn.sends(&mut records("the "));
            assert!(!r.plain(press(vk::LSHIFT, 0)));
            assert_eq!(r.swallow.passed(), u64::from(!goes_in));
            assert_eq!(r.events().contains(&(1, E::Unseen)), !goes_in);
        }
    }

    #[test]
    fn keys_of_the_app_that_the_hook_is_not_called_for_are_noticed() {
        use cc_inject::Turn as _;
        let swallow = SwallowState::default();
        let unheard = || swallow.unheard.swap(false, Ordering::SeqCst);
        drop(swallow.turn());
        assert!(!unheard(), "nothing sent");
        for finished in [false, true] {
            let turn = swallow.turn();
            turn.sends(&mut records("ab"));
            // By the mouse hook, which may still be there.
            finished.then(|| swallow.finish_sending());
            drop(turn);
            assert!(unheard());
        }
        // An edit ends with the first piece that nobody heard, and the app is told.
        let r = rig();
        assert!(r.swallow.begin_capture(0));
        let go_on = || Some(r.swallow.turn()).filter(|_| r.swallow.passed() == 0);
        let sent = PIECES.iter().map_while(|piece| go_on().map(|turn| turn.sends(&mut records(piece))));
        assert_eq!(sent.count(), 1);
        assert_eq!(r.events(), []);
        r.router.start_over(0, true);
        assert_eq!(r.events(), [(2, E::Unseen)]);
    }

    /// Without the keyboard hook the hook thread cannot stop the keys that it sends itself.
    #[test]
    fn held_keys_wait_for_hooks_that_were_dropped() {
        use cc_inject::Turn as _;
        for click in [false, true] {
            let r = rig();
            assert!(r.swallow.begin_capture(0) && r.key('x'));
            {
                let turn = r.swallow.turn();
                turn.sends(&mut records("the "));
            }
            let swallow = r.swallow.clone();
            let app = std::thread::spawn(move || swallow.claim(&swallow.turn(), 1));
            std::thread::sleep(Duration::from_millis(20));
            assert!(!app.is_finished(), "it types nothing yet");
            r.router.start_over(0, false);
            std::thread::sleep(Duration::from_millis(20));
            assert!(!app.is_finished(), "nor when the keyboard hook could not be put back");
            if click {
                r.router.click(HERE);
                assert_eq!(r.typed(), "x", "where it was typed");
            }
            r.router.start_over(0, true);
            let back = Instant::now();
            assert_eq!(app.join().unwrap(), !click, "once");
            assert!(back.elapsed().as_millis() < 100, "and at once");
        }
        // They are not put back four times a second for all time.
        let r = rig();
        r.swallow.unheard.store(true, Ordering::SeqCst);
        let tries = (0..10).take_while(|_| {
            r.router.start_over(0, false);
            r.swallow.unheard.load(Ordering::SeqCst)
        });
        assert_eq!(tries.count(), 3);
        // Nor does the app wait forever.
        let swallow = SwallowState::default();
        swallow.unheard.store(true, Ordering::SeqCst);
        let begun = Instant::now();
        drop(swallow.turn());
        assert!((BACK_WAIT_MS..HOLD_MS).contains(&(begun.elapsed().as_millis() as u64)));
    }

    #[test]
    fn shift_waits_for_what_is_just_going_in() {
        let swallow = Arc::new(SwallowState::default());
        let router = Router::new(|_, _| {}, swallow.clone(), |_, _, _| panic!("nothing is held"), std::thread::yield_now);
        assert!(swallow.begin_capture(0));
        let (begun, begins) = mpsc::channel();
        let sending = AtomicBool::new(true);
        std::thread::scope(|s| {
            s.spawn(|| {
                let _turn = swallow.turn();
                begun.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(20));
                sending.store(false, Ordering::SeqCst);
            });
            begins.recv().unwrap();
            assert!(!router.press(press(vk::LSHIFT, 0), || false, || Typed::Nothing));
            assert!(!sending.load(Ordering::SeqCst));
        });
        assert!(swallow.capturing(), "the capture goes on");
    }

    #[test]
    fn a_panic_while_waiting_does_not_stop_the_orchestrator() {
        let swallow = Arc::new(SwallowState::default());
        let router = Router::new(|_, _| {}, swallow.clone(), |_, _, _| {}, || panic!("on purpose"));
        assert!(swallow.begin_capture(0));
        let turn = swallow.turn();
        assert!(catch_unwind(AssertUnwindSafe(|| router.click(HERE))).is_err());
        drop(turn);
        drop(swallow.turn());
    }

    /// A long text goes in as many pieces, each in a turn of its own.
    #[test]
    fn a_click_goes_in_before_the_next_piece() {
        // As slow to look again as the real one. The pieces are not said here.
        let look = || std::thread::sleep(Duration::from_micros(200));
        let swallow = Arc::new(SwallowState::default());
        let router = Router::new(|_, _| {}, swallow.clone(), |_, _, _| {}, look);
        assert!(swallow.begin_capture(0));
        let sent = AtomicU64::new(0);
        let most = std::thread::scope(|s| {
            let typist = s.spawn(|| {
                for _ in 0..60 {
                    let _turn = swallow.turn();
                    sent.fetch_add(1, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(5));
                }
            });
            let mut most = 0;
            while !typist.is_finished() {
                let before = sent.load(Ordering::SeqCst);
                router.click(HERE);
                most = most.max(sent.load(Ordering::SeqCst) - before);
                std::thread::sleep(Duration::from_millis(8));
            }
            most
        });
        assert!(most <= 2, "{most} pieces went in before a click");
    }

    #[test]
    fn a_tab_waits_for_the_last_held_key_that_is_just_going_in() {
        let r = rig();
        assert!(r.swallow.begin_capture(0) && r.key('a'));
        let app = Arc::new(Mutex::new(String::new()));
        let (began, begins) = mpsc::channel();
        let main_loop = std::thread::spawn({
            let (swallow, app) = (r.swallow.clone(), app.clone());
            move || {
                let turn = swallow.turn();
                assert!(swallow.claim(&turn, 1));
                began.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(10));
                app.lock().unwrap().push('a');
            }
        });
        begins.recv().unwrap();
        assert!(!r.plain(press(vk::TAB, 0)));
        app.lock().unwrap().push('|');
        main_loop.join().unwrap();
        assert_eq!(*app.lock().unwrap(), "a|");
        assert_eq!(r.typed(), "", "it is the main loop's to type");
    }

    #[test]
    fn a_key_does_not_wait_forever_for_an_app_that_is_stuck_typing() {
        let r = rig();
        assert!(r.swallow.begin_capture(0) && r.key('a') && r.key('b'));
        let turn = r.swallow.turn();
        assert!(r.swallow.claim(&turn, 1));
        let begun = Instant::now();
        assert!(!r.plain(press(vk::TAB, 0)));
        assert!(begun.elapsed().as_millis() < 250, "Windows gives up on the hook after 300 ms");
        assert_eq!(r.router.free_stuck_keys(now_ms() + HOLD_MS + 1, HERE), None);
        assert!(r.swallow.capturing());
        assert_eq!(r.router.free_stuck_keys(now_ms() + 4 * HOLD_MS + 1, HERE), None);
        assert!(!r.swallow.capturing(), "the keyboard works again");
        drop(turn);
        let turn = r.swallow.turn();
        assert!(r.swallow.claim(&turn, 2), "b is the app's to type once it goes on");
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
        CTX.with(|c| *c.borrow_mut() = Some(Router::new(sends(tx), Arc::new(SwallowState::default()), |_, _, _| {}, std::thread::yield_now)));
        let mut hooks = Hooks::install().unwrap();
        let mut watch = Watch::default();
        let mut turn = |hooks: &mut Hooks, looks: u32| {
            let mut back = 0;
            for _ in 0..looks {
                nudge();
                let until = Instant::now() + Duration::from_millis(250);
                while Instant::now() < until {
                    let mut msg = MSG::default();
                    // SAFETY: plain message pump of this thread; it runs the hook procedures.
                    let _ = unsafe { PeekMessageW(&mut msg, None, 0, 0, windows::Win32::UI::WindowsAndMessaging::PM_REMOVE) };
                    std::thread::sleep(Duration::from_millis(5));
                }
                if watch.look(now_ms(), last_input(), CALLS.get()) {
                    hooks.put_back();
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
        unsafe { UnhookWindowsHookEx(hooks.keyboard.0).unwrap() };
        unsafe { UnhookWindowsHookEx(hooks.mouse.as_ref().unwrap().0).unwrap() };
        assert_eq!(turn(&mut hooks, 8), 1, "put back once");
        let after = CALLS.get().keys;
        assert!(after > before, "and called again");
        assert_eq!(turn(&mut hooks, 4), 0);
        drop(hooks);
        CTX.with(|c| *c.borrow_mut() = None);
    }

    /// Two text fields in a window of this test, which is brought to the front.
    struct Fields {
        window: windows::Win32::Foundation::HWND,
        edits: [windows::Win32::Foundation::HWND; 2],
        clicks: Cell<i32>,
    }

    impl Fields {
        fn open() -> Fields {
            use windows::Win32::UI::WindowsAndMessaging::*;
            unsafe {
                let style = WS_OVERLAPPED | WS_CAPTION | WS_VISIBLE;
                let window = CreateWindowExW(WS_EX_TOPMOST, w!("STATIC"), w!("CaseComplete test"), style, 300, 300, 420, 160, None, None, None, None).unwrap();
                // Without scrolling a field takes no more than it can show.
                let child = WS_CHILD | WS_VISIBLE | WINDOW_STYLE(ES_AUTOHSCROLL as u32);
                let edit = |y| CreateWindowExW(WINDOW_EX_STYLE(0), w!("EDIT"), w!(""), child, 10, y, 380, 30, window, None, None, None).unwrap();
                let fields = Fields { window, edits: [edit(10), edit(60)], clicks: Cell::new(0) };
                let _ = SetForegroundWindow(window);
                let _ = windows::Win32::UI::Input::KeyboardAndMouse::SetFocus(fields.edits[0]);
                fields.pump(200);
                fields
            }
        }

        fn in_front(&self) -> bool {
            front_window() == self.window.0 as isize
        }

        fn pump(&self, ms: u64) {
            use windows::Win32::UI::WindowsAndMessaging::{DispatchMessageW, TranslateMessage, PM_REMOVE};
            let until = Instant::now() + Duration::from_millis(ms);
            while Instant::now() < until {
                let mut msg = MSG::default();
                unsafe {
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }

        /// Empties both fields; the first one has the focus.
        fn clear(&self) {
            for edit in self.edits {
                unsafe { windows::Win32::UI::WindowsAndMessaging::SetWindowTextW(edit, w!("")).unwrap() };
            }
            let _ = unsafe { windows::Win32::UI::Input::KeyboardAndMouse::SetFocus(self.edits[0]) };
        }

        fn text(&self, edit: usize) -> String {
            let mut buf = [0u16; 128];
            let n = unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowTextW(self.edits[edit], &mut buf) };
            String::from_utf16_lossy(&buf[..n as usize])
        }

        /// A key as another program sends it, which the hook takes for the user's in this test.
        fn key(&self, vk: u32) {
            use windows::Win32::UI::Input::KeyboardAndMouse::*;
            assert!(self.in_front(), "another window came to the front");
            let event = |flags| INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: VIRTUAL_KEY(vk as u16), dwFlags: flags, ..Default::default() } },
            };
            let press = [event(KEYBD_EVENT_FLAGS(0)), event(KEYEVENTF_KEYUP)];
            unsafe { SendInput(&press, std::mem::size_of::<INPUT>() as i32) };
        }

        /// A click into the field that does not have the focus. Returns how long it took to
        /// arrive. Only then does the pointer go back to where it was: a click counts where the
        /// pointer is when it arrives, and that must not be another window.
        fn click(&self, edit: usize) -> Duration {
            use windows::Win32::Foundation::{POINT, RECT};
            use windows::Win32::UI::Input::KeyboardAndMouse::*;
            use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetWindowRect, SetCursorPos, WindowFromPoint};
            assert!(self.in_front(), "another window came to the front");
            let button = |flags| INPUT { r#type: INPUT_MOUSE, Anonymous: INPUT_0 { mi: MOUSEINPUT { dwFlags: flags, ..Default::default() } } };
            unsafe {
                let (mut was, mut r) = (POINT::default(), RECT::default());
                GetCursorPos(&mut was).unwrap();
                GetWindowRect(self.edits[edit], &mut r).unwrap();
                // Another place each time: two quick clicks into one make a double click, for
                // which a text field does not take the focus.
                let n = self.clicks.replace(self.clicks.get() + 1);
                let at = POINT { x: r.left + 30 + n % 10 * 30, y: (r.top + r.bottom) / 2 };
                assert!(WindowFromPoint(at) == self.edits[edit], "something covers the field");
                SetCursorPos(at.x, at.y).unwrap();
                let sent = Instant::now();
                SendInput(&[button(MOUSEEVENTF_LEFTDOWN), button(MOUSEEVENTF_LEFTUP)], std::mem::size_of::<INPUT>() as i32);
                while GetFocus() != self.edits[edit] {
                    assert!(sent.elapsed().as_secs() < 2, "the click did not arrive");
                    self.pump(1);
                }
                let took = sent.elapsed();
                self.pump(50);
                SetCursorPos(was.x, was.y).unwrap();
                took
            }
        }
    }

    impl Drop for Fields {
        fn drop(&mut self) {
            let _ = unsafe { windows::Win32::UI::WindowsAndMessaging::DestroyWindow(self.window) };
        }
    }

    /// Whether Windows puts keys sent from inside a hook before the event that the hook is asked
    /// about. Takes the front for some five seconds, so only when nobody uses the PC:
    /// `cargo test -p cc-hook -- --ignored held_keys_reach`.
    #[test]
    #[ignore]
    fn held_keys_reach_a_real_field_before_what_would_overtake_them() {
        let (a, b, x) = (0x41, 0x42, 0x58);
        std::env::set_var("CC_ACCEPT_INJECTED", "1");
        let swallow = Arc::new(SwallowState::default());
        let _handle = start(|_, _| {}, swallow.clone(), |keys, window, time| {
            let still = || (front_window() == window).then_some(());
            let gap = (time / keys.len() as u32).saturating_sub(Duration::from_millis(4));
            cc_inject::type_text_keys(keys, cc_inject::Gap::fixed(gap.min(Duration::from_millis(12))), still).unwrap();
        })
        .unwrap();
        let fields = Fields::open();
        assert!(fields.in_front(), "the test window did not get the front");
        let hold = || {
            fields.pump(60);
            assert!(swallow.begin_capture(swallow.passed()));
        };
        hold();
        fields.key(a);
        fields.key(b);
        fields.pump(60);
        assert_eq!(fields.text(0), "", "held");
        fields.key(vk::HOME);
        fields.key(x);
        fields.pump(100);
        assert_eq!(fields.text(0), "xab", "a and b, then Home, then x");
        hold();
        fields.key(a);
        fields.click(1);
        fields.key(b);
        fields.pump(100);
        assert_eq!((fields.text(0), fields.text(1)), ("xaab".into(), "b".into()), "a went where it was typed");
        // The same while another thread types, as the main loop of the app does. What is just
        // going in comes before the click, and what comes after that stays out: the next key, or
        // the next piece of a long text.
        // The last one is an edit as long as one can be that goes in at once.
        const TEXTS: [(&str, u64); 4] = [
            ("0123456789", 0),
            ("0123456789", 2),
            ("one two three four five six seven eight nine ten eleven", 0),
            ("0123456789abcdefghijklmnopqrstuvwxyz0123456789abcdefghijklmnopqr", 0),
        ];
        let window = fields.window.0 as isize;
        let (mut stopped, mut slowest, mut in_hook) = (0, [Duration::ZERO; 4], [0; 4]);
        for round in 0..24u64 {
            let kind = round as usize % 4;
            let (text, gap) = TEXTS[kind];
            fields.clear();
            hold();
            [a, b, a].into_iter().for_each(|key| fields.key(key));
            fields.pump(20);
            let (begun, begins) = mpsc::channel();
            let sender = std::thread::spawn({
                let (swallow, seen) = (swallow.clone(), swallow.passed());
                move || {
                    let go_on = || {
                        let turn = swallow.turn();
                        let _ = begun.send(());
                        (swallow.passed() == seen && front_window() == window).then_some(turn)
                    };
                    if kind == 3 {
                        return cc_inject::retype(0, text, go_on).unwrap().is_none();
                    }
                    cc_inject::type_text_keys(text, cc_inject::Gap::fixed(Duration::from_millis(gap)), go_on).unwrap()
                }
            });
            begins.recv().unwrap();
            std::thread::sleep(Duration::from_millis(round * gap.min(1)));
            LONGEST_MS.store(0, Ordering::SeqCst);
            slowest[kind] = slowest[kind].max(fields.click(1));
            in_hook[kind] = in_hook[kind].max(LONGEST_MS.load(Ordering::SeqCst));
            let whole = sender.join().unwrap();
            stopped += u32::from(!whole);
            fields.key(b);
            fields.pump(60);
            let first = fields.text(0);
            let round = format!("round {round}, second field {:?}", fields.text(1));
            let typed = first.strip_suffix("aba").unwrap_or_else(|| panic!("{round}: {first:?}"));
            assert!(text.starts_with(typed) && whole == (typed == text), "{round}: {first:?}");
            assert!(gap > 0 || whole || typed.ends_with(' '), "{round}: cut inside a word: {first:?}");
            assert_eq!(fields.text(1), "b", "{round}");
        }
        let finished = FINISHED.load(Ordering::SeqCst);
        println!("{finished} edits finished by the hook, {stopped} texts stopped, the slowest clicks arrived after {slowest:?}, at most {in_hook:?} ms of it in the hook");
        assert!(finished > 0, "no click came while keys went in");
        assert!(stopped > 0, "no click came between two pieces");
    }

    /// The keys are sent from inside the timer, on the thread that also has to answer the hook
    /// for each of them. Only while nobody uses the PC: it holds the keyboard for a second.
    #[test]
    #[ignore]
    fn the_hook_thread_can_type_held_keys_itself() {
        let idle = || unsafe { GetTickCount() }.wrapping_sub(last_input());
        assert!(idle() > 3000, "the PC is in use");
        let (tx, rx) = crossbeam_channel::unbounded();
        let swallow = Arc::new(SwallowState::default());
        let (done, took) = mpsc::channel();
        let handle = start(sends(tx), swallow.clone(), move |keys, _, _| {
            let begun = Instant::now();
            cc_inject::type_text_keys(keys, cc_inject::Gap::NONE, || Some(())).unwrap();
            (0..40).for_each(|_| nudge());
            done.send(begun.elapsed()).unwrap();
        })
        .unwrap();
        assert!(swallow.begin_capture(swallow.passed()));
        let took = took.recv_timeout(Duration::from_secs(3)).expect("the keys were not given back");
        assert!(took.as_millis() < 200, "40 keys took {took:?}; Windows drops a hook that answers after 300 ms");
        assert!(!swallow.capturing());
        assert!(rx.try_iter().any(|(_, ev)| ev == E::Unseen));
        // Still called afterwards.
        nudge();
        std::thread::sleep(Duration::from_millis(600));
        drop(handle);
        println!("40 keys in {took:?}");
    }

    #[test]
    fn start_and_drop_installs_and_removes_hook() {
        let handle = start(|_, _| {}, Arc::new(SwallowState::default()), |_, _, _| {}).expect("hook should install");
        std::thread::sleep(Duration::from_millis(50));
        drop(handle); // joins the hook thread; must not hang
    }

    #[test]
    fn can_start_again_after_drop() {
        for _ in 0..3 {
            let h = start(|_, _| {}, Arc::new(SwallowState::default()), |_, _, _| {}).expect("hook should install");
            drop(h);
        }
    }
}
