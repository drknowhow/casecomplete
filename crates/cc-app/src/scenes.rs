//! The main loop on a desktop made of plain data: the user's keys go through the decisions of
//! the real hook ([`Router`]), and what they and the app type ends up in simulated fields. The
//! clock only moves when a scene says so. Things can be made to happen in the middle of a fix.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use anyhow::Result;
use cc_context::{FocusInfo, Rect};
use cc_hook::{next_word, Press, Router, Turn, Typed};
use cc_inject::Put;
use cc_overlay::Painted;

use super::*;
use crate::desk::GoOn;

const TAB: u32 = 0x09;
const ENTER: u32 = 0x0D;
const BACK: u32 = 0x08;
const ESC: u32 = 0x1B;
const HOME: u32 = 0x24;
const RIGHT: u32 = 0x27;
const CAPS: u32 = 0x14;
const LSHIFT: u32 = 0xA0;
const LCTRL: u32 = 0xA2;
const Z: u32 = 0x5A;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Key {
    Char(char),
    Plain(u32),
    Shift(u32),
    Ctrl(u32),
    CtrlShift(u32),
    CtrlAlt(u32),
    Alt(u32),
}
use Key::*;

#[derive(Debug, Clone)]
struct Field {
    window: isize,
    /// A window of its own in that window, or that window.
    control: isize,
    element: u64,
    exe: &'static str,
    text: String,
    /// What stands behind the caret, None when it does not say.
    behind: Option<&'static str>,
    /// It gives its text and its caret.
    readable: bool,
    /// But never a space at its end.
    hides_spaces: bool,
    caret_known: bool,
    password: bool,
    /// It takes text without keys, as the Notepad of Windows 11 does.
    takes_text: bool,
    /// Shortcuts that reached it.
    shortcuts: Vec<Key>,
}

fn field(window: isize, element: u64, exe: &'static str) -> Field {
    Field {
        window,
        control: window,
        element,
        exe,
        text: String::new(),
        behind: Some(""),
        readable: true,
        hides_spaces: false,
        caret_known: true,
        password: false,
        takes_text: false,
        shortcuts: Vec::new(),
    }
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
    /// What the user did: the key, None for the mouse, and whether the app took it for itself.
    log: RefCell<Vec<(Option<Key>, bool)>>,
    /// The last key is held, to be typed later.
    held: Cell<bool>,
    /// Until then the app that has the focus takes in what was typed for the user, and must not
    /// be asked anything.
    busy: Cell<Instant>,
    /// The fields give this many characters less than were typed, and their caret stands there.
    lag: Cell<usize>,
    /// Where the last ghost was drawn.
    drawn_x: Cell<i32>,
    /// The sentences asked for: number and prompt.
    requests: RefCell<Vec<(u64, String)>>,
    /// The questions about a word.
    questions: RefCell<Vec<Question>>,
    /// The model's view of a word, for every question that it is asked while it is not `slow`.
    opinion: RefCell<Vec<(String, f32)>>,
    /// It knows how this goes on, and is sure of it.
    knows: Cell<&'static str>,
    slow: Cell<bool>,
    /// What went in without keys, and what the app is told about it.
    put_in: RefCell<Vec<String>>,
    put_ends: Cell<Put>,
    meanwhile: RefCell<VecDeque<(When, Happening)>>,
}

struct Question {
    prompt: String,
    answer: Answer,
    withdrawn: CancellationToken,
}

impl Sim {
    /// The next word of `knows` when `prompt` ends with the words before it, else `opinion`.
    fn view(&self, prompt: &str) -> Vec<(String, f32)> {
        let text = self.knows.get();
        let ends: Vec<usize> = text.match_indices(' ').map(|(at, _)| at).chain([text.len()]).collect();
        match ends.into_iter().rev().find(|&to| to > 0 && prompt.ends_with(&text[..to])) {
            Some(to) if to == text.len() => Vec::new(),
            Some(to) => vec![(format!(" {}", text[to..].trim_start().split(' ').next().unwrap()), 0.9f32.ln())],
            None => self.opinion.borrow().clone(),
        }
    }

    fn pass(&self, time: Duration) {
        self.now.set(self.now.get() + time);
    }

    /// The app looks at the field that has the focus.
    fn look(&self) -> std::cell::Ref<'_, Field> {
        assert!(self.now() >= self.busy.get(), "asked while it takes in what was typed");
        std::cell::Ref::map(self.fields.borrow(), |fields| &fields[self.focus.get()])
    }

    /// `n` characters went in for the user. A single one is a held key.
    fn typed_for_user(&self, n: usize) {
        if n > 1 {
            self.busy.set(self.now() + Duration::from_millis((8 * n as u64).max(100)));
        }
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
        if self.sending.get() && !matches!(key, Char(_) | Plain(BACK | ENTER) | Shift(ENTER)) {
            self.waiting.borrow_mut().push(Box::new(move |sim| sim.press(key)));
            return;
        }
        let (vk, ctrl, alt, shift) = match key {
            Char(_) => (0x41, false, false, false),
            Plain(vk) => (vk, false, false, false),
            Shift(vk) => (vk, false, false, true),
            Ctrl(vk) => (vk, true, false, false),
            CtrlShift(vk) => (vk, true, false, true),
            CtrlAlt(vk) => (vk, true, true, false),
            Alt(vk) => (vk, false, true, false),
        };
        let now = self.hook_ms();
        self.router.follow(vk, true, now);
        let press = Press { vk, ctrl, alt, win: false, shift, window: self.foreground(), now };
        let typed = || if let Char(c) = key { Typed::Text(c.into()) } else { Typed::Nothing };
        let swallowed = self.router.press(press, || self.pointer_keys.get(), typed);
        self.log.borrow_mut().push((Some(key), swallowed && !self.held.get()));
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
        self.log.borrow_mut().push((None, false));
        self.focus.set(field);
    }

    fn wheel(&self) {
        self.router.wheel();
        self.log.borrow_mut().push((None, false));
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
            Shift(ENTER) => field.text.push(cc_inject::SHIFT_ENTER),
            Plain(TAB) => field.text.push('\t'),
            Plain(BACK) => drop(field.text.pop()),
            Plain(LCTRL | LSHIFT) => {}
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
        let f = self.look();
        Some(FocusInfo {
            hwnd: f.control,
            window: f.window,
            element: f.element,
            exe: f.exe.into(),
            is_password: f.password,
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
    fn focused_control(&self) -> isize {
        self.fields.borrow()[self.focus.get()].control
    }
    fn text_before_caret(&self, max_chars: usize) -> Option<String> {
        self.happens(When::Read);
        let field = self.look();
        let len = field.text.chars().count().saturating_sub(self.lag.get());
        let text: String = field.text.chars().take(len).collect();
        let text = if field.hides_spaces { text.trim_end() } else { &text };
        let from = text.chars().count().saturating_sub(max_chars);
        field.readable.then(|| text.chars().skip(from).collect())
    }
    fn text_after_caret(&self, max_chars: usize) -> Option<String> {
        let field = self.look();
        field.behind.map(|behind| behind.chars().take(max_chars).collect())
    }
    /// A letter is 10 pixels wide, and a caret 1.
    fn caret_rect(&self) -> Option<Rect> {
        let field = self.look();
        let x = 10 * field.text.chars().count().saturating_sub(self.lag.get()) as i32;
        field.caret_known.then_some(Rect { x, y: 10, w: 1, h: 16 })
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
            self.typed_for_user(delete + text.chars().count());
            self.happens(When::Typed);
        }
        Ok(None)
    }
    fn put<'t>(&self, control: isize, text: &str, go_on: GoOn<'_, 't>) -> Option<Put> {
        let at = self.fields.borrow().iter().position(|f| f.control == control && f.takes_text)?;
        let Some(turn) = go_on() else { return Some(Put::NotIn) };
        assert_eq!(self.lag.get(), 0, "it overtakes a key");
        let ends = self.put_ends.get();
        self.send(turn, || {
            if ends == Put::In {
                self.fields.borrow_mut()[at].text.push_str(text);
            }
        });
        self.put_in.borrow_mut().push(text.into());
        self.happens(When::Typed);
        Some(ends)
    }
    fn backspace<'t>(&self, n: usize, gap: Duration, go_on: GoOn<'_, 't>) -> Result<usize> {
        for done in 0..n {
            let Some(turn) = go_on() else { return Ok(done) };
            self.send(turn, || self.reach_app(Plain(BACK)));
            self.pass(gap);
            self.typed_for_user(n);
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
            self.typed_for_user(text.chars().count());
            if !gap.is_zero() {
                self.pass(gap);
                self.happens(When::Typed);
            }
        }
        Ok(true)
    }

    fn show_ghost(&self, text: &str, x: i32, _y: i32, _style: &GhostStyle) -> u64 {
        self.drawn_x.set(x);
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
    fn complete(&self, gen: u64, prompt: String, _n_predict: u32, _cancel: CancellationToken) {
        self.requests.borrow_mut().push((gen, prompt));
    }
    fn next_tokens(&self, prompt: String, _n: u32, answer: Answer, withdrawn: CancellationToken) {
        if !self.slow.get() {
            *answer.lock().unwrap() = Some(Ok(self.view(&prompt)));
        }
        self.questions.borrow_mut().push(Question { prompt, answer, withdrawn });
    }
}

