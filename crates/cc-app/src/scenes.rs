//! The main loop on a desktop made of plain data: the user's keys go through the decisions of
//! the real hook ([`Router`]), and what they and the app type ends up in simulated fields. The
//! clock only moves when a scene says so. Things can be made to happen in the middle of a fix.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use anyhow::Result;
use cc_context::{FocusInfo, Rect};
use cc_hook::{Press, Router, Stamped, Turn, Typed};
use cc_overlay::Painted;

use super::*;
use crate::desk::GoOn;

const TAB: u32 = 0x09;
const ENTER: u32 = 0x0D;
const BACK: u32 = 0x08;
const ESC: u32 = 0x1B;
const HOME: u32 = 0x24;
const CAPS: u32 = 0x14;
const LCTRL: u32 = 0xA2;
const Z: u32 = 0x5A;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Key {
    Char(char),
    Plain(u32),
    Ctrl(u32),
    CtrlShift(u32),
    CtrlAlt(u32),
    Alt(u32),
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
    /// It may type, and has not yet.
    Send,
    /// Right after a key of its own went in.
    Typed,
}

type Happening = Box<dyn FnOnce(&Sim)>;

/// What becomes of the ghosts that the app draws.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Screen {
    Works,
    /// They are on their way until `Sim::paint`.
    Slow,
    Fails,
}

struct Sim {
    router: Router,
    now: Cell<Instant>,
    fields: RefCell<Vec<Field>>,
    focus: Cell<usize>,
    pointer_keys: Cell<bool>,
    ghost: RefCell<Option<String>>,
    screen: Cell<Screen>,
    asked: Cell<u64>,
    on_its_way: RefCell<Option<(u64, String)>>,
    painted: Cell<Painted>,
    /// The app is sending a key. What the user does waits for that: the hook lets it in first.
    sending: Cell<bool>,
    waiting: RefCell<Vec<Happening>>,
    /// What the user did: the key, None for the mouse, and the ghost that was on the screen
    /// when the app swallowed that key.
    log: RefCell<Vec<(Option<Key>, Option<String>)>>,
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

    /// What happens while the app sends a key, and what the user does then.
    fn send(&self, turn: Turn, key: impl FnOnce()) {
        self.sending.set(true);
        self.happens(When::Send);
        key();
        drop(turn);
        self.sending.set(false);
        for happening in self.waiting.take() {
            happening(self);
        }
    }

    /// The user presses a key.
    fn press(&self, key: Key) {
        if self.sending.get() && !matches!(key, Char(_) | Plain(BACK | ENTER)) {
            self.waiting.borrow_mut().push(Box::new(move |sim| sim.press(key)));
            return;
        }
        let (vk, ctrl, alt, shift) = match key {
            Char(_) => (0x41, false, false, false),
            Plain(vk) => (vk, false, false, false),
            Ctrl(vk) => (vk, true, false, false),
            CtrlShift(vk) => (vk, true, false, true),
            CtrlAlt(vk) => (vk, true, true, false),
            Alt(vk) => (vk, false, true, false),
        };
        let now = self.hook_ms();
        self.router.follow(vk, true, now);
        let press = Press { vk, ctrl, alt, win: false, shift, window: self.foreground(), now };
        let typed = || if let Char(c) = key { Typed::Text(c.into()) } else { Typed::Nothing };
        let ghost = self.ghost.borrow().clone();
        let swallowed = self.router.press(press, || self.pointer_keys.get(), typed);
        self.log.borrow_mut().push((Some(key), ghost.filter(|_| swallowed)));
        if !swallowed {
            self.reach_app(key);
        }
        self.router.follow(vk, false, now);
    }

    /// The user clicks into a field.
    fn click(&self, field: usize) {
        if self.sending.get() {
            self.waiting.borrow_mut().push(Box::new(move |sim| sim.click(field)));
            return;
        }
        self.router.click(self.foreground());
        self.log.borrow_mut().push((None, None));
        self.focus.set(field);
    }

    fn wheel(&self) {
        self.router.wheel();
        self.log.borrow_mut().push((None, None));
    }

    /// The picture on its way reaches the screen.
    fn paint(&self) {
        if let Some((number, text)) = self.on_its_way.take() {
            *self.ghost.borrow_mut() = Some(text);
            self.painted.set(Painted { shown: number, at: Some(self.now()), ..self.painted.get() });
        }
    }

