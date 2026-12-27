//! Puts text into a field in one message, without keys. Notepad loses letters when keys come
//! close together, and how close is too close depends on what it is doing. Waiting for the caret
//! to move after each key made it worse: 10 of 690 letters were lost (see `notepad_probe`).

use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::Controls::{EM_GETSEL, EM_REPLACESEL, EM_SETSEL};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetGUIThreadInfo, SendMessageTimeoutW, GUITHREADINFO, SMTO_ABORTIFHUNG, SMTO_BLOCK,
};

/// The class of Notepad's field.
const NOTEPAD: &str = "RichEditD2DPT";
/// A field that does not say where its caret is by then gets nothing.
const ANSWERS_WITHIN: Duration = Duration::from_millis(100);
/// One message is waited for no longer. Windows takes it back then, unless the field has begun
/// with it.
const MESSAGE: Duration = Duration::from_millis(50);
/// A field that has not said by then what became of a message leaves that open.
const SAYS_WITHIN: Duration = Duration::from_millis(400);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Put {
    In,
    /// Nothing has changed, and nothing will.
    NotIn,
    /// The caret is where neither leaves it, or the field does not answer.
    Unsure,
}

/// Puts `text` in the place of `delete`, which has to stand right before the caret of the field
/// that has the focus. `go_on` is asked right before. None when the field takes only keys, or
/// when that needs keys.
pub fn put<G>(delete: &str, text: &str, go_on: impl Fn() -> Option<G>) -> Option<Put> {
    let edit = Edit::new(delete, text)?;
    Some(Field::in_focus()?.put(&edit, go_on))
}

struct Edit<'a> {
    delete: &'a str,
    text: &'a str,
    /// So many new lines stand between the text and the caret, and stay.
    below: u32,
}

impl<'a> Edit<'a> {
    fn new(delete: &'a str, text: &'a str) -> Option<Self> {
        let is_key = |c: char| c == crate::SHIFT_ENTER || (c.is_control() && !matches!(c, '\n' | '\t'));
        if delete.contains(is_key) || text.contains(is_key) {
            return None;
        }
        // Such a field keeps the last new line of what is to be replaced.
        let both = delete.bytes().rev().zip(text.bytes().rev());
        let below = both.take_while(|both| *both == (b'\n', b'\n')).count();
        let (delete, text) = (&delete[..delete.len() - below], &text[..text.len() - below]);
        (!delete.contains('\n')).then_some(Self { delete, text, below: below as u32 })
    }
}

struct Field(HWND);

impl Field {
    fn in_focus() -> Option<Self> {
        let mut info = GUITHREADINFO { cbSize: std::mem::size_of::<GUITHREADINFO>() as u32, ..Default::default() };
        // SAFETY: `info` is valid for the call; 0 stands for the thread in front.
        unsafe { GetGUIThreadInfo(0, &mut info) }.ok()?;
        Self::of(info.hwndFocus)
    }

    fn of(window: HWND) -> Option<Self> {
        let mut name = [0u16; 32];
        // SAFETY: the buffer is valid; a window that is gone gives no name.
        let len = unsafe { GetClassNameW(window, &mut name) };
        (String::from_utf16_lossy(&name[..len as usize]) == NOTEPAD).then_some(Self(window))
    }

