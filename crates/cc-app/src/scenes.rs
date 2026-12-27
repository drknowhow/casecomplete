//! The main loop on a desktop made of plain data: the user's keys go through the decisions of
//! the real hook ([`Router`]), and what they and the app type ends up in simulated fields. The
//! clock only moves when a scene says so. Things can be made to happen in the middle of a fix.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use anyhow::Result;
use cc_context::{FocusInfo, Rect};
use cc_hook::{Press, Router, Stamped, Typed};

use super::*;
use crate::desk::GoOn;

const TAB: u32 = 0x09;
const ENTER: u32 = 0x0D;
const BACK: u32 = 0x08;
const ESC: u32 = 0x1B;
const HOME: u32 = 0x24;
const CAPS: u32 = 0x14;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Key {
    Char(char),
    Plain(u32),
    Ctrl(u32),
    CtrlAlt(u32),
}
use Key::*;

#[derive(Debug, Clone)]
struct Field {
    window: isize,
    element: u64,
    exe: &'static str,
    text: String,
    /// It gives its text and its caret.
    readable: bool,
    caret_known: bool,
    /// Shortcuts that reached it.
    shortcuts: Vec<Key>,
}

fn field(window: isize, element: u64, exe: &'static str) -> Field {
    Field { window, element, exe, text: String::new(), readable: true, caret_known: true, shortcuts: Vec::new() }
}

/// A moment inside the work of the main loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum When {
    /// It looks which field has the focus.
    Focus,
    /// It reads the field.
    Read,
    /// It waits.
    Sleep,
    /// Right after a key of its own went in.
    Typed,
}

type Happening = Box<dyn FnOnce(&Sim)>;

struct Sim {
    router: Router,
    now: Cell<Instant>,
    fields: RefCell<Vec<Field>>,
    focus: Cell<usize>,
    pointer_keys: Cell<bool>,
    ghost: RefCell<Option<String>>,
    requests: RefCell<Vec<u64>>,
    /// The model's view of a word, for every question.
    opinion: RefCell<Vec<(String, f32)>>,
    meanwhile: RefCell<VecDeque<(When, Happening)>>,
}

impl Sim {
    fn pass(&self, time: Duration) {
        self.now.set(self.now.get() + time);
    }

    fn happens(&self, when: When) {
        let due = self.meanwhile.borrow().front().is_some_and(|(w, _)| *w == when);
        if due {
            let (_, happening) = self.meanwhile.borrow_mut().pop_front().unwrap();
            happening(self);
        }
    }

    /// The user presses a key.
    fn press(&self, key: Key) {
        let (vk, ctrl, alt) = match key {
            Char(_) => (0x41, false, false),
            Plain(vk) => (vk, false, false),
            Ctrl(vk) => (vk, true, false),
            CtrlAlt(vk) => (vk, true, true),
        };
        let now = self.hook_ms();
        self.router.follow_caps(vk, true, now);
        let press = Press { vk, ctrl, alt, win: false, window: self.foreground(), now };
        let typed = || if let Char(c) = key { Typed::Text(c.into()) } else { Typed::Nothing };
        if !self.router.press(press, || self.pointer_keys.get(), typed) {
            self.reach_app(key);
        }
    }

    fn reach_app(&self, key: Key) {
        let field = &mut self.fields.borrow_mut()[self.focus.get()];
        match key {
            Char(c) => field.text.push(c),
            Plain(ENTER) => field.text.push('\n'),
            Plain(TAB) => field.text.push('\t'),
            Plain(BACK) => drop(field.text.pop()),
            other => field.shortcuts.push(other),
        }
    }

    /// The hook thread's timer, `later` than now.
    fn hook_timer(&self, later: u64) {
        let keys = self.router.free_stuck_keys(cc_hook::now_ms() + later);
        for c in keys.unwrap_or_default().chars() {
            self.reach_app(if c == '\u{8}' { Plain(BACK) } else { Char(c) });
        }
    }

    fn text(&self, field: usize) -> String {
        self.fields.borrow()[field].text.clone()
    }
}

