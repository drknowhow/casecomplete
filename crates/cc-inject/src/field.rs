//! Puts text into a field in one message, without keys. Notepad loses letters when keys come
//! close together, and how close is too close depends on what it is doing. Waiting for the caret
//! to move after each key made it worse: 10 of 690 letters were lost (see `notepad_probe`).
//!
//! It only inserts. To replace a word it would have to be selected first, and a field that hangs
//! between the two leaves it selected for the next key to overwrite.

use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::Controls::{EM_GETSEL, EM_REPLACESEL};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, SendMessageTimeoutW, SMTO_ABORTIFHUNG, SMTO_BLOCK,
};

/// The class of Notepad's field.
const NOTEPAD: &str = "RichEditD2DPT";
/// A field that does not say where its caret is by then gets nothing.
const ANSWERS_WITHIN: Duration = Duration::from_millis(100);
/// One message is waited for no longer.
const MESSAGE: Duration = Duration::from_millis(50);
/// A field that has not said by then what became of the text leaves that open.
const SAYS_WITHIN: Duration = Duration::from_millis(400);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Put {
    In,
    /// It was not sent.
    NotIn,
    /// It was sent, and the caret does not stand behind it. It may still come: Windows takes a
    /// message back that is late, but not one that the field has begun with.
    Unsure,
}

/// Puts `text` in at the caret of `control`. Everything typed before has to be in it already, as
/// this overtakes keys that still wait there. `go_on` is asked right before. None when that
/// takes only keys, or when one of the characters has to be a key.
pub fn put<G>(control: isize, text: &str, go_on: impl Fn() -> Option<G>) -> Option<Put> {
    if text.contains(|c: char| c.is_control() || c == crate::SHIFT_ENTER) {
        return None;
    }
    Some(Field::of(HWND(control as *mut _))?.put(text, go_on))
}

struct Field(HWND);

impl Field {
    fn of(window: HWND) -> Option<Self> {
        let mut name = [0u16; 32];
        // SAFETY: the buffer is valid; a window that is gone gives no name.
        let len = unsafe { GetClassNameW(window, &mut name) };
        (String::from_utf16_lossy(&name[..len as usize]) == NOTEPAD).then_some(Self(window))
    }

    fn put<G>(&self, text: &str, go_on: impl Fn() -> Option<G>) -> Put {
        // What is selected would be overwritten.
        let caret = self.selection(ANSWERS_WITHIN).filter(|(start, end)| start == end);
        let Some((caret, _)) = caret else { return Put::NotIn };
        let units: Vec<u16> = text.encode_utf16().chain([0]).collect();
        // Edit controls count as UTF-16 does.
        let behind = caret + units.len() as u32 - 1;
        // Nothing that can take a while stands between this answer and the text.
        let Some(turn) = go_on() else { return Put::NotIn };
        // Windows copies the text for the other process. 1: Ctrl+Z takes it back.
        self.send(EM_REPLACESEL, 1, units.as_ptr() as isize, MESSAGE);
        drop(turn);
        let until = Instant::now() + SAYS_WITHIN;
        loop {
            match self.selection(MESSAGE) {
                Some(now) if now == (behind, behind) => return Put::In,
                Some(_) => return Put::Unsure,
                None if Instant::now() >= until => return Put::Unsure,
                None => std::thread::sleep(Duration::from_millis(5)),
            }
        }
    }

    /// Its two ends are the caret when nothing is selected.
    fn selection(&self, within: Duration) -> Option<(u32, u32)> {
        let (mut start, mut end) = (u32::MAX, u32::MAX);
        let answered = self.send(EM_GETSEL, &raw mut start as usize, &raw mut end as isize, within);
        (answered && end != u32::MAX).then_some((start, end))
    }

