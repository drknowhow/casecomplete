//! The pause after a key, for apps that lose and swap letters when several keys wait for them.

use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::Controls::EM_GETSEL;
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetGUIThreadInfo, SendMessageTimeoutW, GUITHREADINFO, SMTO_ABORTIFHUNG, SMTO_BLOCK,
};

/// Window classes that answer EM_GETSEL. The first is Notepad's.
const EDITS: [&str; 4] = ["RichEditD2DPT", "Edit", "RICHEDIT50W", "RichEdit20W"];
/// One question to a busy field lasts no longer. It is asked again.
const ANSWERS_WITHIN: Duration = Duration::from_millis(20);
/// After so many keys that did not move the caret in time, the rest of a run goes in with the
/// usual gap: such a field would hold up the caller for too long.
const MISSES: u32 = 2;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Gap {
    /// So long where nothing tells that the key has arrived. Zero: no gaps, the text goes in in
    /// bursts.
    usual: Duration,
    /// At most so long where the field tells it. Zero: the field is not asked.
    most: Duration,
}

impl Gap {
    pub const NONE: Self = Self::fixed(Duration::ZERO);

    /// Always so long. Never waits for an answer of the app, so the hook thread can use it.
    pub const fn fixed(gap: Duration) -> Self {
        Self { usual: gap, most: Duration::ZERO }
    }

    /// The next key goes in once the caret has moved, and after `most` in any case. An app can
    /// be busy for longer than a fixed gap. The caret does not say which key has moved it, so
    /// this makes a lost letter less likely and does not rule it out.
    pub const fn until_in(usual: Duration, most: Duration) -> Self {
        Self { usual, most }
    }

    /// The same for a field that is not to be asked any more.
    pub const fn without_asking(self) -> Self {
        Self::fixed(self.usual)
    }

    /// How long a key takes that has arrived at once, and one that never arrives.
    pub fn lasts(self) -> (Duration, Duration) {
        (self.usual, self.usual.max(self.most))
    }

    pub fn is_none(self) -> bool {
        self.usual.is_zero()
    }

    fn asks(self) -> bool {
        !self.is_none() && !self.most.is_zero()
    }
}

/// The selection, whose two ends are the caret when nothing is selected.
type Caret = (u32, u32);

/// A field that may tell where its caret is.
pub(crate) trait Field {
    fn has_focus(&self) -> bool;
    /// None when it does not answer in that time.
    fn caret(&self, within: Duration) -> Option<Caret>;
}

/// Sends `n` keys one after the other, each with `send`, for as long as `go_on` says so. Returns
/// how many went in. `find` looks for the field that has the focus.
pub(crate) fn paced<G, F: Field>(
    n: usize,
    gap: Gap,
    find: impl Fn() -> Option<F>,
    go_on: impl Fn() -> Option<G>,
    send: impl Fn(usize, &G) -> anyhow::Result<()>,
) -> anyhow::Result<usize> {
    let mut pace = Pace::new(gap, &find);
    for done in 0..n {
        if !pace.is_up_to_date() {
            pace = Pace::new(gap, &find);
        }
        pace.before_key();
        // Nothing that can take a while stands between this answer and the key.
        let Some(turn) = go_on() else { return Ok(done) };
        send(done, &turn)?;
        drop(turn);
        pace.after_key();
    }
    Ok(n)
}

/// Waits for the keys of one run.
struct Pace<F> {
    gap: Gap,
    field: Option<F>,
    /// Where it was after the last key.
    caret: Option<Caret>,
    missed: u32,
}

impl<F: Field> Pace<F> {
    fn new(gap: Gap, find: impl Fn() -> Option<F>) -> Self {
        Self { gap, field: if gap.asks() { find() } else { None }, caret: None, missed: 0 }
    }

    fn is_up_to_date(&self) -> bool {
        self.field.as_ref().is_none_or(Field::has_focus)
    }

    /// Finds out where the caret is, unless the last key has told. A field that does not answer
    /// is busy, and would get this key together with the next.
    fn before_key(&mut self) {
        if self.caret.is_none() && self.missed < MISSES {
            self.caret = self.look(None);
            if self.caret.is_none() {
                self.missed = MISSES;
            }
        }
    }

    fn after_key(&mut self) {
        let Some(before) = self.caret.take() else {
            std::thread::sleep(self.gap.usual);
            return;
        };
        self.caret = self.look(Some(before));
        if self.caret.is_none() {
            self.missed += 1;
            log::debug!("a key has not moved the caret within {} ms", self.gap.most.as_millis());
        }
    }