/// Where the simulated clocks begin.
static START: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);

struct Scene {
    sim: Rc<Sim>,
    app: App,
    keys: Receiver<(u64, HookEvent, Instant)>,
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
        router: Router::new(
            {
                let sim = sim.clone();
                move |seq, ev| {
                    let sim = sim.upgrade().unwrap();
                    sim.held.set(matches!(ev, HookEvent::Captured(..)));
                    tx.send((seq, ev, sim.now())).unwrap()
                }
            },
            swallow.clone(),
            {
                let sim = sim.clone();
                move |keys: &str, _, _| sim.upgrade().unwrap().give_back(keys)
            },
            std::thread::yield_now,
        ),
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
        held: Cell::new(false),
        painted: Cell::default(),
        busy: Cell::new(*START),
        lag: Cell::new(0),
        drawn_x: Cell::new(0),
        requests: RefCell::default(),
        questions: RefCell::default(),
        opinion: RefCell::default(),
        knows: Cell::new(""),
        slow: Cell::new(false),
        put_in: Default::default(),
        put_ends: Cell::new(Put::In),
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

/// The Notepad of Windows 11.
fn new_notepad() -> Field {
    Field { takes_text: true, ..notepad() }
}

fn editor() -> Field {
    field(1, 1, "code.exe")
}

impl Scene {
    /// One turn of the main loop, as in `run`.
    fn turn(&mut self) {
        match self.keys.try_recv() {
            Ok((seq, ev, at)) => {
                self.app.arrived = at;
                self.app.on_key(seq, ev);
            }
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

    /// The model answers the last question about a word, now or from here on.
    fn expects(&mut self, words: &[(&str, f32)]) {
        let view: Vec<(String, f32)> = words.iter().map(|(word, p)| (word.to_string(), p.ln())).collect();
        if let Some(last) = self.sim.questions.borrow().last() {
            *last.answer.lock().unwrap() = Some(Ok(view.clone()));
        }
        *self.sim.opinion.borrow_mut() = view;
    }

    fn token(&mut self, text: &str, probability: f32) {
        let gen = self.sim.requests.borrow().last().expect("a request to the model").0;
        self.app.on_engine(Event::Token { gen, text: text.into(), logprob: Some(probability.ln()) });
        self.app.tick();
    }

    /// The user asks for a sentence, and the model writes `text`, a word at a time with the
    /// space before it.
    fn suggests(&mut self, text: &str) {
        self.wait(200);
        let (first, rest) = text.split_once(' ').unwrap_or((text, ""));
        self.expects(&[(&format!(" {first}"), 0.5)]);
        self.sim.press(CtrlAlt(RIGHT));
        self.wait(60);
        rest.split_terminator(' ').for_each(|word| self.token(&format!(" {word}"), 0.6));
    }

    fn done(&mut self, text: &str) {
        let gen = self.sim.requests.borrow().last().unwrap().0;
        let result = Ok(Completion { text: format!(" {text}"), mean_logprob: Some(0.6f32.ln()), ..Completion::default() });
        self.app.on_engine(Event::Done { gen, result });
        self.app.tick();
    }

    /// The questions about a word that hold `text`.
    fn asked_about(&self, text: &str) -> Vec<String> {
        self.sim.questions.borrow().iter().map(|q| q.prompt.clone()).filter(|p| p.contains(text)).collect()
    }

    fn ghost(&self) -> Option<String> {
        self.sim.ghost.borrow().clone()
    }

    /// How long the last suggestion took from the key to the screen, in milliseconds.
    fn latency(&self) -> u32 {
        self.app.store.recent_events(1, cc_store::EventKind::Complete).unwrap()[0].latency_ms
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
    for app in [editor(), notepad(), new_notepad()] {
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
fn another_window_or_control_that_gets_the_focus_during_a_slow_fix_stops_it() {
    // The second one is another control in the same window, such as a search box.
    for other in [field(2, 1, "mail.exe"), Field { control: 12, ..field(1, 2, "notepad.exe") }] {
        for keys_in in 0..8 {
            let mut s = scene(vec![notepad(), Field { text: "dear thhe ".into(), ..other.clone() }]);
            s.types("so thhe");
            (0..keys_in).for_each(|_| s.meanwhile(When::Typed, |_| {}));
            s.meanwhile(When::Typed, |sim| sim.focus.set(1));
            s.types(" ");
            s.wait(500);
            assert_eq!(s.sim.text(1), "dear thhe ", "{} after {keys_in} keys", other.exe);
        }
    }
}

#[test]
fn notepad_gets_a_word_without_keys_and_a_fix_with_them() {
    let word = |s: &mut Scene| {
        s.sim.knows.set("the quick brown fox");
        s.types("the ");
        s.wait(400);
        s.types("quick ");
        s.wait(400);
        assert_eq!(s.ghost().as_deref(), Some("brown"));
    };
    let mut s = scene(vec![new_notepad()]);
    word(&mut s);
    s.press(Plain(TAB));
    s.wait(400);
    s.types(" andd ");
    s.wait(300);
    assert_eq!(s.sim.text(0), "the quick brown and ");
    assert_eq!(*s.sim.put_in.borrow(), ["brown"]);
    // It would overtake a key that has not arrived. The field catches up, or says nothing.
    for readable in [true, false] {
        let mut s = scene(vec![Field { readable, ..new_notepad() }]);
        word(&mut s);
        if readable {
            s.sim.lag.set(1);
            s.meanwhile(When::Sleep, |sim| sim.lag.set(0));
        }
        s.press(Plain(TAB));
        s.wait(400);
        assert_eq!((s.sim.text(0).as_str(), s.sim.put_in.borrow().len()), ("the quick brown", usize::from(readable)));
    }
    // One that never gives the space at its end can't show that it is there. And other apps get
    // the same keys as always.
    for field in [Field { hides_spaces: true, ..new_notepad() }, Field { takes_text: true, ..editor() }] {
        let mut s = scene(vec![field]);
        word(&mut s);
        s.press(Plain(TAB));
        s.wait(400);
        assert_eq!((s.sim.text(0).as_str(), s.sim.put_in.borrow().len()), ("the quick brown", 0));
    }
}

#[test]
fn a_word_goes_into_notepad_whole_in_a_short_and_a_long_text() {
    for before in [String::new(), "we meet at the old town hall ".repeat(50)] {
        let mut s = scene(vec![Field { text: before.clone(), ..new_notepad() }]);
        s.sim.knows.set("the quick brown fox");
        s.types("the ");
        s.wait(400);
        s.press(Plain(TAB));
        s.wait(400);
        assert!(s.sim.text(0).ends_with(" the quick") || s.sim.text(0) == "the quick");
        assert_eq!(*s.sim.put_in.borrow(), ["quick"], "after {} characters", before.len());
    }
}

#[test]
fn what_did_not_go_into_notepad_is_not_taken_for_text() {
    for ends in [Put::NotIn, Put::Unsure] {
        let mut s = scene(vec![new_notepad()]);
        s.sim.put_ends.set(ends);
        s.sim.knows.set("the quick brown fox");
        s.types("the quick ");
        s.wait(400);
        s.press(Plain(TAB));
        assert!(s.sim.put_in.borrow().len() == 1 && !s.app.shadow.text().contains("brown"), "{ends:?}");
        s.wait(600);
        s.types("andd ");
        s.wait(300);
        assert_eq!(s.sim.text(0), "the quick and ", "{ends:?}: and it goes on");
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
    for app in [editor(), notepad(), new_notepad()] {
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
    for app in [editor(), notepad(), new_notepad()] {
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
    s.expects(&[(" brown", 0.9)]);
    s.types("the quick ");
    s.press(CtrlAlt(RIGHT));
    assert_eq!((s.ghost(), s.sim.requests.borrow().len()), (None, 0));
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
    s.wait(100);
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
    for (typed, text) in [('f', "the quick brown fox jumps"), ('x', "the quick brown x\t")] {
        let mut s = scene(vec![editor()]);
        s.types("the quick ");
        s.suggests("brown fox jumps");
        s.done("brown fox jumps");
        s.meanwhile(When::Focus, move |sim| sim.press(Char(typed)));
        s.sim.press(Ctrl(TAB));
        s.turn();
        // The rest is not on the screen yet. The user knows it all the same.
        assert_eq!((s.ghost(), s.sim.text(0).as_str()), (None, "the quick brown "));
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
    assert_eq!(s.latency(), 65, "counted from the key that asked for it");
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
    s.expects(&[(" brown", 0.5)]);
    s.types("the quick ");
    s.switch_to(1);
    s.press(CtrlAlt(RIGHT));
    s.wait(200);
    assert_eq!((s.ghost(), s.sim.requests.borrow().len(), s.counts()), (None, 0, [0; 5]));
    // Nor when the focus moves while it is still being written.
    s.switch_to(0);
    s.sim.click(0);
    s.wait(300);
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
    assert_eq!(s.app.store.metrics(None).unwrap().chars_saved, 13, "less Tab and the key that asked for it");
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
    s.wait(100);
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

// ---- one word ----

/// The model is sure of the word that follows, and "brown" is on show.
fn with_a_word() -> Scene {
    let mut s = scene(vec![editor()]);
    s.types("the quick");
    s.expects(&[(" brown", 0.8), (" bright", 0.1)]);
    s.types(" ");
    s
}

#[test]
fn the_next_word_is_offered_at_once_and_typed_with_tab() {
    let mut s = with_a_word();
    assert_eq!(s.ghost().as_deref(), Some("brown"));
    s.press(Plain(TAB));
    assert_eq!(s.sim.text(0), "the quick brown");
    assert_eq!(s.counts(), [1, 1, 0, 0, 0]);
    assert!(s.latency() <= 60, "{} ms", s.latency());
    let event = &s.app.store.recent_events(1, cc_store::EventKind::Complete).unwrap()[0];
    assert_eq!((event.rule.as_str(), event.replacement.as_str()), ("word", "brown"));
    assert!((event.confidence - 0.8).abs() < 1e-3);
    assert!(s.app.store.recent_accepted(9, None).unwrap().is_empty(), "a word is no example of the user's style");
}

#[test]
fn one_question_serves_every_letter_of_a_word() {
    let mut s = scene(vec![editor()]);
    s.expects(&[(" brown", 0.3), (" bright", 0.2), (" fox", 0.3)]);
    s.types("the quick ");
    assert_eq!(s.ghost(), None, "not sure enough");
    let asked = s.sim.questions.borrow().len();
    s.types("b");
    assert_eq!(s.ghost(), None);
    s.types("r");
    assert_eq!(s.ghost(), None);
    s.types("i");
    assert_eq!(s.ghost().as_deref(), Some("ght"));
    s.types("g");
    assert_eq!(s.ghost().as_deref(), Some("ht"), "it stays while the user types along");
    assert_eq!(s.sim.questions.borrow().len(), asked);
    s.types("ht ");
    assert_eq!(s.counts(), [1, 0, 1, 0, 0], "typed by the user");
}

#[test]
fn a_word_that_the_user_does_not_mean_gives_way_to_another() {
    let mut s = with_a_word();
    s.types("bri");
    assert_eq!(s.ghost().as_deref(), Some("ght"));
    s.press(Plain(TAB));
    assert_eq!(s.sim.text(0), "the quick bright");
    assert_eq!(s.counts(), [2, 1, 0, 0, 1]);
}

#[test]
fn tab_after_tab_types_one_word_after_the_other() {
    let mut s = scene(vec![editor()]);
    s.types("see the");
    s.sim.knows.set("see the quick brown fox jumps");
    s.types(" ");
    for (ghost, text) in [("quick", "see the quick"), (" brown", "see the quick brown"), (" fox", "see the quick brown fox")] {
        s.wait(200);
        assert_eq!(s.ghost().as_deref(), Some(ghost));
        s.press(Plain(TAB));
        assert_eq!(s.sim.text(0), text);
    }
    assert!((100..=200).contains(&s.latency()), "{} ms, from the Tab before", s.latency());
    s.wait(200);
    // The space of the next word is there to be typed, too.
    s.types(" j");
    assert_eq!(s.ghost().as_deref(), Some("umps"));
    s.press(Plain(TAB));
    assert_eq!(s.sim.text(0), "see the quick brown fox jumps");
    s.types(" ");
    assert_eq!(s.counts(), [4, 4, 0, 0, 0]);
}

#[test]
fn a_second_tab_before_the_next_word_is_there_is_the_apps() {
    let mut s = scene(vec![editor()]);
    s.sim.knows.set("see the quick brown fox");
    s.types("see the ");
    s.sim.press(Plain(TAB));
    s.turn();
    s.sim.press(Plain(TAB));
    s.wait(500);
    assert_eq!(s.sim.text(0), "see the quick\t");
}

#[test]
fn a_word_taken_and_deleted_again_counts_as_undone_and_does_not_come_back() {
    let mut s = with_a_word();
    s.press(Plain(TAB));
    for _ in 0..5 {
        s.press(Plain(BACK));
        s.wait(200);
        assert_eq!(s.ghost(), None, "after {:?}", s.sim.text(0));
    }
    assert_eq!((s.sim.text(0).as_str(), s.counts()), ("the quick ", [1, 0, 0, 1, 0]));
    s.types("b");
    assert_eq!(s.ghost().as_deref(), Some("rown"), "a letter brings it back");
}

#[test]
fn a_late_answer_is_for_the_letters_typed_by_then() {
    let mut s = scene(vec![editor()]);
    s.sim.slow.set(true);
    s.types("the quick br");
    s.wait(300);
    assert_eq!(s.ghost(), None);
    s.expects(&[(" brown", 0.8), (" bright", 0.1)]);
    s.wait(20);
    assert_eq!(s.ghost().as_deref(), Some("own"));
    // One that comes when the word is over is for nothing.
    s.types("ead a");
    let questions = s.sim.questions.borrow();
    let (prompt, late) = questions.iter().map(|q| (q.prompt.as_str(), &q.answer)).next_back().unwrap();
    assert_eq!(prompt, "the quick bread");
    assert!(questions.iter().rev().skip(1).all(|q| q.withdrawn.is_cancelled()));
    *late.lock().unwrap() = Some(Err("gone".into()));
    drop(questions);
    s.wait(100);
    assert_eq!((s.ghost(), s.app.pending), (None, false));
}

#[test]
fn a_word_waits_until_the_field_shows_the_last_key() {
    let mut s = scene(vec![editor()]);
    s.expects(&[(" brown", 0.8), (" bright", 0.1)]);
    s.types("the quick");
    s.sim.lag.set(1);
    s.sim.press(Char(' '));
    s.wait(100);
    assert_eq!(s.ghost(), None, "the caret is not there yet");
    s.sim.lag.set(0);
    s.wait(40);
    assert_eq!((s.ghost().as_deref(), s.sim.drawn_x.get()), (Some("brown"), 101));
    assert!(s.app.shadow.text().ends_with("quick "), "the space is not lost");
}

#[test]
fn a_field_that_hides_its_last_space_is_known_after_a_word() {
    let mut s = scene(vec![Field { hides_spaces: true, ..editor() }]);
    s.expects(&[(" brown", 0.8)]);
    s.types("the ");
    s.wait(300);
    assert_eq!(s.ghost(), None, "the page may have taken it out");
    assert_eq!(s.app.shadow.text(), "the ", "or not");
    s.types("quick");
    for word in 1..=2 {
        s.press(Char(' '));
        assert_eq!(s.ghost().as_deref(), Some("brown"), "{word}: it was there");
        let begun = s.sim.now();
        s.sim.press(Plain(TAB));
        s.turn();
        assert_eq!(s.sim.now(), begun, "{word}: nothing to wait for");
        s.wait(200);
    }
    assert_eq!(s.sim.text(0), "the quick brown brown");
    // The page takes the space out before the next letter comes.
    let mut s = scene(vec![editor()]);
    s.expects(&[(" brown", 0.8)]);
    for word in ["the ", "quick "] {
        s.types(word.trim_end());
        s.sim.press(Char(' '));
        s.sim.fields.borrow_mut()[0].text.pop();
        s.wait(300);
        assert_eq!(s.ghost(), None);
    }
    assert_eq!(s.sim.text(0), "thequick");
    // A field that was only slow once gives its spaces, so one that is gone is gone.
    let mut s = scene(vec![editor()]);
    s.types("the");
    s.sim.lag.set(1);
    s.press(Char(' '));
    s.wait(200);
    s.sim.lag.set(0);
    s.expects(&[(" brown", 0.9)]);
    s.types("quick ");
    s.wait(200);
    assert_eq!(s.ghost().as_deref(), Some("brown"));
    s.sim.fields.borrow_mut()[0].text.pop();
    s.press(Plain(TAB));
    s.wait(300);
    assert_eq!(s.sim.text(0), "the quick");
}

#[test]
fn what_the_page_does_while_a_word_is_looked_for_or_on_show_counts() {
    // It adds a space behind the letter.
    let mut s = with_a_word();
    s.types("b");
    s.sim.fields.borrow_mut()[0].text.push(' ');
    s.press(Plain(TAB));
    assert_eq!(s.sim.text(0), "the quick b ");
    // It takes out the space that the user typed along.
    let mut s = scene(vec![editor()]);
    s.sim.knows.set("see the quick brown fox");
    s.types("see the ");
    s.press(Plain(TAB));
    s.wait(300);
    s.types(" ");
    assert_eq!(s.ghost().as_deref(), Some("brown"));
    s.sim.fields.borrow_mut()[0].text.pop();
    s.press(Plain(TAB));
    s.wait(300);
    assert_eq!(s.sim.text(0), "see the quick");
    // It puts text behind the caret.
    let mut s = with_a_word();
    s.sim.fields.borrow_mut()[0].behind = Some("fox");
    s.press(Plain(TAB));
    s.wait(300);
    assert_eq!((s.sim.text(0).as_str(), s.ghost()), ("the quick ", None));
    // It changes the text while the model takes its time.
    let mut s = scene(vec![editor()]);
    s.sim.slow.set(true);
    s.types("the quick ");
    s.sim.fields.borrow_mut()[0].text = "the slow ".into();
    s.expects(&[(" brown", 0.8)]);
    for _ in 0..30 {
        s.turn();
        assert_eq!(s.ghost(), None);
    }
}

#[test]
fn a_secret_is_seen_when_its_label_is_cut_off() {
    let words = |n: usize| "a ".repeat(n);
    // The text that is sent begins behind the label. The user has typed all of it.
    let mut s = scene(vec![editor()]);
    s.app.auto_level = None;
    s.types(&format!("{}password: zexample {}ok ", words(200), words(391)));
    assert!(s.sim.questions.borrow().len() > 100 && s.asked_about("example").is_empty());
    // The text was there before, and its beginning is not read.
    let mut asked = 0;
    for n in 440..520 {
        let mut s = scene(vec![Field { text: format!("{}password: zexample {}", words(200), words(n)), ..editor() }]);
        s.types("ok ");
        assert!(s.asked_about("example").is_empty(), "{n}");
        asked += s.sim.questions.borrow().len();
    }
    assert!(asked > 10, "{asked}: once it is far enough away");
    // The first time the field is asked for its text, it fails to give it.
    let mut s = scene(vec![Field { text: "password: ".into(), readable: false, ..editor() }]);
    s.app.auto_level = None;
    s.sim.fields.borrow_mut()[0].readable = true;
    for c in "abc ".chars() {
        s.sim.press(Char(c));
        s.turn();
        s.sim.pass(Duration::from_millis(15));
    }
    s.wait(300);
    assert!(s.sim.questions.borrow().is_empty(), "{:?}", s.asked_about(""));
    // It stands before the place that was clicked, and the field has not been read yet.
    for (typed, gap) in [("abc ", 40), ("example ", 15), ("meet me next morth ", 5)] {
        // Or the focus went there by itself, within the window or to another one.
        for (window, click) in [(1, true), (1, false), (2, true), (2, false)] {
            let mut s = scene(vec![editor(), Field { text: "password: ".into(), ..field(window, 2, "code.exe") }]);
            s.types("so ");
            s.wait(300);
            s.switch_to(1);
            if click {
                s.sim.click(1);
                s.turn();
            }
            for c in typed.chars() {
                s.sim.press(Char(c));
                s.turn();
                s.sim.pass(Duration::from_millis(gap));
            }
            s.wait(400);
            let asked: Vec<String> = s.asked_about("").into_iter().filter(|p| p != "so").collect();
            assert!(asked.is_empty(), "{typed:?} {window} {click}: {asked:?}");
        }
    }
}

#[test]
fn a_word_does_not_wait_for_shift_or_vanish_after_a_click() {
    let mut s = scene(vec![editor()]);
    s.types("the quick");
    s.expects(&[(" brown", 0.8)]);
    s.sim.press(Char(' '));
    s.turn();
    // It repeats while it is held down.
    for _ in 0..3 {
        s.sim.press(Plain(LSHIFT));
        s.turn();
        s.turn();
    }
    assert_eq!(s.ghost().as_deref(), Some("brown"));
    let mut s = scene(vec![editor(), Field { text: "see you ".into(), ..field(1, 2, "code.exe") }]);
    s.expects(&[(" tomorrow", 0.8), (" there", 0.1)]);
    s.sim.click(1);
    s.press(Char('t'));
    s.wait(400);
    assert_eq!(s.ghost().as_deref(), Some("omorrow"), "the field is read once more after a click");
    s.types("x");
    assert_eq!(s.counts(), [1, 0, 0, 0, 1], "and not offered before that");
}

#[test]
fn a_ghost_follows_a_caret_that_moves_late() {
    let mut s = with_a_word();
    s.sim.lag.set(1);
    s.sim.press(Char('b'));
    s.turn();
    assert_eq!((s.ghost().as_deref(), s.sim.drawn_x.get()), (Some("rown"), 101), "over the letter");
    s.sim.lag.set(0);
    s.wait(150);
    assert_eq!((s.ghost().as_deref(), s.sim.drawn_x.get()), (Some("rown"), 111));
    s.press(Plain(TAB));
    assert_eq!(s.sim.text(0), "the quick brown");
}

#[test]
fn a_fix_gets_its_answer_before_the_next_word_is_asked_for() {
    let mut s = scene(vec![editor()]);
    s.sim.slow.set(true);
    s.types("we meet next morth");
    let asked = s.sim.questions.borrow().len();
    s.sim.press(Char(' '));
    s.wait(100);
    assert_eq!(s.sim.questions.borrow().len(), asked, "the slot is still in use");
    assert_eq!(s.sim.questions.borrow().last().unwrap().prompt, "we meet next");
    s.expects(&[(" month", 0.8), (" week", 0.1), (" of", 0.001)]);
    s.wait(100);
    assert_eq!(s.sim.text(0), "we meet next month ");
    s.wait(300);
    s.expects(&[(" because", 0.8)]);
    s.wait(100);
    assert_eq!(s.sim.questions.borrow().last().unwrap().prompt, "we meet next month");
    assert_eq!(s.ghost().as_deref(), Some("because"));
}

#[test]
fn a_fix_looks_at_the_first_forty_candidates_only() {
    // The word as typed counts as much as the last of them. Against one as unlikely as " of"
    // the month wins, against the others it does not.
    for (rank, fixed) in [(40, "month"), (41, "morth")] {
        let mut s = scene(vec![editor()]);
        let mut view = vec![(" month", 0.03)];
        view.resize(rank - 1, (" 1", 0.02));
        view.push((" of", 0.0001));
        s.expects(&view);
        s.types("we meet next morth ");
        assert_eq!(s.sim.text(0), format!("we meet next {fixed} "), "{rank}");
    }
}

#[test]
fn no_word_is_offered_where_it_does_not_belong() {
    let terminal = Field { readable: false, ..field(1, 1, "windowsterminal.exe") };
    let password = Field { password: true, ..editor() };
    let denied = field(1, 1, "keepassxc.exe");
    let before = |behind| Field { behind, ..editor() };
    let (in_the_middle, far, not_known) = (before(Some(" fox jumps")), before(Some("       fox")), before(None));
    for (field, asks) in [(terminal, true), (password, false), (denied, false), (in_the_middle, true), (far, true), (not_known, true)] {
        let name = format!("{} {:?}", field.exe, field.behind);
        let mut s = scene(vec![field]);
        s.expects(&[(" brown", 0.8)]);
        s.types("the quick ");
        s.wait(300);
        assert_eq!((s.ghost(), s.counts()), (None, [0; 5]), "{name}");
        assert_eq!(!s.sim.questions.borrow().is_empty(), asks, "{name}: fixes may ask in a terminal");
        s.press(Plain(TAB));
        assert_eq!(s.sim.text(0), "the quick \t", "{name}");
    }
    let mut s = scene(vec![before(Some(" \nfox jumps"))]);
    s.expects(&[(" brown", 0.8)]);
    s.types("the quick ");
    assert!(s.ghost().is_some(), "the next line is free");
}

#[test]
fn nothing_is_asked_about_a_secret() {
    let mut s = scene(vec![editor()]);
    s.expects(&[(" brown", 0.8)]);
    s.types("my password: hunter2 ");
    s.wait(200);
    assert_eq!(s.ghost(), None);
    let asked = s.sim.questions.borrow();
    assert!(asked.iter().all(|q| !q.prompt.contains("hunter")), "{:?}", asked.iter().map(|q| &q.prompt).collect::<Vec<_>>());
}

#[test]
fn a_secret_is_in_nothing_that_the_model_gets() {
    // The text is cut at the start when it gets long, and without its last word a little later.
    for len in 1190..1215 {
        let mut s = scene(vec![editor()]);
        let words = "we meet at the old town hall ".repeat(50);
        let text = format!("password: hunter2 {}", &words[..len - 18]);
        s.app.shadow.reset(&text);
        let _ = s.app.ask_about_word();
        assert!(s.asked_about("hunter2").is_empty(), "{len}");
    }
    // Nor how a secret goes on that is still being typed.
    let mut s = scene(vec![editor()]);
    s.app.shadow.reset("my password: hunter2");
    assert!(s.app.ask_about_word().is_err());
    // Nor what comes along as an example of the user's style.
    s.app.shadow.reset("see you ");
    assert!(s.app.ask_about_word().is_ok());
    s.app.style_lines = vec!["my card is 4111 1111 1111 1111".into()];
    assert!(s.app.ask_about_word().is_err());
    // A sentence with a secret before the one that is typed: for a word, a fix and a sentence.
    let mut s = scene(vec![editor()]);
    s.expects(&[(" month", 0.8)]);
    s.types("password: hunter2. we meet next morth ");
    s.press(CtrlAlt(RIGHT));
    s.wait(300);
    assert!(s.asked_about("hunter2").is_empty() && s.sim.requests.borrow().is_empty());
    assert_eq!((s.ghost(), s.app.pending, s.app.wants_sentence), (None, false, false), "nothing is waited for");
    assert_eq!(s.app.ui_state.last_context.lock().unwrap().as_ref().unwrap().privacy_block.as_deref(), Some("secret after its label"));
    // One that Tab has just finished.
    let mut s = scene(vec![editor()]);
    s.expects(&[(" welcome", 0.9)]);
    s.types("my password: ");
    s.press(Plain(TAB));
    s.wait(300);
    assert_eq!((s.sim.text(0).as_str(), s.ghost(), s.app.pending), ("my password: welcome", None, false));
    assert!(s.asked_about("welcome").is_empty());
}

#[test]
fn a_sentence_with_a_secret_is_no_example_of_the_users_style() {
    let mut s = scene(vec![editor()]);
    for sentence in ["see you at the old town hall", "my card is 4111 1111 1111 1111"] {
        s.types("so ");
        s.suggests(sentence);
        s.press(Plain(TAB));
        s.types(". ");
    }
    assert_eq!(s.app.store.recent_accepted(9, None).unwrap().len(), 2);
    s.app.refresh_style();
    assert_eq!(s.app.style_lines, ["see you at the old town hall"]);
}

#[test]
fn a_word_goes_in_only_where_the_field_has_what_it_was_offered_for() {
    type Change = fn(&mut Field);
    let changes: [(&str, Change); 4] = [
        ("a letter is gone", |f| f.text.truncate(f.text.len() - 1)),
        ("there is more before it", |f| f.text.insert_str(0, "now ")),
        ("another text", |f| f.text = "a quick red b".into()),
        ("it gives no text any more", |f| f.readable = false),
    ];
    for (name, change) in changes {
        let mut s = with_a_word();
        s.types("b");
        assert_eq!(s.ghost().as_deref(), Some("rown"));
        change(&mut s.sim.fields.borrow_mut()[0]);
        let before = s.sim.text(0);
        s.press(Plain(TAB));
        s.wait(300);
        assert_eq!((s.sim.text(0), s.ghost()), (before, None), "{name}");
        assert!(!s.app.swallow.capturing(), "{name}");
    }
    // The space before the word is gone.
    let mut s = with_a_word();
    s.sim.fields.borrow_mut()[0].text.pop();
    s.press(Plain(TAB));
    assert_eq!(s.sim.text(0), "the quick");
    // One that is only slow gets the word a little later.
    let mut s = with_a_word();
    s.sim.press(Char('b'));
    s.sim.lag.set(1);
    s.sim.press(Plain(TAB));
    s.meanwhile(When::Sleep, |_| {});
    s.meanwhile(When::Sleep, |sim| {
        sim.press(Char('!'));
        sim.lag.set(0);
    });
    s.wait(300);
    assert_eq!(s.sim.text(0), "the quick brown!");
    // A field that never gave its text has only what was typed to go by.
    let mut s = scene(vec![Field { readable: false, ..editor() }]);
    s.expects(&[(" brown", 0.8)]);
    s.types("the quick ");
    s.press(Plain(TAB));
    assert_eq!(s.sim.text(0), "the quick brown");
}

#[test]
fn no_word_is_offered_while_a_letter_is_missing() {
    let mut s = scene(vec![editor()]);
    s.expects(&[(" brown", 0.5), (" bright", 0.1), (" fox", 0.3)]);
    s.types("the quick ");
    // The page swallows the letter.
    s.sim.press(Char('b'));
    s.sim.fields.borrow_mut()[0].text.pop();
    for _ in 0..30 {
        s.turn();
        assert_eq!(s.ghost(), None);
    }
    assert_eq!(s.app.shadow.text(), "the quick ", "read again");
    s.types("b");
    assert_eq!(s.ghost().as_deref(), Some("rown"));
    // Nor in the middle of the word.
    let mut s = scene(vec![editor()]);
    s.expects(&[(" tomorrow", 0.5), (" tonight", 0.4)]);
    s.types("see you to");
    s.sim.press(Char('m'));
    s.sim.fields.borrow_mut()[0].text.pop();
    for _ in 0..30 {
        s.turn();
        assert_eq!(s.ghost(), None);
    }
}

#[test]
fn an_answer_that_comes_after_a_pause_is_for_nothing() {
    for pause in [TrayEvent::PauseMinutes(1), TrayEvent::Enabled(false)] {
        let mut s = scene(vec![editor()]);
        s.sim.slow.set(true);
        s.types("the quick br");
        s.app.on_tray(pause.clone());
        assert!(!s.app.pending, "{pause:?}: at once");
        s.expects(&[(" brown", 0.8)]);
        s.wait(300);
        assert_eq!((s.ghost(), s.app.pending), (None, false), "{pause:?}");
        s.press(Plain(TAB));
        assert_eq!(s.sim.text(0), "the quick br\t", "{pause:?}");
        assert!(s.sim.questions.borrow().iter().all(|q| q.withdrawn.is_cancelled()), "{pause:?}");
        s.app.on_tray(TrayEvent::Enabled(true));
        s.sim.slow.set(false);
        s.types("the quick br");
        s.wait(300);
        s.types("o");
        assert_eq!(s.ghost().as_deref(), Some("wn"), "{pause:?}: and on again");
    }
}

#[test]
fn a_tab_before_the_app_hears_of_the_letter_is_for_what_is_left() {
    for (typed, text) in [("x", "the quick x\t"), ("b", "the quick brown"), ("bx", "the quick bx\t"), ("brown", "the quick brown\t")] {
        let mut s = with_a_word();
        typed.chars().for_each(|c| s.sim.press(Char(c)));
        s.sim.press(Plain(TAB));
        s.wait(300);
        assert_eq!(s.sim.text(0), text, "{typed:?}");
    }
    // The picture is on the screen, and a letter comes before the app has seen that.
    let mut s = scene(vec![editor()]);
    s.expects(&[(" brown", 0.8)]);
    s.sim.screen.set(Screen::Slow);
    s.types("the quick ");
    s.sim.paint();
    s.sim.press(Char('b'));
    s.app.tick();
    s.turn();
    assert_eq!(s.ghost().as_deref(), Some("brown"), "the next picture is still on its way");
    s.press(Plain(TAB));
    assert_eq!(s.sim.text(0), "the quick brown");
}

#[test]
fn two_keys_at_once_do_not_both_count_for_one_word() {
    // The sentence takes the place of the word, so there is nothing yet for Tab to take.
    let mut s = with_a_word();
    s.sim.press(CtrlAlt(RIGHT));
    s.sim.press(Plain(TAB));
    s.wait(300);
    assert_eq!((s.sim.text(0).as_str(), s.sim.requests.borrow().len()), ("the quick \t", 0));
    // And an undo changes the text that the word was for.
    let mut s = scene(vec![editor()]);
    s.expects(&[(" brown", 0.8)]);
    s.types("so thhe ");
    s.wait(500);
    assert_eq!((s.sim.text(0).as_str(), s.ghost().as_deref()), ("so the ", Some("brown")));
    s.sim.press(Plain(BACK));
    s.sim.press(Plain(TAB));
    s.wait(500);
    assert_eq!(s.sim.text(0), "so thhe \t", "one after the other");
    assert!(!s.app.swallow.capturing());
    // Also while the undo is going on. What comes after the Tab goes where the Tab went.
    for when in [When::Sleep, When::Read] {
        let mut s = scene(vec![editor()]);
        s.types("so thhe ");
        s.wait(300);
        s.meanwhile(when, |sim| {
            sim.press(Plain(TAB));
            sim.press(Char('x'));
        });
        s.sim.press(Plain(BACK));
        while !s.sim.text(0).contains('\t') {
            s.turn();
        }
        assert!(s.app.resync_at.is_some(), "it may have left the field");
        s.wait(500);
        assert_eq!(s.sim.text(0), "so thhe \tx", "{when:?}");
        assert!(!s.app.swallow.capturing());
    }
}

#[test]
fn a_modifier_does_not_leave_half_an_undo() {
    for app in [notepad(), new_notepad(), editor()] {
        for modifier in [LSHIFT, LCTRL] {
            // After each Backspace and each letter, and before and after all of them.
            for keys_in in 0..14 {
                for (held, there) in [(Plain(TAB), '\t'), (Char('x'), 'x'), (Shift(ENTER), cc_inject::SHIFT_ENTER), (Plain(ENTER), '\n')] {
                    let mut s = scene(vec![app.clone()]);
                    s.types("so thhe ");
                    s.wait(300);
                    s.meanwhile(When::Read, move |sim| sim.press(held));
                    (0..keys_in).for_each(|_| s.meanwhile(When::Typed, |_| {}));
                    s.meanwhile(When::Typed, move |sim| {
                        sim.press(Plain(modifier));
                        sim.press(Char('Y'));
                    });
                    s.press(Plain(BACK));
                    s.sim.meanwhile.borrow_mut().clear();
                    s.wait(800);
                    let text = s.sim.text(0);
                    let whole = [format!("so thhe {there}"), format!("so thhe {there}Y")];
                    assert!(whole.contains(&text), "{} {modifier:#x} {keys_in}: {text:?}", app.exe);
                    assert!(!s.app.swallow.capturing());
                }
            }
        }
    }
}

#[test]
fn enter_with_shift_behind_an_undo_is_an_enter_for_the_app_too() {
    for (held, there) in [(Plain(ENTER), "so thhe \n"), (Shift(ENTER), "so thhe \u{2028}")] {
        let mut s = scene(vec![notepad()]);
        s.types("so thhe ");
        s.wait(300);
        s.meanwhile(When::Read, move |sim| sim.press(held));
        s.press(Plain(BACK));
        while s.app.swallow.capturing() {
            s.wait(10);
        }
        assert_eq!((s.sim.text(0).as_str(), s.app.shadow.text()), (there, "so thhe \n"));
    }
}

#[test]
fn tab_takes_words_again_after_an_undo() {
    let mut s = scene(vec![editor()]);
    s.expects(&[(" brown", 0.8)]);
    s.types("so thhe ");
    s.press(Plain(BACK));
    s.wait(300);
    s.types("quick ");
    s.wait(100);
    s.press(Plain(TAB));
    assert_eq!(s.sim.text(0), "so thhe quick brown");
}

#[test]
fn a_word_put_away_does_not_keep_the_next_one_back() {
    let mut s = with_a_word();
    s.press(Plain(ESC));
    // The fix at its end comes first.
    s.types("thhe ");
    s.wait(300);
    assert_eq!((s.sim.text(0).as_str(), s.ghost().as_deref()), ("the quick the ", Some("brown")));
}

#[test]
fn a_word_taken_and_changed_is_whole_no_more() {
    for (key, text) in [(Some(Plain(BACK)), "the quick brows"), (None, "the quick browns")] {
        let mut s = with_a_word();
        s.press(Plain(TAB));
        s.expects(&[(" fox", 0.9)]);
        key.into_iter().for_each(|key| s.press(key));
        s.types("s");
        s.wait(300);
        assert_eq!((s.sim.text(0).as_str(), s.ghost()), (text, None));
        assert!(s.asked_about("s").iter().all(|asked| !asked.ends_with('s')), "{text}");
    }
}

#[test]
fn a_held_key_counts_from_when_it_was_pressed() {
    let mut s = scene(vec![editor()]);
    s.expects(&[(" brown", 0.8)]);
    s.types("so thhe");
    let pressed = Rc::new(Cell::new(None));
    let at = pressed.clone();
    s.meanwhile(When::Sleep, move |sim| {
        at.set(Some(sim.now()));
        sim.press(Char('b'));
        // Shift says nothing about a word.
        sim.pass(Duration::from_millis(30));
        sim.press(Plain(LSHIFT));
    });
    s.types(" ");
    s.wait(300);
    assert_eq!((s.sim.text(0).as_str(), s.ghost().as_deref()), ("so the b", Some("rown")));
    let shown = s.sim.painted.get().at.unwrap().duration_since(pressed.get().unwrap());
    s.types("x");
    assert!(shown > Duration::from_millis(100), "{shown:?}");
    assert_eq!(u128::from(s.latency()), shown.as_millis());
}

#[test]
fn the_context_page_says_which_limit_held() {
    let mut s = with_a_word();
    s.app.word_conf = 0.9;
    s.types("b");
    assert_eq!(s.app.ui_state.last_context.lock().unwrap().as_ref().unwrap().limit, 0.7);
}

#[test]
fn esc_puts_words_away_until_the_next_one() {
    let mut s = with_a_word();
    s.sim.press(Plain(TAB));
    s.turn();
    s.sim.press(Plain(ESC));
    s.expects(&[(" fox", 0.9)]);
    s.wait(300);
    assert_eq!((s.sim.text(0).as_str(), s.ghost()), ("the quick brown", None), "nor the next one");
    let mut s = with_a_word();
    s.press(Plain(ESC));
    s.wait(300);
    assert_eq!((s.ghost(), s.counts()), (None, [1, 0, 0, 0, 1]));
    s.types("br");
    s.wait(300);
    assert_eq!(s.ghost(), None);
    s.expects(&[(" brown", 0.8)]);
    s.types("ead ");
    assert_eq!(s.ghost().as_deref(), Some("brown"));
}

#[test]
fn words_can_be_turned_off_alone_and_so_can_fixes() {
    let mut s = scene(vec![editor()]);
    s.app.word_conf = NO_WORDS;
    s.expects(&[(" brown", 1.0)]);
    s.types("so thhe ");
    s.wait(300);
    assert_eq!((s.sim.text(0).as_str(), s.ghost()), ("so the ", None));
    let mut s = scene(vec![editor()]);
    s.app.auto_level = None;
    s.expects(&[(" brown", 0.8)]);
    s.types("so thhe ");
    assert_eq!((s.sim.text(0).as_str(), s.ghost().as_deref()), ("so thhe ", Some("brown")));
}

#[test]
fn a_page_that_changes_the_text_does_not_get_the_word() {
    let mut s = with_a_word();
    s.sim.fields.borrow_mut()[0].text = "something else entirely".into();
    s.press(Plain(TAB));
    assert_eq!(s.sim.text(0), "something else entirely");
    assert_eq!((s.ghost(), s.counts()), (None, [1, 0, 0, 0, 0]));
}

#[test]
fn text_that_was_there_before_is_read_first() {
    // The focus came by itself, so there was no click after which the field is read.
    let mut s = scene(vec![editor(), Field { text: "Dear Anna, see you ".into(), ..field(2, 1, "mail.exe") }]);
    s.expects(&[(" tomorrow", 0.8), (" there", 0.1)]);
    s.switch_to(1);
    s.types("t");
    s.wait(60);
    assert_eq!(s.ghost().as_deref(), Some("omorrow"));
    assert_eq!(s.sim.questions.borrow().last().unwrap().prompt, "Dear Anna, see you");
}

#[test]
fn a_message_that_was_sent_says_nothing_about_the_next_one() {
    for at_once in [true, false] {
        let mut s = scene(vec![field(1, 1, "chat.exe")]);
        s.expects(&[(" tomorrow", 0.8), ("Tomorrow", 0.8)]);
        s.types("see you there\n");
        // The program sends it with Enter and empties the box.
        if !at_once {
            s.wait(400);
            assert_eq!(s.ghost(), None);
        }
        s.sim.fields.borrow_mut()[0].text.clear();
        s.sim.press(Char('t'));
        s.wait(300);
        assert_eq!((s.ghost(), s.app.shadow.text()), (None, "t"), "at once: {at_once}");
        s.types("he quick ");
        assert_eq!(s.sim.questions.borrow().last().unwrap().prompt, "the quick", "at once: {at_once}");
    }
}

// ---- a sentence, when it is asked for ----

#[test]
fn a_sentence_goes_on_from_the_word_on_show() {
    let mut s = with_a_word();
    s.types("b");
    assert_eq!(s.ghost().as_deref(), Some("rown"));
    s.press(CtrlAlt(RIGHT));
    assert_eq!(s.sim.requests.borrow().last().unwrap().1, "the quick brown");
    [" fox", " jumps"].into_iter().for_each(|w| s.token(w, 0.1));
    assert_eq!(s.ghost().as_deref(), Some("rown fox jumps"), "however unsure the model is");
    s.meanwhile(When::Send, |sim| sim.lag.set(5));
    s.press(Ctrl(TAB));
    s.wait(60);
    s.sim.lag.set(0);
    s.wait(150);
    assert_eq!((s.sim.text(0).as_str(), s.ghost().as_deref()), ("the quick brown ", Some("fox jumps")));
    assert_eq!(s.sim.drawn_x.get(), 161, "behind it, although the program was slow");
    s.press(Plain(TAB));
    assert_eq!(s.sim.text(0), "the quick brown fox jumps");
    assert_eq!(s.counts(), [2, 1, 0, 0, 0], "the word gave way to the sentence, which says nothing about it");
    assert_eq!(s.app.store.recent_accepted(9, None).unwrap(), ["rown fox jumps"]);
}

#[test]
fn a_sentence_can_be_had_when_no_word_is_on_show() {
    let mut s = scene(vec![editor()]);
    s.expects(&[(" brown", 0.2), (" bright", 0.1)]);
    s.types("the quick ");
    assert_eq!(s.ghost(), None);
    s.press(CtrlAlt(RIGHT));
    assert_eq!(s.ghost().as_deref(), Some("brown"));
    s.token(" fox", 0.3);
    // The key repeats while it is held down.
    s.press(CtrlAlt(RIGHT));
    assert_eq!((s.ghost().as_deref(), s.sim.requests.borrow().len()), (Some("brown fox"), 1));
    s.types("x");
    s.token(" jumps", 0.3);
    assert_eq!(s.ghost(), None, "what still comes is for nothing");
    assert_eq!(s.counts(), [1, 0, 0, 0, 1]);
    // After a word that is whole.
    s.expects(&[(" the", 0.8)]);
    s.types(" the");
    s.press(CtrlAlt(RIGHT));
    s.token(" lazy", 0.3);
    assert_eq!(s.ghost().as_deref(), Some(" lazy"));
}

#[test]
fn a_sentence_needs_no_word_to_begin_with() {
    let key = CtrlAlt(RIGHT);
    // What is typed, what the model expects next, what it is then sent, what it writes, and
    // what is on show.
    type Case = (&'static str, &'static [(&'static str, f32)], &'static str, &'static [&'static str], Option<&'static str>);
    let cases: [Case; 14] = [
        ("Hi Anna,", &[], "Hi Anna,", &["  Thank", " you"], Some(" Thank you")),
        ("Hi Anna", &[], "Hi Anna", &[", thank", " you"], Some(", thank you")),
        ("Hi Anna,", &[], "Hi Anna,", &[" \nThank", " you"], Some(" Thank you")),
        ("Hi Anna,", &[], "Hi Anna,", &["\n", "Thank", " you"], Some(" Thank you")),
        ("so ", &[(" 1", 0.9)], "so", &[" ", "it", " is"], Some("it is")),
        ("Hi Anna, ", &[], "Hi Anna,", &["\n\n", "Thank", " you"], Some("Thank you")),
        ("Hi Anna,", &[], "Hi Anna,", &[" ", "\nThank", " you"], Some(" Thank you")),
        ("so ", &[], "so", &["\n", " one", "\ttwo\r\n"], Some("one two")),
        ("Hello", &[], "Hello", &[",", " how"], Some(", how")),
        ("in ", &[(" 2026", 0.9)], "in", &[" 2026", " we"], Some("2026 we")),
        ("so ", &[(" refrig", 0.9)], "so", &["", " ", "3"], Some("3")),
        ("see www.exam", &[], "see www.exam", &["ple", ".com"], Some("ple.com")),
        ("the quick ", &[(" 1", 0.9)], "the quick", &["ly", " and"], None),
        ("the quick ", &[(" 1", 0.9)], "the quick", &[",", " but"], Some(", but")),
    ];
    for (typed, expects, prompt, tokens, ghost) in cases {
        let mut s = scene(vec![editor()]);
        s.expects(expects);
        s.types(typed);
        s.press(key);
        assert_eq!(s.sim.requests.borrow().last().map(|r| r.1.as_str()), Some(prompt), "{typed:?}");
        tokens.iter().for_each(|t| s.token(t, 0.5));
        assert_eq!(s.ghost().as_deref(), ghost, "{typed:?}");
        s.press(Plain(TAB));
        assert_eq!(s.sim.text(0), format!("{typed}{}", ghost.unwrap_or("\t")), "{typed:?}");
    }
    // The sentence ends with its line.
    let mut s = scene(vec![editor()]);
    s.types("Hello");
    s.press(key);
    [" how", " are", " you?\n", " I"].into_iter().for_each(|t| s.token(t, 0.5));
    assert_eq!(s.ghost().as_deref(), Some(" how are you?"));
    assert_eq!(s.app.ui_state.last_context.lock().unwrap().as_ref().unwrap().completion, " how are you?");
    s.press(Plain(TAB));
    s.wait(300);
    assert_eq!((s.sim.text(0).as_str(), s.ghost()), ("Hello how are you?", None));
    // Nor an answer about one.
    let mut s = scene(vec![editor()]);
    s.sim.slow.set(true);
    s.types("the quick br");
    *s.sim.questions.borrow().last().unwrap().answer.lock().unwrap() = Some(Err("busy".into()));
    s.wait(100);
    s.press(key);
    assert_eq!(s.sim.requests.borrow().last().unwrap().1, "the quick br");
}

#[test]
fn a_sentence_that_was_asked_for_survives_a_second_look_at_the_field() {
    let mut s = scene(vec![editor()]);
    s.types("the quick ");
    s.expects(&[(" brown", 0.5)]);
    // The page has changed the text by itself.
    s.sim.fields.borrow_mut()[0].text = "so the red ".into();
    s.press(CtrlAlt(RIGHT));
    s.wait(300);
    assert_eq!(s.sim.requests.borrow().last().unwrap().1, "so the red brown");
    assert_eq!((s.ghost().as_deref(), s.app.pending, s.app.wants_sentence), (Some("brown"), false, false));
}

#[test]
fn nothing_is_looked_at_while_a_word_goes_in() {
    // The desk refuses every look at a field that takes in what was typed for the user.
    let mut s = scene(vec![editor()]);
    s.types("the quick ");
    s.suggests("brown fox");
    let begun = s.sim.now();
    s.sim.press(Ctrl(TAB));
    s.turn();
    for word in [" jumps", " over"] {
        s.sim.press(Plain(LCTRL));
        s.token(word, 0.6);
        s.turn();
    }
    assert_eq!((s.sim.text(0).as_str(), s.ghost()), ("the quick brown ", None));
    while s.ghost().is_none() {
        s.turn();
    }
    let after = s.sim.now() - begun;
    assert!((100..=130).contains(&after.as_millis()), "{after:?}, and no key makes it shorter");
    assert_eq!((s.ghost().as_deref(), s.sim.drawn_x.get()), (Some("fox jumps over"), 161));
    // The next one at once: it goes in, although its picture was never on the screen.
    s.turn();
    s.sim.press(Ctrl(TAB));
    s.turn();
    s.sim.press(Ctrl(TAB));
    s.sim.press(Plain(TAB));
    s.wait(600);
    assert_eq!(s.sim.text(0), "the quick brown fox jumps over");
    assert!(s.sim.fields.borrow()[0].shortcuts.is_empty(), "no Ctrl+Tab went to the app");
    s.types(" ");
    let m = s.app.store.metrics(None).unwrap();
    assert_eq!((m.completions_accepted, m.chars_saved), (1, 20 - 5), "asked for once, taken four times");
}

#[test]
fn the_sentence_key_is_the_apps_where_there_is_no_sentence() {
    let key = CtrlAlt(RIGHT);
    let mut s = scene(vec![Field { readable: false, ..field(1, 1, "windowsterminal.exe") }]);
    s.types("the quick ");
    s.press(key);
    assert_eq!(s.sim.fields.borrow()[0].shortcuts, [key]);
    let mut s = scene(vec![editor()]);
    s.types("the quick ");
    s.app.on_tray(TrayEvent::PauseMinutes(1));
    s.press(key);
    assert_eq!(s.sim.fields.borrow()[0].shortcuts, [key], "paused");
    let mut s = scene(vec![editor()]);
    s.types("the quick ");
    s.app.on_engine(Event::Status(Status::Starting { model: DEFAULT_MODEL.into() }));
    s.app.tick();
    s.press(key);
    assert_eq!(s.sim.fields.borrow()[0].shortcuts, [key], "no model");
    let mut s = scene(vec![editor()]);
    s.press(key);
    assert_eq!(s.sim.fields.borrow()[0].shortcuts, [key], "no text");
    // A message was sent, or the only letter deleted.
    let mut s = scene(vec![field(1, 1, "chat.exe")]);
    s.types("hello world\n");
    s.sim.fields.borrow_mut()[0].text.clear();
    for _ in 0..30 {
        s.sim.press(key);
        s.turn();
    }
    assert_eq!(s.sim.fields.borrow()[0].shortcuts.len(), 30, "the message is gone");
    assert!(s.sim.requests.borrow().is_empty());
    let mut s = scene(vec![editor()]);
    s.types("h");
    s.sim.press(Plain(BACK));
    s.sim.press(key);
    s.wait(300);
    assert_eq!((s.sim.fields.borrow()[0].shortcuts.len(), s.sim.requests.borrow().len()), (1, 0), "deleted");
    // The page empties the field by itself, which shows only when the key has been taken.
    let mut s = scene(vec![editor()]);
    s.types("hello ");
    s.sim.fields.borrow_mut()[0].text.clear();
    s.press(key);
    s.wait(400);
    assert_eq!((s.sim.requests.borrow().len(), s.app.pending, s.app.wants_sentence), (0, false, false));
    // A new line in an editor is a place to go on from, once it has been looked at.
    let mut s = scene(vec![editor()]);
    s.types("hello world\n");
    s.wait(300);
    s.press(key);
    assert_eq!((s.sim.fields.borrow()[0].shortcuts.len(), s.sim.requests.borrow().len()), (0, 1));
    // Other text on the line.
    let mut s = scene(vec![Field { behind: Some(" fox"), ..editor() }]);
    s.types("the quick ");
    s.press(key);
    assert_eq!((s.sim.fields.borrow()[0].shortcuts.len(), s.sim.requests.borrow().len()), (1, 0), "text behind");
    // From the click on, and not only when the app has looked.
    for there in [Field { password: true, ..field(1, 2, "code.exe") }, Field { text: "so ".into(), ..field(1, 2, "code.exe") }] {
        let password = there.password;
        let mut s = scene(vec![editor(), there]);
        s.types("the quick ");
        s.sim.click(1);
        s.press(key);
        assert_eq!(s.sim.fields.borrow()[1].shortcuts, [key]);
        s.wait(400);
        s.press(key);
        assert_eq!(s.sim.fields.borrow()[1].shortcuts.len(), if password { 2 } else { 1 });
        assert_eq!(s.sim.requests.borrow().len(), usize::from(!password));
    }
}

#[test]
fn ctrl_tab_and_shift_tab_are_the_apps_while_a_word_is_on_show() {
    let mut s = with_a_word();
    s.press(Ctrl(TAB));
    assert_eq!(s.sim.fields.borrow()[0].shortcuts, [Ctrl(TAB)]);
    assert_eq!((s.sim.text(0).as_str(), s.ghost()), ("the quick ", None));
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
        let mut s = scene(vec![editor(), [notepad(), field(2, 1, "mail.exe"), new_notepad()][(seed % 3) as usize].clone()]);
        s.sim.fields.borrow_mut()[1].window = 2;
        s.sim.fields.borrow_mut()[1].control = 2;
        let mut expected: [Vec<(&str, &str)>; 2] = Default::default();
        let mut at = 0;
        // Words are on offer all the time, and nobody takes them.
        s.expects(&[(" quick", 0.8), (" with", 0.1), (" and", 0.05)]);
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
                    s.sim.press(CtrlAlt(RIGHT));
                    s.wait(60);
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

/// Where the word at the start of `rest` ends, after the space before it.
fn word_end(rest: &str) -> usize {
    let start = rest.len() - rest.trim_start().len();
    rest[start..].find(' ').map_or(rest.len(), |at| start + at)
}

/// What the field may hold after what the user did since it held `text`, while `PHRASE` was
/// suggested, all of it or (`words`) a word at a time. The app may decline a Tab it swallowed; then the suggestion is over. A click or a
/// shortcut may stop it half way: after a piece, or after any key where it types key by key
/// (`slowly`).
const PHRASE: &str = "brown fox jumps over the lazy dog";
fn outcomes(text: String, log: &[(Option<Key>, bool)], slowly: bool, words: bool) -> Vec<String> {
    // The text, and how much of the suggestion stands in it as long as that is on offer. Words
    // are offered for as long as the text agrees with them.
    let mut all = vec![(text, Some(0))];
    for (i, (key, ours)) in log.iter().enumerate() {
        let stopped = log[i + 1..].iter().any(|(key, _)| !matches!(key, Some(Char(_))));
        let mut taken = Vec::new();
        for (text, used) in &mut all {
            let rest = used.map_or("", |used| &PHRASE[used..]);
            match key {
                Some(Char(c)) => {
                    let one_more_space = words && *c == ' ' && text.ends_with(' ') && !rest.starts_with(' ');
                    text.push(*c);
                    if !one_more_space {
                        *used = used.filter(|_| rest.starts_with(*c)).map(|used| used + 1);
                    }
                }
                Some(Plain(TAB) | Ctrl(TAB)) if *ours && !rest.is_empty() => {
                    let end = match key {
                        Some(Plain(TAB)) if words => word_end(rest),
                        Some(Plain(TAB)) => rest.len(),
                        _ => next_word(rest),
                    };
                    taken.push((format!("{text}{}", &rest[..end]), used.map(|used| used + end)));
                    if stopped {
                        let pieces = cc_inject::pieces(&rest[..end]).into_iter().scan(0, |to, piece| {
                            *to += piece.len();
                            Some(*to)
                        });
                        let parts: Vec<usize> = if slowly { (1..end).collect() } else { pieces.collect() };
                        taken.extend(parts.into_iter().map(|part| (format!("{text}{}", &rest[..part]), used.filter(|_| words).map(|used| used + part))));
                    }
                    *used = used.filter(|_| words);
                }
                Some(Plain(TAB)) if !ours => {
                    text.push('\t');
                    *used = None;
                }
                _ => *used = used.filter(|_| words),
            }
        }
        all.append(&mut taken);
    }
    all.into_iter().map(|(text, _)| text).collect()
}

/// The user types along with a suggestion, or something else, and takes it or a word of it,
/// all of that also while the app is busy and before the ghost is on the screen. What is taken
/// goes in where it was offered, whole and once, or not at all.
fn a_suggestion_goes_in_where_it_was_offered(seeds: std::ops::Range<u64>, words: bool) {
    let (mut taken, mut swallowed) = (0, 0);
    for seed in seeds {
        let mut dice = Dice(0x9E37_79B9_7F4A_7C15u64.wrapping_mul(seed));
        let slowly = seed % 2 == 0;
        let mut s = scene(vec![Field { takes_text: seed % 4 == 0, ..editor() }]);
        if slowly {
            s.app.bursts_fail.insert("code.exe".into());
        }
        if words {
            // "brownx " would rightly become "brown ".
            s.app.auto_level = None;
        }
        for round in 0..20 {
            s.sim.screen.set(Screen::Works);
            s.types("\nthe quick ");
            s.wait(400);
            let before = s.sim.text(0);
            if words {
                s.sim.knows.set("the quick brown fox jumps over the lazy dog");
            } else {
                s.sim.screen.set(if dice.roll(3) == 0 { Screen::Slow } else { Screen::Works });
                s.suggests(PHRASE);
                if dice.roll(2) == 0 {
                    s.done(PHRASE);
                }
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
                    5..10 if words => {
                        next += word_end(&PHRASE[next.min(PHRASE.len())..]);
                        Some(Plain(TAB))
                    }
                    5 | 6 => Some(Plain(TAB)),
                    7..10 => {
                        let rest = &PHRASE[next.min(PHRASE.len())..];
                        next += next_word(rest);
                        Some(Ctrl(TAB))
                    }
                    10 => Some(Plain(ESC)),
                    _ => None,
                };
                let wheel = dice.roll(2) == 0;
                // Now and then the field shows a letter a little late.
                let late = matches!(key, Some(Char(_))) && dice.roll(4) == 0;
                let act = move |sim: &Sim| {
                    match key {
                        Some(key) => sim.press(key),
                        None if wheel => sim.wheel(),
                        None => sim.click(0),
                    }
                    sim.lag.set(usize::from(late));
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
                // The next word is there after a while.
                let turns = if words && dice.roll(3) > 0 { 12 } else { 4 };
                for turn in 0..dice.roll(turns) {
                    if turn == 4 {
                        s.sim.lag.set(0);
                    }
                    s.turn();
                }
                s.sim.lag.set(0);
            }
            s.sim.meanwhile.borrow_mut().clear();
            s.wait(600);
            s.sim.paint();
            s.wait(60);
            let log = s.sim.log.borrow().clone();
            let text = s.sim.text(0);
            let possible = outcomes(before.clone(), &log, slowly, words);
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
    a_suggestion_goes_in_where_it_was_offered(1..6, false);
}
#[test]
fn a_suggestion_goes_in_where_it_was_offered_2() {
    a_suggestion_goes_in_where_it_was_offered(6..11, false);
}
#[test]
fn a_suggestion_goes_in_where_it_was_offered_3() {
    a_suggestion_goes_in_where_it_was_offered(11..16, false);
}
#[test]
fn a_suggestion_goes_in_where_it_was_offered_4() {
    a_suggestion_goes_in_where_it_was_offered(16..21, false);
}
#[test]
fn a_suggestion_goes_in_where_it_was_offered_5() {
    a_suggestion_goes_in_where_it_was_offered(21..26, false);
}
#[test]
fn a_suggestion_goes_in_where_it_was_offered_6() {
    a_suggestion_goes_in_where_it_was_offered(26..31, false);
}
#[test]
fn a_suggestion_goes_in_where_it_was_offered_7() {
    a_suggestion_goes_in_where_it_was_offered(31..36, false);
}
#[test]
fn a_suggestion_goes_in_where_it_was_offered_8() {
    a_suggestion_goes_in_where_it_was_offered(36..41, false);
}

#[test]
fn a_word_goes_in_where_it_was_offered_1() {
    a_suggestion_goes_in_where_it_was_offered(1..6, true);
}
#[test]
fn a_word_goes_in_where_it_was_offered_2() {
    a_suggestion_goes_in_where_it_was_offered(6..11, true);
}
#[test]
fn a_word_goes_in_where_it_was_offered_3() {
    a_suggestion_goes_in_where_it_was_offered(11..16, true);
}
#[test]
fn a_word_goes_in_where_it_was_offered_4() {
    a_suggestion_goes_in_where_it_was_offered(16..21, true);
}
#[test]
fn a_word_goes_in_where_it_was_offered_5() {
    a_suggestion_goes_in_where_it_was_offered(21..26, true);
}
#[test]
fn a_word_goes_in_where_it_was_offered_6() {
    a_suggestion_goes_in_where_it_was_offered(26..31, true);
}
#[test]
fn a_word_goes_in_where_it_was_offered_7() {
    a_suggestion_goes_in_where_it_was_offered(31..36, true);
}
#[test]
fn a_word_goes_in_where_it_was_offered_8() {
    a_suggestion_goes_in_where_it_was_offered(36..41, true);
}

#[test]
fn home_and_enter_reach_the_app() {
    let mut s = scene(vec![editor()]);
    s.types("so thhe\nthhe ");
    assert_eq!(s.sim.text(0), "so thhe\nthe ", "nothing is fixed after Enter");
    s.press(Plain(HOME));
    assert_eq!(s.sim.fields.borrow()[0].shortcuts, [Plain(HOME)]);
}