impl Desk for Sim {
    fn now(&self) -> Instant {
        self.now.get()
    }
    fn hook_ms(&self) -> u64 {
        self.now.get().duration_since(*START).as_millis() as u64
    }
    fn sleep(&self, time: Duration) {
        self.pass(time);
        self.happens(When::Sleep);
    }

    fn focus_info(&self) -> Option<FocusInfo> {
        self.happens(When::Focus);
        let f = &self.fields.borrow()[self.focus.get()];
        Some(FocusInfo {
            hwnd: f.window,
            window: f.window,
            element: f.element,
            exe: f.exe.into(),
            is_password: false,
            is_editable: true,
            control_type: None,
        })
    }
    fn window_title(&self) -> String {
        String::new()
    }
    fn foreground(&self) -> isize {
        self.fields.borrow()[self.focus.get()].window
    }
    fn text_before_caret(&self, max_chars: usize) -> Option<String> {
        self.happens(When::Read);
        let field = &self.fields.borrow()[self.focus.get()];
        let skip = field.text.chars().count().saturating_sub(max_chars);
        field.readable.then(|| field.text.chars().skip(skip).collect())
    }
    fn caret_rect(&self) -> Option<Rect> {
        self.fields.borrow()[self.focus.get()].caret_known.then_some(Rect { x: 10, y: 10, w: 1, h: 16 })
    }
    fn font_at_caret(&self) -> Option<(String, f32)> {
        None
    }

    fn shortcut_modifier_held(&self) -> bool {
        false
    }
    fn alt_or_win_held(&self) -> bool {
        false
    }
    fn retype(&self, delete: usize, text: &str, go_on: GoOn) -> Result<bool> {
        if !go_on() {
            return Ok(false);
        }
        (0..delete).for_each(|_| self.reach_app(Plain(BACK)));
        text.chars().for_each(|c| self.reach_app(Char(c)));
        self.happens(When::Typed);
        Ok(true)
    }
    fn backspace(&self, n: usize, gap: Duration, go_on: GoOn) -> Result<usize> {
        for done in 0..n {
            if !go_on() {
                return Ok(done);
            }
            self.reach_app(Plain(BACK));
            self.pass(gap);
            self.happens(When::Typed);
        }
        Ok(n)
    }
    fn type_text(&self, text: &str, _how: How, gap: Duration, go_on: GoOn) -> Result<bool> {
        for (i, c) in text.chars().enumerate() {
            if (i == 0 || !gap.is_zero()) && !go_on() {
                return Ok(false);
            }
            self.reach_app(if c == '\n' { Plain(ENTER) } else { Char(c) });
            self.pass(gap);
            if !gap.is_zero() {
                self.happens(When::Typed);
            }
        }
        Ok(true)
    }

    fn show_ghost(&self, text: &str, _x: i32, _y: i32, _style: &GhostStyle) {
        *self.ghost.borrow_mut() = Some(text.into());
    }
    fn show_underline(&self, _at: Rect, _fade_ms: u32) {}
    fn hide_overlay(&self) {
        *self.ghost.borrow_mut() = None;
    }

    fn set_status(&self, _line: &str) {}
    fn set_tray(&self, _state: &TrayState) {}
    fn tray_event(&self) -> Option<TrayEvent> {
        None
    }
    fn open_dashboard(&self, _view: &str) {}
    fn toggle_flyout(&self) {}
    fn close_flyout(&self) {}

    fn load_model(&self, _id: &str) {}
    fn complete(&self, gen: u64, _prompt: String, _n_predict: u32, _cancel: CancellationToken) {
        self.requests.borrow_mut().push(gen);
    }
    fn next_tokens(&self, _prompt: String, _n: u32, answer: Answer, _cancel: CancellationToken) {
        *answer.lock().unwrap() = Some(Ok(self.opinion.borrow().clone()));
    }
}

/// Where the simulated clocks begin.
static START: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);

struct Scene {
    sim: Rc<Sim>,
    app: App,
    keys: Receiver<Stamped>,
    dir: PathBuf,
}