    /// Where the caret is once it is no longer at `before`. None when that takes too long.
    fn look(&self, before: Option<Caret>) -> Option<Caret> {
        let field = self.field.as_ref()?;
        let until = Instant::now() + self.gap.most;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            let caret = field.caret(left.min(ANSWERS_WITHIN));
            if caret.is_some() && caret != before {
                return caret;
            }
            std::thread::sleep(left.min(Duration::from_millis(1)));
        }
    }
}

/// An edit control of an app.
pub(crate) struct Edit(HWND);

impl Edit {
    /// The one that has the focus, if it is one that tells where its caret is.
    pub(crate) fn in_focus() -> Option<Self> {
        Self::of(focus())
    }

    fn of(window: HWND) -> Option<Self> {
        let mut name = [0u16; 32];
        // SAFETY: the buffer is valid; a window that is gone gives no name.
        let len = unsafe { GetClassNameW(window, &mut name) };
        EDITS.contains(&String::from_utf16_lossy(&name[..len as usize]).as_str()).then_some(Self(window))
    }
}

/// The window that gets the keys, null when none does. Asks nothing of the app.
fn focus() -> HWND {
    let mut info = GUITHREADINFO { cbSize: std::mem::size_of::<GUITHREADINFO>() as u32, ..Default::default() };
    // SAFETY: `info` is valid for the call; 0 stands for the thread in front.
    unsafe { GetGUIThreadInfo(0, &mut info) }.map_or(HWND::default(), |()| info.hwndFocus)
}

impl Field for Edit {
    fn has_focus(&self) -> bool {
        focus() == self.0
    }