    /// Whether the field has handled the message in that time. It may do so later.
    fn send(&self, message: u32, w: usize, l: isize, within: Duration) -> bool {
        // SMTO_BLOCK: no hook or message is handled meanwhile, as in a sleep.
        // SAFETY: Windows carries over what the numbers and the text of these messages point to,
        // from and to the other process, and writes to them only while this call lasts.
        let answered = unsafe {
            SendMessageTimeoutW(
                self.0,
                message,
                WPARAM(w),
                LPARAM(l),
                SMTO_ABORTIFHUNG | SMTO_BLOCK,
                within.as_millis() as u32,
                None,
            )
        };
        answered.0 != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::sync::mpsc;
    use windows::core::{w, PCWSTR};
    use windows::Win32::System::LibraryLoader::LoadLibraryW;
    use windows::Win32::UI::Controls::EM_SETSEL;
    use windows::Win32::UI::WindowsAndMessaging::*;

    /// Makes the thread of the field sleep for so many milliseconds.
    const SLEEP: u32 = WM_APP + 1;
    /// A hidden field of the same family in a thread of its own.
    struct Window {
        field: Field,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Window {
        fn open() -> Self {
            let (tell, told) = mpsc::channel();
            let thread = std::thread::spawn(move || unsafe {
                LoadLibraryW(w!("msftedit.dll")).unwrap();
                let style = WS_POPUP | WINDOW_STYLE(ES_MULTILINE as u32);
                let field = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("RICHEDIT50W"),
                    PCWSTR::null(),
                    style,
                    0,
                    0,
                    300,
                    200,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap();
                tell.send(field.0 as isize).unwrap();
                let mut message = MSG::default();
                while GetMessageW(&mut message, None, 0, 0).as_bool() {
                    match message.message {
                        SLEEP => std::thread::sleep(Duration::from_millis(message.wParam.0 as u64)),
                        _ => {
                            DispatchMessageW(&message);
                        }
                    }
                }
                DestroyWindow(field).unwrap();
            });
            Self { field: Field(HWND(told.recv().unwrap() as *mut _)), thread: Some(thread) }
        }

        fn text(&self) -> String {
            let mut text = [0u16; 200];
            let n = unsafe {
                SendMessageW(self.field.0, WM_GETTEXT, WPARAM(text.len()), LPARAM(text.as_mut_ptr() as isize))
            };
            String::from_utf16_lossy(&text[..n.0 as usize])
        }

        fn post(&self, message: u32, w: usize) {
            unsafe { PostMessageW(self.field.0, message, WPARAM(w), LPARAM(0)) }.unwrap();
        }

        fn caret(&self, start: usize, end: isize) {
            self.field.send(EM_SETSEL, start, end, MESSAGE);
        }

        fn busy(&self, ms: usize) {
            self.post(SLEEP, ms);
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    impl Drop for Window {
        fn drop(&mut self) {
            unsafe {
                let thread = GetWindowThreadProcessId(self.field.0, None);
                PostThreadMessageW(thread, WM_QUIT, WPARAM(0), LPARAM(0)).unwrap();
            }
            self.thread.take().unwrap().join().unwrap();
        }
    }

    fn yes() -> Option<()> {
        Some(())
    }

    #[test]
    fn a_word_goes_in_whole_and_in_one_step() {
        let w = Window::open();
        assert_eq!((w.field.put("so ", yes), w.field.put("the", yes), w.text().as_str()), (Put::In, Put::In, "so the"));
        w.field.send(WM_UNDO, 0, 0, MESSAGE);
        assert_eq!(w.text(), "so ");
        for text in ["na\u{ef}ve \u{65e5}\u{672c} ", "\u{1F600} \u{1F600}"] {
            // The first time, Windows can take longer than `put` waits to find a font for it.
            w.field.put(text, yes);
            let behind = w.text().encode_utf16().count() as u32;
            assert_eq!(w.field.selection(Duration::from_secs(5)), Some((behind, behind)), "{text}");
            assert_eq!((w.field.put(text, yes), w.text().ends_with(text)), (Put::In, true), "{text}");
        }
        // In the middle of a text.
        w.caret(1, 1);
        assert_eq!((w.field.put("ee", yes), w.text().starts_with("seeo ")), (Put::In, true));
    }

    #[test]
    fn it_goes_in_only_where_it_was_meant_for() {
        let w = Window::open();
        assert_eq!(w.field.put("so thhe", yes), Put::In);
        assert_eq!(w.field.put("x", || None::<()>), Put::NotIn);
        w.caret(1, 3);
        assert_eq!(w.field.put("x", yes), Put::NotIn, "something is selected");
        assert_eq!((w.text().as_str(), w.field.selection(MESSAGE)), ("so thhe", Some((1, 3))));
        // The caret is somewhere else right afterwards.
        w.caret(7, 7);
        struct Moves<'a>(&'a Window);
        impl Drop for Moves<'_> {
            fn drop(&mut self) {
                self.0.caret(1, 1);
            }
        }
        assert_eq!((w.field.put(" and", || Some(Moves(&w))), w.text().as_str()), (Put::Unsure, "so thhe and"));
    }

    #[test]
    fn a_busy_field_gets_all_of_it_or_nothing() {
        let w = Window::open();
        w.busy(60);
        assert_eq!((w.field.put("so", yes), w.text().as_str()), (Put::In, "so"));
        // Busy from the last moment on, for longer than the text is waited for.
        let busy = |ms| {
            move |w: &Window| {
                w.busy(ms);
                Some(())
            }
        };
        assert_eq!((w.field.put(" the", || busy(200)(&w)), w.text().as_str()), (Put::Unsure, "so"));
        let since = Instant::now();
        assert_eq!(w.field.put(" the", || busy(1000)(&w)), Put::Unsure);
        assert!(since.elapsed() < Duration::from_millis(800), "{:?}", since.elapsed());
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(w.text(), "so", "it does not come later either");
        // It says nothing for too long.
        w.busy(400);
        let (asked, since) = (Cell::new(false), Instant::now());
        let put = w.field.put("y", || {
            asked.set(true);
            Some(())
        });
        assert_eq!((put, asked.get()), (Put::NotIn, false));
        assert!(since.elapsed() < Duration::from_millis(350), "{:?}", since.elapsed());
        assert_eq!(w.text(), "so");
    }

    #[test]
    fn other_fields_and_some_characters_take_keys() {
        let w = Window::open();
        assert!(Field::of(w.field.0).is_none() && Field::of(HWND::default()).is_none());
        for text in ["a\u{2028}", "a\n", "\t", "\u{8}"] {
            assert_eq!(put(w.field.0 .0 as isize, text, yes), None);
        }
    }
}