impl Drop for Scene {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The app with the model ready, and the first of `fields` in front.
fn scene(fields: Vec<Field>) -> Scene {
    static N: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!("cc-scene-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    std::fs::create_dir_all(profile_dir(&dir)).unwrap();
    let (tx, keys) = unbounded();
    let swallow = Arc::new(SwallowState::default());
    let sim = Rc::new(Sim {
        router: Router::new(tx, swallow.clone()),
        now: Cell::new(*START + Duration::from_secs(5)),
        fields: RefCell::new(fields),
        focus: Cell::new(0),
        pointer_keys: Cell::new(false),
        ghost: RefCell::default(),
        requests: RefCell::default(),
        opinion: RefCell::default(),
        meanwhile: RefCell::default(),
    });
    let store = Store::open(&dir.join("events.db")).unwrap();
    let app = App::new(sim.clone(), swallow, Settings::default(), store, &dir, Arc::default(), unbounded().1);
    let mut scene = Scene { sim, app, keys, dir };
    scene.app.on_engine(Event::Status(Status::Ready { model: DEFAULT_MODEL.into() }));
    scene.wait(200);
    // The user clicks into the field.
    scene.sim.router.click();
    scene.wait(300);
    scene
}

fn notepad() -> Field {
    field(1, 1, "notepad.exe")
}

fn editor() -> Field {
    field(1, 1, "code.exe")
}

impl Scene {
    /// One turn of the main loop, as in `run`.
    fn turn(&mut self) {
        match self.keys.try_recv() {
            Ok((seq, ev)) => self.app.on_key(seq, ev),
            Err(_) => self.sim.pass(Duration::from_millis(20)),
        }
        self.app.tick();
    }

    fn wait(&mut self, ms: u64) {
        let until = self.sim.now() + Duration::from_millis(ms);
        while self.sim.now() < until || !self.keys.is_empty() {
            self.turn();
        }
    }

    fn press(&mut self, key: Key) {
        self.sim.press(key);
        self.wait(60);
    }

    fn types(&mut self, text: &str) {
        for c in text.chars() {
            self.press(if c == '\n' { Plain(ENTER) } else { Char(c) });
        }
    }

    fn switch_to(&mut self, field: usize) {
        self.sim.focus.set(field);
    }

    /// Lets `happening` happen at the next `when` inside the main loop's work.
    fn meanwhile(&mut self, when: When, happening: impl FnOnce(&Sim) + 'static) {
        self.sim.meanwhile.borrow_mut().push_back((when, Box::new(happening)));
    }

    fn token(&mut self, text: &str, probability: f32) {
        let gen = self.sim.requests.borrow().last().copied().expect("a request to the model");
        self.app.on_engine(Event::Token { gen, text: text.into(), logprob: Some(probability.ln()) });
        self.app.tick();
    }

    /// The model writes `text`, a word at a time with the space before it.
    fn suggests(&mut self, text: &str) {
        self.wait(200);
        text.split(' ').for_each(|word| self.token(&format!(" {word}"), 0.6));
    }

    fn done(&mut self, text: &str) {
        let gen = self.sim.requests.borrow().last().copied().unwrap();
        let result = Ok(Completion { text: format!(" {text}"), mean_logprob: Some(0.6f32.ln()), ..Completion::default() });
        self.app.on_engine(Event::Done { gen, result });
        self.app.tick();
    }

    fn ghost(&self) -> Option<String> {
        self.sim.ghost.borrow().clone()
    }

    /// Shown, taken, typed by the user, undone, ignored.
    fn counts(&self) -> [u64; 5] {
        let m = self.app.store.metrics(None).unwrap();
        [m.completions_shown, m.completions_accepted, m.completions_typed, m.completions_undone, m.completions_ignored]
    }
}

// ---- fixes ----

#[test]
fn a_typo_is_fixed_and_backspace_takes_the_fix_back() {
    for app in ["code.exe", "notepad.exe", "windowsterminal.exe"] {
        let mut s = scene(vec![Field { readable: app != "windowsterminal.exe", ..field(1, 1, app) }]);
        s.types("so thhe ");
        assert_eq!(s.sim.text(0), "so the ", "{app}");
        s.press(Plain(BACK));
        assert_eq!(s.sim.text(0), "so thhe ", "{app}");
        s.press(Plain(BACK));
        assert_eq!(s.sim.text(0), "so thhe", "{app}: the second one is a Backspace");
    }
}

#[test]
fn ctrl_alt_z_undoes_the_last_fix_and_is_the_apps_otherwise() {
    let mut s = scene(vec![editor()]);
    s.types("so ");
    s.press(CtrlAlt(VK_Z));
    assert_eq!(s.sim.fields.borrow()[0].shortcuts, [CtrlAlt(VK_Z)], "nothing to undo");
    s.wait(300);
    s.types("thhe ");
    s.wait(8000);
    s.press(CtrlAlt(VK_Z));
    assert_eq!(s.sim.text(0), "so thhe ", "also when Backspace no longer does");
    s.press(CtrlAlt(VK_Z));
    s.wait(300);
    s.types("soo ");
    s.app.on_tray(TrayEvent::PauseMinutes(1));
    s.press(CtrlAlt(VK_Z));
    assert_eq!(s.sim.fields.borrow()[0].shortcuts.len(), 3, "while paused it is not taken either");
}

#[test]
fn keys_typed_while_a_fix_goes_in_come_after_it() {
    for app in [editor(), notepad()] {
        for when in [When::Sleep, When::Read, When::Typed] {
            let mut s = scene(vec![app.clone()]);
            s.types("so thhe");
            s.meanwhile(when, |sim| "cta".chars().for_each(|c| sim.press(Char(c))));
            s.types(" ");
            s.meanwhile(When::Typed, |sim| sim.press(Char('!')));
            s.types(" ");
            s.wait(500);
            let text = s.sim.text(0);
            assert!(text.starts_with("so the cta "), "{} {when:?}: {text:?}", app.exe);
        }
    }
}

#[test]
fn a_window_that_comes_to_the_front_gets_nothing_of_a_fix() {
    for when in [When::Sleep, When::Read] {
        let mut s = scene(vec![editor(), field(2, 1, "mail.exe")]);
        s.types("so thhe");
        s.meanwhile(when, |sim| sim.focus.set(1));
        s.types(" ");
        s.wait(500);
        assert_eq!((s.sim.text(0), s.sim.text(1)), ("so thhe ".into(), String::new()), "{when:?}");
        s.types("soo ");
        assert_eq!(s.sim.text(1), "so ", "{when:?}: and fixing goes on there");
    }
}

#[test]
fn a_terminal_that_comes_to_the_front_gets_nothing_of_a_fix() {
    // Neither gives its text, so only the window says that it is another one.
    let terminal = |window| Field { readable: false, ..field(window, 1, "windowsterminal.exe") };
    let mut s = scene(vec![terminal(1), Field { text: "rm thhe ".into(), ..terminal(2) }]);
    s.types("so thhe");
    s.meanwhile(When::Sleep, |sim| sim.focus.set(1));
    s.types(" ");
    s.wait(500);
    assert_eq!((s.sim.text(0), s.sim.text(1)), ("so thhe ".into(), "rm thhe ".into()));
}

#[test]
fn an_undo_belongs_to_its_window() {
    let mut s = scene(vec![editor(), Field { text: "mail".into(), ..field(2, 1, "mail.exe") }]);
    s.types("so thhe ");
    s.switch_to(1);
    s.press(Plain(BACK));
    assert_eq!((s.sim.text(0), s.sim.text(1)), ("so the ".into(), "mai".into()));
}

#[test]
fn keys_held_while_the_app_is_stuck_are_typed_once_and_in_order() {
    for app in [editor(), notepad()] {
        for when in [When::Sleep, When::Read, When::Typed] {
            let mut s = scene(vec![app.clone()]);
            s.types("so thhe");
            s.meanwhile(when, |sim| {
                "ca".chars().for_each(|c| sim.press(Char(c)));
                sim.hook_timer(500);
                sim.press(Char('t'));
                sim.hook_timer(5000);
                sim.press(Char('s'));
            });
            s.types(" ");
            s.wait(500);
            let text = s.sim.text(0);
            assert!(text.ends_with("cats"), "{} {when:?}: {text:?}", app.exe);
            assert!(!s.app.swallow.capturing());
            // The app reads the field again and goes on.
            s.types(" soo ");
            assert!(s.sim.text(0).ends_with("cats so "), "{} {when:?}: {:?}", app.exe, s.sim.text(0));
        }
    }
}

#[test]
fn text_from_another_program_is_read_before_the_next_fix() {
    let mut s = scene(vec![editor()]);
    s.types("so ");
    for c in "pasted".chars() {
        s.sim.router.foreign(0x41);
        s.sim.reach_app(Char(c));
    }
    s.wait(300);
    assert_eq!(s.app.shadow.text(), "so pasted", "without waiting for a key of the user");
    s.types(" thhe ");
    assert_eq!(s.sim.text(0), "so pasted the ");
}

#[test]
fn letters_that_steer_the_pointer_do_not_become_text() {
    let mut s = scene(vec![Field { readable: false, ..field(1, 1, "windowsterminal.exe") }]);
    s.sim.pointer_keys.set(true);
    s.types("so th");
    // The other program swallows Caps Lock and the letter after the hook has seen them.
    let now = s.sim.hook_ms();
    s.sim.router.follow_caps(CAPS, true, now);
    let press = Press { vk: 0x46, ctrl: false, alt: false, win: false, window: 1, now };
    assert!(!s.sim.router.press(press, || true, || Typed::Text('h'.into())));
    s.sim.router.follow_caps(CAPS, false, now);
    s.wait(300);
    s.types("e ");
    assert_eq!(s.sim.text(0), "so the ", "there was no `thhe` to fix");
    s.types("soo ");
    assert_eq!(s.sim.text(0), "so the so ");
}

// ---- suggestions ----

#[test]
fn a_suggestion_that_cannot_be_drawn_neither_counts_nor_takes_the_tab() {
    let mut s = scene(vec![Field { caret_known: false, ..editor() }]);
    s.types("the quick ");
    s.suggests("brown fox jumps over");
    s.done("brown fox jumps over");
    assert_eq!(s.ghost(), None);
    s.press(Plain(TAB));
    assert_eq!(s.sim.text(0), "the quick \t");
    s.types("x");
    assert_eq!(s.counts(), [0; 5]);
}

#[test]
fn one_taken_while_the_model_still_writes_counts_as_taken() {
    let mut s = scene(vec![editor()]);
    s.types("the quick ");
    s.suggests("brown fox jumps");
    assert_eq!(s.ghost().as_deref(), Some("brown fox jumps"));
    s.press(Plain(TAB));
    assert_eq!(s.sim.text(0), "the quick brown fox jumps");
    assert_eq!(s.counts(), [1, 1, 0, 0, 0]);
    assert_eq!(s.app.store.metrics(None).unwrap().chars_saved, 15);
}

#[test]
fn keys_typed_right_after_tab_come_after_the_suggestion() {
    let mut s = scene(vec![editor()]);
    s.types("the quick ");
    s.suggests("brown fox jumps");
    s.meanwhile(When::Focus, |sim| " o".chars().for_each(|c| sim.press(Char(c))));
    s.press(Plain(TAB));
    s.types("ver");
    s.wait(200);
    assert_eq!(s.sim.text(0), "the quick brown fox jumps over");
}

#[test]
fn a_word_taken_counts_as_that_word() {
    let mut s = scene(vec![editor()]);
    s.types("the quick ");
    s.suggests("brown fox jumps");
    s.done("brown fox jumps");
    s.press(Ctrl(TAB));
    assert_eq!(s.ghost().as_deref(), Some("fox jumps"));
    s.types("dog");
    assert_eq!(s.sim.text(0), "the quick brown dog");
    assert_eq!(s.counts(), [1, 1, 0, 0, 0]);
    assert_eq!(s.app.store.recent_accepted(1, None).unwrap(), ["brown "]);
}

#[test]
fn passed_over_typed_and_unknown_are_counted_apart() {
    let mut s = scene(vec![editor(), field(2, 1, "mail.exe")]);
    let offer = |s: &mut Scene| {
        s.types("the quick ");
        s.suggests("brown fox jumps");
        assert!(s.ghost().is_some());
    };
    offer(&mut s);
    s.types("red ");
    assert_eq!(s.counts(), [1, 0, 0, 0, 1], "ignored");
    offer(&mut s);
    s.press(Plain(ESC));
    assert_eq!(s.counts(), [2, 0, 0, 0, 2], "put away with Esc");
    offer(&mut s);
    s.types("brown cow ");
    assert_eq!(s.counts(), [3, 0, 1, 0, 2], "typed");
    offer(&mut s);
    s.sim.router.wheel();
    s.wait(60);
    assert_eq!((s.ghost(), s.counts()), (None, [4, 0, 1, 0, 2]), "the text moved away under it");
    s.types("x ");
    offer(&mut s);
    s.switch_to(1);
    s.wait(60);
    assert_eq!((s.ghost(), s.counts()), (None, [5, 0, 1, 0, 2]), "another window");
}

#[test]
fn text_taken_and_deleted_again_counts_as_undone() {
    let taken = |s: &mut Scene| {
        s.types("the quick ");
        s.suggests("brown fox jumps");
        s.press(Plain(TAB));
    };
    let mut s = scene(vec![editor()]);
    taken(&mut s);
    (0..5).for_each(|_| s.press(Plain(BACK)));
    assert_eq!(s.counts(), [1, 1, 0, 0, 0], "a word of it changed");
    (0..3).for_each(|_| s.press(Plain(BACK)));
    assert_eq!(s.counts(), [1, 0, 0, 1, 0]);
    s.types(". ");
    taken(&mut s);
    s.press(Ctrl(VK_Z));
    assert_eq!(s.counts(), [2, 0, 0, 2, 0]);
    s.wait(300);
    s.types(". ");
    taken(&mut s);
    s.wait(11_000);
    (0..12).for_each(|_| s.press(Plain(BACK)));
    assert_eq!(s.counts(), [3, 1, 0, 2, 0], "later it is ordinary editing");
}

#[test]
fn a_page_that_moves_the_focus_by_itself_does_not_get_the_suggestion() {
    let mut s = scene(vec![field(1, 1, "chrome.exe"), field(1, 2, "chrome.exe")]);
    s.types("the quick ");
    s.suggests("brown fox jumps");
    s.switch_to(1);
    s.press(Plain(TAB));
    assert_eq!((s.sim.text(0), s.sim.text(1)), ("the quick ".into(), String::new()));
    assert_eq!((s.ghost(), s.counts()), (None, [1, 0, 0, 0, 0]));
    s.wait(300);
    s.types("soo ");
    assert_eq!(s.sim.text(1), "so ");
}

#[test]
fn the_wheel_does_not_take_the_undo_away() {
    let mut s = scene(vec![editor()]);
    s.types("so thhe ");
    s.sim.router.wheel();
    s.press(Plain(BACK));
    assert_eq!(s.sim.text(0), "so thhe ");
}

// ---- everything at once ----

/// A small fixed-seed generator, so a failure can be run again.
struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % sides
    }
}