    fn caret(&self, within: Duration) -> Option<Caret> {
        let (mut start, mut end) = (u32::MAX, u32::MAX);
        // SMTO_BLOCK: no hook or message is handled meanwhile, as in a sleep.
        // SAFETY: Windows carries the two numbers over from the other process, and only while
        // this call lasts.
        let answered = unsafe {
            SendMessageTimeoutW(
                self.0,
                EM_GETSEL,
                WPARAM(&raw mut start as usize),
                LPARAM(&raw mut end as isize),
                SMTO_ABORTIFHUNG | SMTO_BLOCK,
                (within.as_millis() as u32).max(1),
                None,
            )
        };
        (answered.0 != 0 && end != u32::MAX).then_some((start, end))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    const fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    const GAP: Gap = Gap::until_in(ms(12), ms(100));

    /// A field on a desktop with two of them, which writes down what happens: f, the field is
    /// looked for, ?, it is asked for its caret, g, the caller is asked, and k, a key goes in.
    #[derive(Default)]
    struct Desk {
        events: RefCell<String>,
        /// How many keys each field has got.
        keys: [Cell<u32>; 2],
        /// After how many looks a key moves the caret; none: it stays where it is.
        moves_after: Cell<Option<u32>>,
        looks: Cell<u32>,
        silent: Cell<bool>,
        focus: Cell<usize>,
    }

    struct Fake(Rc<Desk>, usize);

    impl Field for Fake {
        fn has_focus(&self) -> bool {
            self.0.focus.get() == self.1
        }
        fn caret(&self, within: Duration) -> Option<Caret> {
            assert!(!within.is_zero() && within <= ANSWERS_WITHIN);
            self.0.events.borrow_mut().push('?');
            if self.0.silent.get() {
                return None;
            }
            let looks = self.0.looks.replace(self.0.looks.get() + 1);
            let keys = self.0.keys[self.1].get();
            let arrived = self.0.moves_after.get().map(|after| if looks >= after { keys } else { keys.saturating_sub(1) });
            Some((arrived.unwrap_or(0), 0))
        }
    }

    impl Desk {
        fn new(moves_after: Option<u32>) -> Rc<Self> {
            Rc::new(Self { moves_after: Cell::new(moves_after), ..Default::default() })
        }

        /// Types so many keys. `at` is called before each with its number.
        fn types(self: &Rc<Self>, n: usize, gap: Gap, at: impl Fn(usize) -> bool) -> (Option<usize>, String, Duration) {
            self.events.take();
            let (since, asked) = (Instant::now(), Cell::new(0));
            let sent = paced(
                n,
                gap,
                || {
                    self.events.borrow_mut().push('f');
                    Some(Fake(self.clone(), self.focus.get()))
                },
                || {
                    self.events.borrow_mut().push('g');
                    at(asked.replace(asked.get() + 1)).then_some(())
                },
                |key, ()| {
                    self.events.borrow_mut().push('k');
                    anyhow::ensure!(key != 7, "the eighth fails");
                    let keys = &self.keys[self.focus.get()];
                    keys.set(keys.get() + 1);
                    self.looks.set(0);
                    Ok(())
                },
            );
            (sent.ok(), self.events.take(), since.elapsed())
        }
    }

    #[test]
    fn the_next_key_waits_for_the_last_one() {
        // Where the caret is after one key serves for the next.
        let (sent, events, _) = Desk::new(Some(2)).types(3, GAP, |_| true);
        assert_eq!((sent, events.as_str()), (Some(3), "f?gk???gk???gk???"));
        // Stopped before the third.
        let (sent, events, _) = Desk::new(Some(0)).types(3, GAP, |n| n < 2);
        assert_eq!((sent, events.as_str()), (Some(2), "f?gk?gk?g"));
        // One that could not be sent is not waited for.
        let (sent, events, _) = Desk::new(Some(0)).types(9, GAP, |_| true);
        assert!(sent.is_none() && events.ends_with("?gk"), "{events}");
    }

    #[test]
    fn nothing_is_asked_between_the_last_check_and_the_key() {
        for moves_after in [Some(0), Some(3), None] {
            let (_, events, _) = Desk::new(moves_after).types(5, GAP, |_| true);
            assert_eq!(events.matches("gk").count(), 5, "{events}");
        }
    }

    #[test]
    fn a_field_that_does_not_tell_holds_nothing_up_for_long() {
        // Keys that never arrive: two are waited for, twice at most.
        let (sent, events, time) = Desk::new(None).types(7, GAP, |_| true);
        assert!(sent == Some(7) && (ms(200)..ms(900)).contains(&time), "{time:?}");
        assert!(events.ends_with("?gkgkgkgkgk"), "{events}");
        // One that never answers.
        let desk = Desk::new(Some(0));
        desk.silent.set(true);
        let (sent, events, time) = desk.types(5, GAP, |_| true);
        assert!(sent == Some(5) && (ms(160)..ms(700)).contains(&time), "{time:?}");
        assert!(events.ends_with("?gkgkgkgkgk"), "{events}");
        // The hook thread can't wait for an answer, so with a fixed gap there is no question.
        for (gap, least) in [(Gap::fixed(ms(12)), 60), (Gap::NONE, 0)] {
            let (_, events, time) = Desk::new(None).types(5, gap, |_| true);
            assert_eq!(events, "gkgkgkgkgk");
            assert!((ms(least)..ms(least + 300)).contains(&time), "{time:?}");
        }
    }

    #[test]
    fn a_new_field_in_focus_is_asked_for_its_own_caret() {
        let desk = Desk::new(Some(0));
        desk.keys[1].set(40);
        let after = |n: usize| {
            // While the second key goes in, which the old field still gets.
            if n == 1 {
                desk.events.borrow_mut().push('|');
            }
            true
        };
        assert_eq!(desk.types(2, GAP, after).1, "f?gk?g|k?");
        desk.focus.set(1);
        assert_eq!(desk.types(2, GAP, |_| true).1, "f?gk?gk?");
        // It moves on right before the second key.
        desk.focus.set(0);
        let on = |n: usize| {
            desk.focus.set(usize::from(n > 0));
            true
        };
        let (sent, events, _) = desk.types(4, GAP, on);
        assert!(sent == Some(4) && events.starts_with("f?gk?gk?") && events.ends_with("?f?gk?gk?"), "{events}");
    }

    #[test]
    fn an_edit_control_tells_where_its_caret_is() {
        use windows::core::{w, PCWSTR};
        use windows::Win32::UI::Controls::{EM_REPLACESEL, EM_SETSEL};
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, SendMessageW, WINDOW_EX_STYLE, WS_POPUP,
        };
        let open = |class: PCWSTR| unsafe {
            CreateWindowExW(WINDOW_EX_STYLE(0), class, None, WS_POPUP, 0, 0, 99, 99, None, None, None, None).unwrap()
        };
        let (field, label) = (open(w!("EDIT")), open(w!("STATIC")));
        assert!(Edit::of(label).is_none() && Edit::of(HWND::default()).is_none());
        let edit = Edit::of(field).unwrap();
        let caret = || edit.caret(ANSWERS_WITHIN);
        // The window in front is another one.
        assert!(!edit.has_focus());
        assert_eq!(caret(), Some((0, 0)));
        unsafe { SendMessageW(field, EM_REPLACESEL, WPARAM(1), LPARAM(w!("better").as_ptr() as isize)) };
        assert_eq!(caret(), Some((6, 6)));
        unsafe { SendMessageW(field, EM_SETSEL, WPARAM(2), LPARAM(4)) };
        assert_eq!(caret(), Some((2, 4)));
        unsafe {
            DestroyWindow(field).unwrap();
            DestroyWindow(label).unwrap();
        }
        assert_eq!(caret(), None);
    }
}