    fn put<G>(&self, edit: &Edit, go_on: impl Fn() -> Option<G>) -> Put {
        // The field counts as UTF-16 does, and a new line as one.
        let len = |text: &str| text.encode_utf16().count() as u32;
        let before = len(edit.delete) + edit.below;
        let caret = self.selection(ANSWERS_WITHIN).filter(|(start, end)| start == end && *end >= before);
        let Some((_, caret)) = caret else { return Put::NotIn };
        let (start, end) = (caret - before, caret - edit.below);
        let units: Vec<u16> = edit.text.encode_utf16().chain([0]).collect();
        // Nothing that can take a while stands between this answer and the text.
        let Some(turn) = go_on() else { return Put::NotIn };
        let selected = start == caret || self.select(start, end);
        // Without the first the second would leave what is to be deleted. Windows copies the
        // text for the other process. 1: Ctrl+Z takes it back.
        if selected {
            self.send(EM_REPLACESEL, 1, units.as_ptr() as isize, MESSAGE);
        }
        drop(turn);
        let behind = start + len(edit.text);
        let until = Instant::now() + SAYS_WITHIN;
        // Once it answers this, it has done all of the above that it will ever do.
        let now = loop {
            match self.selection(MESSAGE) {
                Some(now) => break now,
                None if Instant::now() >= until => return Put::Unsure,
                None => std::thread::sleep(Duration::from_millis(5)),
            }
        };
        let is_at = |caret| self.select(caret, caret) && self.selection(MESSAGE) == Some((caret, caret));
        if selected && now == (behind, behind) {
            if edit.below == 0 || is_at(behind + edit.below) { Put::In } else { Put::Unsure }
        } else if now == (start, end) || now == (caret, caret) {
            // What stays selected would be overwritten by the next key.
            if is_at(caret) { Put::NotIn } else { Put::Unsure }
        } else {
            Put::Unsure
        }
    }