    /// The hook thread types.
    fn give_back(&self, keys: &str) {
        keys.chars().for_each(|c| self.reach_app(if c == '\u{8}' { Plain(BACK) } else { Char(c) }));
    }

    fn reach_app(&self, key: Key) {
        let field = &mut self.fields.borrow_mut()[self.focus.get()];
        match key {
            Char(c) => field.text.push(c),
            Plain(ENTER) => field.text.push('\n'),
            Plain(TAB) => field.text.push('\t'),
            Plain(BACK) => drop(field.text.pop()),
            Plain(LCTRL) => {}
            other => field.shortcuts.push(other),
        }
    }

    /// The hook thread's timer, `later` than now.
    fn hook_timer(&self, later: u64) {
        self.router.free_stuck_keys(cc_hook::now_ms() + later, self.foreground());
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
    fn retype<'t>(&self, delete: usize, text: &str, go_on: GoOn<'_, 't>) -> Result<Option<usize>> {
        let mut deleted = 0;
        for (backspaces, piece) in cc_inject::edit_pieces(delete, text) {
            let Some(turn) = go_on() else { return Ok(Some(deleted)) };
            self.send(turn, || {
                (0..backspaces).for_each(|_| self.reach_app(Plain(BACK)));
                piece.chars().for_each(|c| self.reach_app(Char(c)));
            });
            deleted += backspaces;
            self.happens(When::Typed);
        }
        Ok(None)
    }
    fn backspace<'t>(&self, n: usize, gap: Duration, go_on: GoOn<'_, 't>) -> Result<usize> {
        for done in 0..n {
            let Some(turn) = go_on() else { return Ok(done) };
            self.send(turn, || self.reach_app(Plain(BACK)));
            self.pass(gap);
            self.happens(When::Typed);
        }
        Ok(n)
    }
    fn type_text<'t>(&self, text: &str, _how: How, gap: Duration, go_on: GoOn<'_, 't>) -> Result<bool> {
        let key = |c| self.reach_app(if c == '\n' { Plain(ENTER) } else { Char(c) });
        let pieces = if gap.is_zero() { cc_inject::pieces(text) } else { text.split_inclusive(|_| true).collect() };
        for piece in pieces {
            let Some(turn) = go_on() else { return Ok(false) };
            self.send(turn, || piece.chars().for_each(key));
            if !gap.is_zero() {
                self.pass(gap);
                self.happens(When::Typed);
            }
        }
        Ok(true)
    }

    fn show_ghost(&self, text: &str, _x: i32, _y: i32, _style: &GhostStyle) -> u64 {
        let number = self.asked.get() + 1;
        self.asked.set(number);
        let painted = self.painted.get();
        match self.screen.get() {
            screen @ (Screen::Works | Screen::Slow) => {
                *self.on_its_way.borrow_mut() = Some((number, text.into()));
                if screen == Screen::Works {
                    self.paint();
                }
            }
            Screen::Fails => {
                *self.ghost.borrow_mut() = None;
                self.painted.set(Painted { failed: number, ..painted });
            }
        }
        number
    }
    fn painted(&self) -> Painted {
        self.painted.get()
    }
    fn show_underline(&self, _at: Rect, _fade_ms: u32) {}
    fn hide_overlay(&self) {
        *self.on_its_way.borrow_mut() = None;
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
    /// Last, so that the app has closed its files when the folder goes.
    _dir: TempDir,
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        static N: AtomicU32 = AtomicU32::new(0);
        let name = format!("cc-scene-{}-{}-{}", std::process::id(), unix_ms(), N.fetch_add(1, Ordering::Relaxed));
        let dir = std::env::temp_dir().join(name);
        std::fs::create_dir_all(profile_dir(&dir)).unwrap();
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The app with the model ready, and the first of `fields` in front.
fn scene(fields: Vec<Field>) -> Scene {
    let dir = TempDir::new();
    let (tx, keys) = unbounded();
    let swallow = Arc::new(SwallowState::with_keys(|_| true));
    let sim = Rc::new_cyclic(|sim: &std::rc::Weak<Sim>| Sim {
        router: Router::new(tx, swallow.clone(), {
            let sim = sim.clone();
            move |keys: &str, _, _| sim.upgrade().unwrap().give_back(keys)
        }, std::thread::yield_now),
        now: Cell::new(*START + Duration::from_secs(5)),
        fields: RefCell::new(fields),
        focus: Cell::new(0),
        pointer_keys: Cell::new(false),
        ghost: RefCell::default(),
        screen: Cell::new(Screen::Works),
        asked: Cell::new(0),
        on_its_way: RefCell::default(),
        sending: Cell::new(false),
        waiting: RefCell::default(),
        log: RefCell::default(),
        painted: Cell::default(),
        requests: RefCell::default(),
        opinion: RefCell::default(),
        meanwhile: RefCell::default(),
    });
    let store = Store::open(&dir.0.join("events.db")).unwrap();
    let app = App::new(sim.clone(), swallow, Settings::default(), store, &dir.0, Arc::default(), unbounded().1);
    let mut scene = Scene { sim, app, keys, _dir: dir };
    scene.app.on_engine(Event::Status(Status::Ready { model: DEFAULT_MODEL.into() }));
    scene.wait(200);
    // The user clicks into the field.
    scene.sim.click(0);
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
        s.wait(100);
        assert!(!s.app.swallow.capturing(), "{app}: the keys are free again at once");
        s.press(Plain(BACK));
        assert_eq!(s.sim.text(0), "so thhe", "{app}: the second one is a Backspace");
    }
}