/// Fast typing with typos into two windows, while windows change, the wheel turns, suggestions
/// come and go, and the main loop gets stuck in the middle of its work. Each word has to stand
/// where it was typed, as typed or fixed, whatever happens.
fn no_key_is_lost_doubled_or_misplaced(seeds: std::ops::Range<u64>) {
    const WORDS: [(&str, &str); 7] =
        [("thhe", "the"), ("soo", "so"), ("cat", "cat"), ("wwith", "with"), ("quick", "quick"), ("andd", "and"), ("a", "a")];
    for seed in seeds {
        let mut dice = Dice(0x9E37_79B9_7F4A_7C15u64.wrapping_mul(seed));
        let mut s = scene(vec![editor(), field(2, 1, if seed % 2 == 0 { "notepad.exe" } else { "mail.exe" })]);
        let mut expected: [Vec<(&str, &str)>; 2] = Default::default();
        let mut at = 0;
        for _ in 0..40 {
            let word = WORDS[dice.roll(7) as usize];
            expected[at].push(word);
            let keys: Rc<RefCell<VecDeque<char>>> = Rc::new(RefCell::new(word.0.chars().chain([' ']).collect()));
            loop {
                let Some(c) = keys.borrow_mut().pop_front() else { break };
                if dice.roll(6) == 0 {
                    // The next keys come while the app is busy, and it may get stuck then.
                    let when = [When::Focus, When::Read, When::Sleep, When::Typed][dice.roll(4) as usize];
                    // Stuck in the middle of a slow edit it leaves a word cut short, see
                    // `keys_held_while_the_app_is_stuck_are_typed_once_and_in_order`.
                    let stuck = when != When::Typed && dice.roll(3) == 0;
                    s.sim.meanwhile.borrow_mut().clear();
                    let keys = keys.clone();
                    s.meanwhile(when, move |sim| {
                        let next = || keys.borrow_mut().pop_front().into_iter().for_each(|c| sim.press(Char(c)));
                        next();
                        next();
                        if stuck {
                            sim.hook_timer(5000);
                            next();
                        }
                    });
                }
                s.sim.press(Char(c));
                match dice.roll(5) {
                    0 => {}
                    1 => s.wait(20),
                    n => s.wait(n * 40),
                }
            }
            match dice.roll(12) {
                0 | 1 => {
                    s.wait(400);
                    at = 1 - at;
                    s.switch_to(at);
                    if dice.roll(2) == 0 {
                        s.sim.router.click();
                    }
                }
                2 => s.sim.router.wheel(),
                3 => {
                    s.wait(200);
                    if !s.sim.requests.borrow().is_empty() {
                        [" brown", " fox", " jumps"].into_iter().for_each(|w| s.token(w, 0.6));
                    }
                }
                _ => {}
            }
        }
        s.wait(3000);
        let mut fixed = 0;
        for (at, words) in expected.iter().enumerate() {
            let text = s.sim.text(at);
            let got: Vec<&str> = text.split_terminator(' ').collect();
            assert_eq!(got.len(), words.len(), "seed {seed}, window {at}: {text:?} for {words:?}");
            for (got, (typed, fix)) in got.iter().zip(words) {
                assert!(got == typed || got == fix, "seed {seed}, window {at}: {got:?} for {typed:?} in {text:?}");
                fixed += u32::from(got == fix && fix != typed);
            }
        }
        assert!(fixed >= 5, "seed {seed}: only {fixed} fixes");
    }
}

/// In parts, which run side by side.
#[test]
fn no_key_is_lost_doubled_or_misplaced_1() {
    no_key_is_lost_doubled_or_misplaced(1..16);
}
#[test]
fn no_key_is_lost_doubled_or_misplaced_2() {
    no_key_is_lost_doubled_or_misplaced(16..31);
}
#[test]
fn no_key_is_lost_doubled_or_misplaced_3() {
    no_key_is_lost_doubled_or_misplaced(31..46);
}
#[test]
fn no_key_is_lost_doubled_or_misplaced_4() {
    no_key_is_lost_doubled_or_misplaced(46..61);
}

#[test]
fn home_and_enter_reach_the_app() {
    let mut s = scene(vec![editor()]);
    s.types("so thhe\nthhe ");
    assert_eq!(s.sim.text(0), "so thhe\nthe ", "nothing is fixed after Enter");
    s.press(Plain(HOME));
    assert_eq!(s.sim.fields.borrow()[0].shortcuts, [Plain(HOME)]);
}