    fn select(&self, start: u32, end: u32) -> bool {
        self.send(EM_SETSEL, start as usize, end as isize, MESSAGE)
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
    use windows::Win32::Foundation::LRESULT;
    use windows::Win32::UI::WindowsAndMessaging::*;

    /// Makes the thread of the field sleep for so many milliseconds.
    const SLEEP: u32 = WM_APP + 1;
    /// The same right after the next EM_SETSEL, which has been answered by then.
    const SLEEP_LATER: u32 = WM_APP + 2;

    thread_local! {
        static LATER: Cell<u64> = const { Cell::new(0) };
        static USUAL: Cell<isize> = const { Cell::new(0) };
    }

    unsafe extern "system" fn handle(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        let usual: WNDPROC = std::mem::transmute(USUAL.get());
        let result = CallWindowProcW(usual, window, message, w, l);
        if message == EM_SETSEL && LATER.get() > 0 {
            ReplyMessage(result).unwrap();
            std::thread::sleep(Duration::from_millis(LATER.take()));
        }
        result
    }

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
                USUAL.set(SetWindowLongPtrW(field, GWLP_WNDPROC, handle as *const () as isize));
                tell.send(field.0 as isize).unwrap();
                let mut message = MSG::default();
                while GetMessageW(&mut message, None, 0, 0).as_bool() {
                    match message.message {
                        SLEEP => std::thread::sleep(Duration::from_millis(message.wParam.0 as u64)),
                        SLEEP_LATER => LATER.set(message.wParam.0 as u64),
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

    impl Window {
        fn put<G>(&self, delete: &str, text: &str, go_on: impl Fn() -> Option<G>) -> Put {
            self.field.put(&Edit::new(delete, text).unwrap(), go_on)
        }
    }

    #[test]
    fn a_word_takes_the_place_of_another_in_one_step() {
        let w = Window::open();
        assert_eq!(w.put("", "so thhe ", yes), Put::In);
        assert_eq!((w.put("thhe ", "the ", yes), w.text().as_str()), (Put::In, "so the "));
        assert_eq!((w.put("the ", "", yes), w.text().as_str()), (Put::In, "so "));
        w.field.send(WM_UNDO, 0, 0, MESSAGE);
        assert_eq!(w.text(), "so the ");
        for text in ["na\u{ef}ve \u{65e5}\u{672c} ", "\u{1F600} \u{1F600}", "a\tb"] {
            let w = Window::open();
            assert_eq!(w.put("", "x", yes), Put::In);
            assert_eq!((w.put("", text, yes), w.text()), (Put::In, format!("x{text}")));
            assert_eq!((w.put(text, "y", yes), w.text().as_str()), (Put::In, "xy"));
        }
    }

    #[test]
    fn a_word_is_replaced_above_the_new_line_behind_it() {
        let w = Window::open();
        assert_eq!((w.put("", "so thhe\n", yes), w.text().as_str()), (Put::In, "so thhe\r\n"));
        assert_eq!((w.put("thhe\n", "the\n", yes), w.text().as_str()), (Put::In, "so the\r\n"));
        assert_eq!((w.put("", "and\n\n", yes), w.text().as_str()), (Put::In, "so the\r\nand\r\n\r\n"));
        assert_eq!((w.put("\n\n", "y\n\n", yes), w.text().as_str()), (Put::In, "so the\r\nandy\r\n\r\n"));
        assert_eq!((w.put("", "x", yes), w.text().as_str()), (Put::In, "so the\r\nandy\r\n\r\nx"));
        // A new line that goes away, or changes, takes keys.
        for (delete, text) in [("the\n", "the "), ("a\nb", "ab"), ("a\n\n", "a\n")] {
            assert!(Edit::new(delete, text).is_none(), "{delete:?}");
        }
    }

    #[test]
    fn it_goes_in_only_where_it_was_meant_for() {
        let w = Window::open();
        assert_eq!(w.put("", "so thhe", yes), Put::In);
        // More to delete than there is, which is another text.
        assert_eq!(w.put("and so thhe", "x", yes), Put::NotIn);
        assert_eq!(w.put("thhe", "the", || None::<()>), Put::NotIn);
        w.field.send(EM_SETSEL, 1, 3, MESSAGE);
        assert_eq!(w.put("", "x", yes), Put::NotIn, "something is selected");
        assert_eq!((w.text().as_str(), w.field.selection(MESSAGE)), ("so thhe", Some((1, 3))));
        // The caret is somewhere else afterwards.
        w.field.send(EM_SETSEL, 7, 7, MESSAGE);
        struct Moves<'a>(&'a Window);
        impl Drop for Moves<'_> {
            fn drop(&mut self) {
                self.0.field.send(EM_SETSEL, 1, 1, MESSAGE);
            }
        }
        assert_eq!(w.put("thhe", "the", || Some(Moves(&w))), Put::Unsure);
    }

    #[test]
    fn a_busy_field_gets_all_of_it_or_nothing() {
        let w = Window::open();
        assert_eq!(w.put("", "so thhe ", yes), Put::In);
        w.busy(60);
        assert_eq!((w.put("thhe ", "the ", yes), w.text().as_str()), (Put::In, "so the "));
        // Busy from the last moment on, for longer than a message is waited for. The next key
        // comes behind the word and does not take its place.
        for (delete, text) in [("the ", "tho "), ("", "and ")] {
            let put = w.put(delete, text, || {
                w.busy(200);
                Some(())
            });
            assert_eq!((put, w.text().as_str()), (Put::NotIn, "so the "));
            assert_eq!(w.field.selection(MESSAGE), Some((7, 7)));
        }
        // It has done the first message, and not the second.
        w.post(SLEEP_LATER, 200);
        assert_eq!((w.put("the ", "tho ", yes), w.text().as_str()), (Put::NotIn, "so the "));
        assert_eq!(w.field.selection(MESSAGE), Some((7, 7)), "nothing stays selected");
        // It is too late for the first one, and in time for the second.
        let put = w.put("the ", "tho ", || {
            w.busy(85);
            Some(())
        });
        let whole = if put == Put::In { "so tho " } else { "so the " };
        assert_eq!(w.text(), whole, "{put:?}");
        if put == Put::In {
            assert_eq!(w.put("tho ", "the ", yes), Put::In);
        }
        let put = w.put("the ", "tho ", || {
            w.busy(700);
            Some(())
        });
        assert_eq!(put, Put::Unsure);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(w.text(), "so the ");
        // It says nothing for too long.
        w.busy(400);
        let (asked, since) = (Cell::new(false), Instant::now());
        let put = w.put("", "y", || {
            asked.set(true);
            Some(())
        });
        assert_eq!((put, asked.get()), (Put::NotIn, false));
        assert!(since.elapsed() < Duration::from_millis(350), "{:?}", since.elapsed());
        assert_eq!(w.text(), "so the ");
    }

    #[test]
    fn other_fields_and_some_characters_take_keys() {
        let w = Window::open();
        assert!(Field::of(w.field.0).is_none() && Field::of(HWND::default()).is_none());
        for text in ["a\u{2028}", "\r\n", "\u{8}"] {
            assert!(Edit::new(text, "").is_none() && Edit::new("", text).is_none(), "{text:?}");
        }
    }
}