#[test]
fn ctrl_alt_z_undoes_the_last_fix_and_is_the_apps_otherwise() {
    let mut s = scene(vec![editor()]);
    s.types("so ");
    s.press(CtrlAlt(Z));
    assert_eq!(s.sim.fields.borrow()[0].shortcuts, [CtrlAlt(Z)], "nothing to undo");
    s.wait(300);
    s.types("thhe ");
    s.wait(8000);
    s.press(CtrlAlt(Z));
    assert_eq!(s.sim.text(0), "so thhe ", "also when Backspace no longer does");
    s.press(CtrlAlt(Z));
    s.wait(300);
    s.types("soo ");
    s.app.on_tray(TrayEvent::PauseMinutes(1));
    s.press(CtrlAlt(Z));
    assert_eq!(s.sim.fields.borrow()[0].shortcuts.len(), 3, "while paused it is not taken either");
}

#[test]
fn keys_typed_while_a_fix_goes_in_come_after_it() {
    for app in [editor(), notepad()] {
        for when in [When::Sleep, When::Read, When::Send, When::Typed] {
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
fn a_window_that_comes_to_the_front_during_a_slow_fix_stops_it() {
    for keys_in in 0..8 {
        let mut s = scene(vec![notepad(), Field { text: "dear thhe ".into(), ..field(2, 1, "mail.exe") }]);
        s.types("so thhe");
        (0..keys_in).for_each(|_| s.meanwhile(When::Typed, |_| {}));
        s.meanwhile(When::Typed, |sim| sim.focus.set(1));
        s.types(" ");
        s.wait(500);
        assert_eq!(s.sim.text(1), "dear thhe ", "after {keys_in} keys");
    }
}

#[test]
fn a_click_during_a_long_fix_does_not_get_the_rest_of_it() {
    let long = "with kind regards from all of us here at the office in the old town";
    let mut ends = std::collections::BTreeSet::new();
    for pieces_in in 0..8 {
        let mut s = scene(vec![field(1, 1, "code.exe"), field(1, 2, "code.exe")]);
        s.app.auto.add("wkrg", long);
        s.types("so wkrg");
        (0..pieces_in).for_each(|_| s.meanwhile(When::Typed, |_| {}));
        s.meanwhile(When::Typed, |sim| sim.click(1));
        s.types(" ");
        s.wait(500);
        let text = s.sim.text(0);
        let typed = text.strip_prefix("so ").unwrap();
        assert!(format!("{long} ").starts_with(typed) && typed.ends_with(' '), "after {pieces_in} pieces: {text:?}");
        assert_eq!(s.sim.text(1), "", "after {pieces_in} pieces");
        ends.insert(typed.len());
    }
    assert!(ends.len() > 3, "{ends:?}");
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
                sim.hook_timer(0);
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
fn a_held_key_is_not_overtaken_while_it_is_being_typed() {
    // The app gets stuck between taking a key for typing and sending it, long enough for the
    // hook thread to want to type what is held.
    for app in [editor(), notepad()] {
        for before in 0..4 {
            let mut s = scene(vec![app.clone()]);
            s.types("so thhe");
            s.meanwhile(When::Sleep, |sim| "abc".chars().for_each(|c| sim.press(Char(c))));
            (0..before).for_each(|_| s.meanwhile(When::Send, |_| {}));
            s.meanwhile(When::Send, |sim| sim.hook_timer(1500));
            s.types(" ");
            s.wait(500);
            assert_eq!(s.sim.text(0), "so the abc", "{} {before}", app.exe);
        }
    }
}

#[test]
fn held_keys_go_where_they_were_typed() {
    type Overtakes = fn(&Sim);
    let cases: [(&str, Overtakes, &str, &str); 4] = [
        ("a click into another window", |sim| sim.click(1), "x", ""),
        ("Tab", |sim| sim.press(Plain(TAB)), "x\t", ""),
        ("Ctrl", |sim| sim.press(Plain(LCTRL)), "x", ""),
        // Nobody can type into it any more, and the other one must not get it.
        ("a window that comes to the front by itself", |sim| sim.focus.set(1), "", ""),
    ];
    for (name, overtakes, here, there) in cases {
        for when in [When::Sleep, When::Read, When::Send, When::Typed] {
            if when == When::Send && name.ends_with("by itself") {
                // Between the last look at the window and the key: nothing can prevent that.
                continue;
            }
            let mut s = scene(vec![editor(), field(2, 1, "mail.exe")]);
            s.types("so thhe");
            s.meanwhile(when, move |sim| {
                sim.press(Char('x'));
                overtakes(sim);
            });
            s.types(" ");
            s.wait(500);
            let word = if matches!(when, When::Send | When::Typed) { "the" } else { "thhe" };
            assert_eq!((s.sim.text(0), s.sim.text(1)), (format!("so {word} {here}"), there.to_string()), "{name}, {when:?}");
        }
    }
}

#[test]
fn a_key_waits_for_the_held_key_that_is_just_going_in() {
    // `a` and `b` are held; Tab or a click comes at the moment in which the app types `a`.
    for (overtakes, expected) in [((|sim| sim.press(Plain(TAB))) as fn(&Sim), "so the ab\t"), (|sim| sim.click(1), "so the ab")] {
        let mut s = scene(vec![field(1, 1, "chrome.exe"), field(1, 2, "chrome.exe")]);
        s.types("so thhe");
        s.meanwhile(When::Sleep, |sim| "ab".chars().for_each(|c| sim.press(Char(c))));
        s.meanwhile(When::Send, |_| {});
        s.meanwhile(When::Send, overtakes);
        s.types(" ");
        s.wait(500);
        assert_eq!((s.sim.text(0).as_str(), s.sim.text(1).as_str()), (expected, ""));
    }
}

#[test]
fn a_field_that_looks_the_same_is_not_taken_for_the_one_before() {
    // Two fields of one page, which only their elements tell apart, end with the same words.
    let page = |text: &str| Field { text: text.into(), ..field(1, 2, "chrome.exe") };
    let mut s = scene(vec![field(1, 1, "chrome.exe"), page("so the ")]);
    s.types("so thhe ");
    s.switch_to(1);
    s.press(Plain(BACK));
    s.wait(300);
    assert_eq!((s.sim.text(0).as_str(), s.sim.text(1).as_str()), ("so the ", "so the "), "undo");

    for when in [When::Sleep, When::Read] {
        let mut s = scene(vec![field(1, 1, "chrome.exe"), page("so thhe ")]);
        s.types("so thhe");
        s.meanwhile(when, |sim| sim.focus.set(1));
        s.types(" ");
        s.wait(300);
        assert_eq!((s.sim.text(0).as_str(), s.sim.text(1).as_str()), ("so thhe ", "so thhe "), "fix, {when:?}");
    }
    // One with no id of its own cannot be told from another.
    let mut s = scene(vec![field(1, 0, "chrome.exe")]);
    s.types("so thhe ");
    assert_eq!(s.sim.text(0), "so thhe ");
}

#[test]
fn a_second_backspace_at_once_comes_after_the_undo() {
    // Also while the capture for the fix itself is not over yet.
    for turns in 1..8 {
        for between in 0..3 {
            let mut s = scene(vec![editor()]);
            s.types("so thhe");
            s.sim.press(Char(' '));
            (0..turns).for_each(|_| s.turn());
            assert_eq!(s.sim.text(0), "so the ");
            s.sim.press(Plain(BACK));
            // The main loop is busy with something else for a while.
            (0..between).for_each(|_| {
                s.sim.pass(Duration::from_millis(20));
                s.app.tick();
            });
            s.sim.press(Plain(BACK));
            s.sim.press(Char('x'));
            s.wait(500);
            assert_eq!(s.sim.text(0), "so thhex", "{turns} {between}");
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
    s.sim.router.follow(CAPS, true, now);
    let press = Press { vk: 0x46, ctrl: false, alt: false, win: false, shift: false, window: 1, now };
    assert!(!s.sim.router.press(press, || true, || Typed::Text('h'.into())));
    s.sim.router.follow(CAPS, false, now);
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
fn a_suggestion_that_does_not_reach_the_screen_neither_counts_nor_takes_the_tab() {
    for screen in [Screen::Slow, Screen::Fails] {
        let mut s = scene(vec![editor()]);
        s.sim.screen.set(screen);
        s.types("the quick ");
        s.suggests("brown fox jumps");
        s.done("brown fox jumps");
        s.press(Plain(TAB));
        assert_eq!(s.sim.text(0), "the quick \t", "{screen:?}");
        s.types("x");
        assert_eq!(s.counts(), [0; 5], "{screen:?}");
    }
}

#[test]
fn tab_takes_only_what_is_on_the_screen() {
    let mut s = scene(vec![editor()]);
    s.types("the quick ");
    s.suggests("brown fox jumps");
    s.sim.screen.set(Screen::Slow);
    s.token(" over", 0.6);
    s.token(" it", 0.6);
    assert_eq!(s.ghost().as_deref(), Some("brown fox jumps"));
    s.sim.screen.set(Screen::Works);
    s.press(Plain(TAB));
    assert_eq!(s.sim.text(0), "the quick brown fox jumps");
    assert_eq!(s.ghost().as_deref(), Some(" over it"), "the rest is offered next");
}

#[test]
fn tab_takes_what_was_on_the_screen_when_it_was_pressed() {
    let mut s = scene(vec![editor()]);
    s.types("the quick ");
    s.suggests("brown fox jumps");
    s.sim.press(Plain(TAB));
    // More of it reaches the screen before the app hears of the Tab.
    s.token(" over", 0.6);
    s.wait(60);
    assert_eq!(s.sim.text(0), "the quick brown fox jumps");
}

#[test]
fn keys_typed_while_a_word_goes_in_come_before_the_rest_of_the_suggestion() {
    for (typed, text) in [('f', "the quick brown fox jumps"), ('x', "the quick brown x")] {
        let mut s = scene(vec![editor()]);
        s.types("the quick ");
        s.suggests("brown fox jumps");
        s.done("brown fox jumps");
        s.meanwhile(When::Focus, move |sim| sim.press(Char(typed)));
        s.sim.press(Ctrl(TAB));
        s.turn();
        assert_eq!(s.ghost().as_deref(), Some("fox jumps"));
        s.sim.press(Plain(TAB));
        s.wait(500);
        assert_eq!(s.sim.text(0), text);
    }
}

#[test]
fn a_ghost_typed_to_its_end_before_it_was_painted_does_not_stay() {
    for painted_before in [true, false] {
        let mut s = scene(vec![editor()]);
        s.sim.screen.set(Screen::Slow);
        s.types("the quic");
        s.suggests("quick");
        s.done("quick");
        if painted_before {
            s.sim.paint();
        }
        s.press(Char('k'));
        s.sim.paint();
        assert_eq!(s.ghost(), None, "painted before the key: {painted_before}");
        assert_eq!(s.counts(), [u64::from(painted_before), 0, u64::from(painted_before), 0, 0]);
    }
}

#[test]
fn a_ghost_painted_just_before_a_key_was_shown() {
    let mut s = scene(vec![editor()]);
    s.sim.screen.set(Screen::Slow);
    s.types("the quick ");
    s.suggests("brown fox jumps");
    s.sim.pass(Duration::from_millis(5));
    s.sim.paint();
    s.press(Char('x'));
    assert_eq!(s.counts(), [1, 0, 0, 0, 1]);
    let shown = s.app.store.recent_events(1, cc_store::EventKind::Complete).unwrap();
    assert!(shown[0].latency_ms >= 200, "{} ms, counted from the key before the question", shown[0].latency_ms);
}

#[test]
fn a_ghost_painted_after_the_wheel_was_turned_does_not_arm_tab() {
    let mut s = scene(vec![editor()]);
    s.sim.screen.set(Screen::Slow);
    s.types("the quick ");
    s.suggests("brown fox jumps");
    s.sim.wheel();
    s.sim.paint();
    s.app.tick();
    s.press(Plain(TAB));
    assert_eq!(s.sim.text(0), "the quick \t");
}

#[test]
fn a_ghost_that_can_no_longer_be_drawn_is_gone() {
    let mut s = scene(vec![editor()]);
    s.types("the quick ");
    s.suggests("brown fox jumps");
    s.sim.screen.set(Screen::Fails);
    s.token(" over", 0.6);
    s.press(Plain(TAB));
    assert_eq!(s.sim.text(0), "the quick \t");
    assert_eq!(s.counts(), [1, 0, 0, 0, 0], "it was on the screen before");
}

#[test]
fn a_suggestion_is_not_drawn_into_another_field() {
    let mut s = scene(vec![field(1, 1, "chrome.exe"), field(1, 2, "chrome.exe")]);
    s.types("the quick ");
    s.wait(200);
    s.switch_to(1);
    s.suggests("brown fox jumps");
    s.done("brown fox jumps");
    assert_eq!((s.ghost(), s.counts()), (None, [0; 5]));
    // Nor when the focus moves while it is still being written.
    s.switch_to(0);
    s.types("and ");
    s.suggests("brown fox jumps");
    assert!(s.ghost().is_some());
    s.switch_to(1);
    s.token(" over", 0.6);
    assert_eq!(s.ghost(), None);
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
fn a_click_right_after_tab_does_not_get_the_rest_of_the_suggestion() {
    let mut s = scene(vec![field(1, 1, "code.exe"), field(1, 2, "code.exe")]);
    s.types("the quick ");
    s.suggests("brown fox jumps over the lazy dog");
    s.meanwhile(When::Send, |sim| {
        sim.press(Char('x'));
        sim.click(1);
    });
    s.press(Plain(TAB));
    s.types("y");
    s.wait(500);
    assert_eq!((s.sim.text(0).as_str(), s.sim.text(1).as_str()), ("the quick brown fox jumps x", "y"));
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
    s.sim.wheel();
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
    s.press(Ctrl(Z));
    assert_eq!(s.counts(), [2, 0, 0, 2, 0]);
    s.wait(300);
    s.types(". ");
    taken(&mut s);
    s.wait(11_000);
    (0..12).for_each(|_| s.press(Plain(BACK)));
    assert_eq!(s.counts(), [3, 1, 0, 2, 0], "later it is ordinary editing");
    // Also when the rest of the suggestion was on show all the time.
    for undo in [Ctrl(Z), Plain(BACK)] {
        let mut s = scene(vec![editor()]);
        s.types("the quick ");
        s.suggests("brown fox jumps");
        s.press(Ctrl(TAB));
        s.wait(11_000);
        assert!(s.ghost().is_some());
        (0..6).for_each(|_| s.press(undo));
        assert_eq!(s.counts(), [1, 1, 0, 0, 0], "{undo:?}");
    }
}

#[test]
fn only_an_undo_of_the_app_counts_as_undone() {
    let taken = |s: &mut Scene, key| {
        s.types("the quick ");
        s.suggests("brown fox jumps");
        s.press(key);
    };
    for (key, undone) in [(Ctrl(Z), 1), (Alt(Z), 0), (CtrlShift(Z), 0)] {
        let mut s = scene(vec![editor()]);
        taken(&mut s, Plain(TAB));
        s.press(key);
        assert_eq!(s.counts(), [1, 1 - undone, 0, undone, 0], "{key:?}");
        // One word taken, and the rest still on show.
        let mut s = scene(vec![editor()]);
        taken(&mut s, Ctrl(TAB));
        s.press(key);
        assert_eq!(s.counts(), [1, 1 - undone, 0, undone, 0], "a word, {key:?}");
    }
    let mut s = scene(vec![editor()]);
    taken(&mut s, Plain(TAB));
    s.wait(200);
    s.suggests("jumps over the dog");
    assert!(s.ghost().is_some());
    (0..12).for_each(|_| s.press(Plain(BACK)));
    assert_eq!(s.counts(), [2, 0, 0, 1, 1], "also when another suggestion was on show in between");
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
    s.sim.wheel();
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
                        s.sim.click(at);
                    }
                }
                2 => s.sim.wheel(),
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
    no_key_is_lost_doubled_or_misplaced(1..7);
}
#[test]
fn no_key_is_lost_doubled_or_misplaced_2() {
    no_key_is_lost_doubled_or_misplaced(7..13);
}
#[test]
fn no_key_is_lost_doubled_or_misplaced_3() {
    no_key_is_lost_doubled_or_misplaced(13..19);
}
#[test]
fn no_key_is_lost_doubled_or_misplaced_4() {
    no_key_is_lost_doubled_or_misplaced(19..25);
}
#[test]
fn no_key_is_lost_doubled_or_misplaced_5() {
    no_key_is_lost_doubled_or_misplaced(25..31);
}
#[test]
fn no_key_is_lost_doubled_or_misplaced_6() {
    no_key_is_lost_doubled_or_misplaced(31..37);
}
#[test]
fn no_key_is_lost_doubled_or_misplaced_7() {
    no_key_is_lost_doubled_or_misplaced(37..43);
}
#[test]
fn no_key_is_lost_doubled_or_misplaced_8() {
    no_key_is_lost_doubled_or_misplaced(43..49);
}
#[test]
fn no_key_is_lost_doubled_or_misplaced_9() {
    no_key_is_lost_doubled_or_misplaced(49..55);
}
#[test]
fn no_key_is_lost_doubled_or_misplaced_10() {
    no_key_is_lost_doubled_or_misplaced(55..61);
}

/// What the field may hold after what the user did since it held `text`, while `PHRASE` was
/// suggested. The app may decline a Tab it swallowed; then the suggestion is over. A click or a
/// shortcut may stop it half way: after a piece, or after any key where it types key by key
/// (`slowly`).
const PHRASE: &str = "brown fox jumps over the lazy dog";
fn outcomes(text: String, log: &[(Option<Key>, Option<String>)], slowly: bool) -> Vec<String> {
    // The text, and how much of the suggestion stands in it as long as that is on offer.
    let mut all = vec![(text, Some(0))];
    for (i, (key, ghost)) in log.iter().enumerate() {
        let stopped = log[i + 1..].iter().any(|(key, _)| !matches!(key, Some(Char(_))));
        let mut taken = Vec::new();
        for (text, used) in &mut all {
            let rest = used.map_or("", |used| &PHRASE[used..]);
            match key {
                Some(Char(c)) => {
                    text.push(*c);
                    *used = used.filter(|_| rest.starts_with(*c)).map(|used| used + 1);
                }
                Some(Plain(TAB) | Ctrl(TAB)) if ghost.is_some() && !rest.is_empty() => {
                    let end = if *key == Some(Plain(TAB)) { rest.len() } else { ghost::next_word(rest) };
                    taken.push((format!("{text}{}", &rest[..end]), used.map(|used| used + end)));
                    if stopped {
                        let pieces = cc_inject::pieces(&rest[..end]).into_iter().scan(0, |to, piece| {
                            *to += piece.len();
                            Some(*to)
                        });
                        let parts: Vec<usize> = if slowly { (1..end).collect() } else { pieces.collect() };
                        taken.extend(parts.into_iter().map(|part| (format!("{text}{}", &rest[..part]), None)));
                    }
                    *used = None;
                }
                Some(Plain(TAB)) if ghost.is_none() => {
                    text.push('\t');
                    *used = None;
                }
                _ => *used = None,
            }
        }
        all.append(&mut taken);
    }
    all.into_iter().map(|(text, _)| text).collect()
}

/// The user types along with a suggestion, or something else, and takes it or a word of it,
/// all of that also while the app is busy and before the ghost is on the screen. What is taken
/// goes in where it was offered, whole and once, or not at all.
fn a_suggestion_goes_in_where_it_was_offered(seeds: std::ops::Range<u64>) {
    let (mut taken, mut swallowed) = (0, 0);
    for seed in seeds {
        let mut dice = Dice(0x9E37_79B9_7F4A_7C15u64.wrapping_mul(seed));
        let mut s = scene(vec![editor()]);
        let slowly = seed % 2 == 0;
        if slowly {
            s.app.bursts_fail.insert("code.exe".into());
        }
        for round in 0..20 {
            s.sim.screen.set(Screen::Works);
            s.types("\nthe quick ");
            s.wait(400);
            let before = s.sim.text(0);
            s.sim.screen.set(if dice.roll(3) == 0 { Screen::Slow } else { Screen::Works });
            s.suggests(PHRASE);
            if dice.roll(2) == 0 {
                s.done(PHRASE);
            }
            s.sim.log.borrow_mut().clear();
            let mut next = 0;
            for _ in 0..2 + dice.roll(5) {
                let mut along = |n: usize| {
                    let c = PHRASE[next.min(PHRASE.len() - 1)..].chars().next().unwrap();
                    next += n;
                    Char(c)
                };
                let key = match dice.roll(12) {
                    0..4 => Some(along(1)),
                    4 => Some(Char('x')),
                    5 | 6 => Some(Plain(TAB)),
                    7..10 => {
                        let rest = &PHRASE[next.min(PHRASE.len())..];
                        next += ghost::next_word(rest);
                        Some(Ctrl(TAB))
                    }
                    10 => Some(Plain(ESC)),
                    _ => None,
                };
                let wheel = dice.roll(2) == 0;
                let act = move |sim: &Sim| match key {
                    Some(key) => sim.press(key),
                    None if wheel => sim.wheel(),
                    None => sim.click(0),
                };
                if dice.roll(3) == 0 {
                    let when = [When::Focus, When::Read, When::Sleep, When::Send, When::Typed][dice.roll(5) as usize];
                    s.meanwhile(when, act);
                } else {
                    act(&s.sim);
                }
                if dice.roll(3) == 0 {
                    s.sim.paint();
                }
                (0..dice.roll(4)).for_each(|_| s.turn());
            }
            s.sim.meanwhile.borrow_mut().clear();
            s.wait(600);
            s.sim.paint();
            s.wait(60);
            let log = s.sim.log.borrow().clone();
            let text = s.sim.text(0);
            let possible = outcomes(before.clone(), &log, slowly);
            let at = format!("seed {seed}, round {round}: {log:?}");
            assert!(possible.contains(&text), "{at}\n{text:?} is none of {possible:?}");
            let visible = Some(s.app.ghost.clone()).filter(|_| s.app.ghost_visible);
            assert_eq!(s.ghost(), visible, "{at}");
            taken += u32::from(text != possible[0]);
            swallowed += u32::from(possible.len() > 1);
        }
    }
    assert!(taken * 3 >= swallowed * 2 && taken > 15, "{taken} of {swallowed} taken");
}

#[test]
fn a_suggestion_goes_in_where_it_was_offered_1() {
    a_suggestion_goes_in_where_it_was_offered(1..6);
}
#[test]
fn a_suggestion_goes_in_where_it_was_offered_2() {
    a_suggestion_goes_in_where_it_was_offered(6..11);
}
#[test]
fn a_suggestion_goes_in_where_it_was_offered_3() {
    a_suggestion_goes_in_where_it_was_offered(11..16);
}
#[test]
fn a_suggestion_goes_in_where_it_was_offered_4() {
    a_suggestion_goes_in_where_it_was_offered(16..21);
}
#[test]
fn a_suggestion_goes_in_where_it_was_offered_5() {
    a_suggestion_goes_in_where_it_was_offered(21..26);
}
#[test]
fn a_suggestion_goes_in_where_it_was_offered_6() {
    a_suggestion_goes_in_where_it_was_offered(26..31);
}
#[test]
fn a_suggestion_goes_in_where_it_was_offered_7() {
    a_suggestion_goes_in_where_it_was_offered(31..36);
}
#[test]
fn a_suggestion_goes_in_where_it_was_offered_8() {
    a_suggestion_goes_in_where_it_was_offered(36..41);
}

#[test]
fn home_and_enter_reach_the_app() {
    let mut s = scene(vec![editor()]);
    s.types("so thhe\nthhe ");
    assert_eq!(s.sim.text(0), "so thhe\nthe ", "nothing is fixed after Enter");
    s.press(Plain(HOME));
    assert_eq!(s.sim.fields.borrow()[0].shortcuts, [Plain(HOME)]);
}
