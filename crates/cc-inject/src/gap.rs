//! The pause after a key, for apps that lose and swap letters when several keys wait for them.

use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::Controls::EM_GETSEL;
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetGUIThreadInfo, SendMessageTimeoutW, GUITHREADINFO, SMTO_ABORTIFHUNG, SMTO_BLOCK,
};

/// Window classes that answer EM_GETSEL. The first is Notepad's.
const EDITS: [&str; 4] = ["RichEditD2DPT", "Edit", "RICHEDIT50W", "RichEdit20W"];
/// A busy field answers later, which is no answer yet.
const ANSWERS_WITHIN_MS: u32 = 20;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Gap {
    /// So long where nothing tells that the key has arrived. Zero: no gaps, the text goes in in
    /// bursts.
    usual: Duration,
    /// At most so long where the field tells it.
    most: Duration,
}

impl Gap {
    pub const NONE: Self = Self::fixed(Duration::ZERO);

    pub const fn fixed(gap: Duration) -> Self {
        Self { usual: gap, most: gap }
    }

    /// The next key goes in as soon as the last one is in the text, and after `most` in any
    /// case. A fixed gap can't promise that: the app may be busy for longer.
    pub const fn until_in(usual: Duration, most: Duration) -> Self {
        Self { usual, most }
    }

    pub fn is_none(self) -> bool {
        self.usual.is_zero()
    }

    /// Sends one key and waits. `caret` tells where the caret is, if it can.
    pub(crate) fn after<T>(self, caret: impl Fn() -> Option<(u32, u32)>, send: impl FnOnce() -> T) -> T {
        let before = if self.is_none() { None } else { caret() };
        let sent = send();
        let Some(before) = before else {
            std::thread::sleep(self.usual);
            return sent;
        };
        let until = Instant::now() + self.most;
        while caret().is_none_or(|now| now == before) {
            if Instant::now() >= until {
                log::debug!("a key has not moved the caret within {} ms", self.most.as_millis());
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        sent
    }
}

/// The edit control that has the focus, if it is one that tells where its caret is.
pub(crate) struct Edit(HWND);

impl Edit {
    pub(crate) fn in_focus() -> Option<Self> {
        let mut info = GUITHREADINFO { cbSize: std::mem::size_of::<GUITHREADINFO>() as u32, ..Default::default() };
        // SAFETY: `info` is valid for the call; 0 stands for the thread in front.
        unsafe { GetGUIThreadInfo(0, &mut info) }.ok()?;
        Self::of(info.hwndFocus)
    }

    fn of(window: HWND) -> Option<Self> {
        let mut name = [0u16; 32];
        // SAFETY: the buffer is valid; a window that is gone gives no name.
        let len = unsafe { GetClassNameW(window, &mut name) };
        EDITS.contains(&String::from_utf16_lossy(&name[..len as usize]).as_str()).then_some(Self(window))
    }

    /// The selection, whose two ends are the caret when nothing is selected.
    pub(crate) fn caret(&self) -> Option<(u32, u32)> {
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
                ANSWERS_WITHIN_MS,
                None,
            )
        };
        (answered.0 != 0 && end != u32::MAX).then_some((start, end))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    const fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// How long a gap lasted when the caret has moved after so many looks, None for a field that
    /// does not tell.
    fn lasts(gap: Gap, moves_after: Option<u32>) -> (Duration, u32) {
        let (sent, looks) = (Cell::new(false), Cell::new(0));
        let since = Instant::now();
        gap.after(
            || {
                let n = looks.replace(looks.get() + u32::from(sent.get()));
                // Each third look is not answered.
                moves_after.and_then(|after| (n % 3 != 2).then_some((u32::from(n >= after), 0)))
            },
            || sent.set(true),
        );
        assert!(sent.get());
        (since.elapsed(), looks.get())
    }

    #[test]
    fn the_next_key_waits_for_the_last_one() {
        let gap = Gap::until_in(ms(12), ms(300));
        let (time, looks) = lasts(gap, Some(7));
        assert!(looks == 8 && time < ms(250), "{looks} looks in {time:?}");
        // One that never arrives.
        let (time, _) = lasts(gap, Some(u32::MAX));
        assert!((ms(300)..ms(900)).contains(&time), "{time:?}");
        // A field that doesn't tell gets the usual gap.
        let (time, looks) = lasts(gap, None);
        assert!(looks == 0 && (ms(12)..ms(200)).contains(&time), "{looks} looks in {time:?}");
        // On the hook thread there is no time for more.
        let (time, _) = lasts(Gap::fixed(ms(12)), Some(u32::MAX));
        assert!((ms(12)..ms(200)).contains(&time), "{time:?}");
        assert_eq!(lasts(Gap::NONE, Some(1)).1, 0);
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
        assert_eq!(edit.caret(), Some((0, 0)));
        unsafe { SendMessageW(field, EM_REPLACESEL, WPARAM(1), LPARAM(w!("better").as_ptr() as isize)) };
        assert_eq!(edit.caret(), Some((6, 6)));
        unsafe { SendMessageW(field, EM_SETSEL, WPARAM(2), LPARAM(4)) };
        assert_eq!(edit.caret(), Some((2, 4)));
        unsafe {
            DestroyWindow(field).unwrap();
            DestroyWindow(label).unwrap();
        }
        assert_eq!(edit.caret(), None);
    }
}
