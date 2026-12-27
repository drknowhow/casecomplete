//! Text injection via SendInput. Called from a worker thread, and from the hook thread for keys
//! that have to go in before what is about to pass.
//!
//! Contract:
//! - `type_text`: KEYEVENTF_UNICODE key down/up pairs in one SendInput call. '\n' is sent as
//!   VK_RETURN, '\t' as VK_TAB and [`SHIFT_ENTER`] as what it says. Surrogate pairs sent as two UNICODE events.
//! - `backspace(n)`: n VK_BACK presses in one SendInput call.
//! - `press(vk, ctrl, shift, alt)`: a single chord.
//! - `select_back(n)`: n x Shift+Left (used by the select-and-retype strategy).
//! - Text and Backspaces are what they are also while Ctrl or Shift is held: see
//!   `send_as_text`.
//! - All injected events are tagged with `dwExtraInfo = INJECT_TAG` so cc-hook can
//!   recognise them (in addition to LLKHF_INJECTED).

mod gap;

use anyhow::{bail, Result};
pub use gap::Gap;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyState, GetKeyboardLayout, VkKeyScanExW, HKL, VK_CAPITAL, VK_LWIN, VK_RWIN,
};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, VIRTUAL_KEY, VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN, VK_END,
    VK_HOME, VK_INSERT, VK_LCONTROL, VK_LEFT, VK_LSHIFT, VK_MENU, VK_NEXT, VK_PRIOR, VK_RCONTROL,
    VK_RETURN, VK_RIGHT, VK_RSHIFT, VK_SHIFT, VK_TAB, VK_UP,
    VK_V,
};

pub const INJECT_TAG: usize = 0x4343_4F4D; // "CCOM"
/// Tag of a held Ctrl or Shift put back down after [`send_as_text`]. cc-hook stops it if the
/// user has let go of the key meanwhile.
pub const BACK_TAG: usize = 0x4343_4F42; // "CCOB"

/// Enter with Shift, which begins a new line where Enter alone may send a message.
pub const SHIFT_ENTER: char = '\u{2028}';

/// Above the tag, `dwExtraInfo` has room for a number that [`Turn::sends`] may give each record.
pub const NUMBER_SHIFT: u32 = 32;

/// What a caller's `go_on` gives for the time that keys go in.
pub trait Turn {
    /// These records are sent next, in one call. Windows does not keep them together: a click
    /// can come in between.
    fn sends(&self, _records: &mut [INPUT]) {}
}

impl Turn for () {}

/// Maximum number of INPUT records passed to one SendInput call by `send`.
const MAX_BATCH: usize = 64;

pub fn type_text(text: &str) -> anyhow::Result<()> {
    send_as_text(unicode_inputs(text), &())
}

pub fn backspace(n: usize) -> anyhow::Result<()> {
    send_as_text(backspace_inputs(n), &())
}

pub fn select_back(n: usize) -> anyhow::Result<()> {
    send(&select_back_inputs(n))
}

pub fn press(vk: u16, ctrl: bool, shift: bool, alt: bool) -> anyhow::Result<()> {
    send(&press_inputs(vk, ctrl, shift, alt))
}

/// `type_text` with `gap` between keys, for apps that reorder bursts. `gap` and `go_on` are
/// those of [`type_text_keys`].
pub fn type_text_slow<G: Turn>(text: &str, gap: Gap, go_on: impl Fn() -> Option<G>) -> anyhow::Result<bool> {
    send_while(bursts(text, gap), gap, go_on, unicode_inputs)
}

/// `backspace` one key at a time with `gap` between keys, for as long as `go_on` says so
/// before each: `go_on` as in [`type_text_keys`]. Returns how many went in.
pub fn backspace_slow<G: Turn>(n: usize, gap: Gap, go_on: impl Fn() -> Option<G>) -> anyhow::Result<usize> {
    let edit = edit_for(gap);
    for done in 0..n {
        let Some(turn) = go_on() else { return Ok(done) };
        send_and_wait(&edit, gap, backspace_inputs(1), turn)?;
    }
    Ok(n)
}

fn edit_for(gap: Gap) -> Option<gap::Edit> {
    if gap.is_none() { None } else { gap::Edit::in_focus() }
}

/// Sends `records` in their `turn`, and waits as `gap` says.
fn send_and_wait(edit: &Option<gap::Edit>, gap: Gap, records: Vec<INPUT>, turn: impl Turn) -> Result<()> {
    gap.after(
        || edit.as_ref()?.caret(),
        || {
            let sent = send_as_text(records, &turn);
            drop(turn);
            sent
        },
    )
}

/// Types `text` as real key presses (virtual key + scan code under the foreground window's
/// keyboard layout), falling back to a unicode packet for characters the layout cannot
/// produce. Indistinguishable from physical typing for the target app. [`Gap::NONE`] sends
/// it in bursts, one for each of its [`pieces`]. Goes on only while `go_on` returns something:
/// asked before each burst, else before each character. What it returns is kept until that
/// burst or character is in. False when it was stopped.
pub fn type_text_keys<G: Turn>(text: &str, gap: Gap, go_on: impl Fn() -> Option<G>) -> anyhow::Result<bool> {
    send_while(bursts(text, gap), gap, go_on, text_inputs)
}

/// About how many characters go in as one piece. Every program with a keyboard hook is asked
/// about each event, one after the other, so a character takes 2 ms and more. The rest of the
/// piece has to go in ahead of a click of the user, which Windows does not let wait for long.
const PIECE: usize = 16;
/// No piece takes longer than this many characters without Shift, even if that cuts a word.
const LONGEST: usize = 2 * PIECE;

/// How many characters without Shift take as long as `c`: that is two records, and four with
/// Shift or outside the BMP. What needs Shift depends on the keyboard, so this is the most.
fn cost(c: char) -> usize {
    if c.is_lowercase() || c.is_ascii_digit() || c == ' ' { c.len_utf16() } else { 2 }
}

/// Cuts `text` after spaces into pieces of at most `PIECE` characters, longer words apart.
pub fn pieces(text: &str) -> Vec<&str> {
    let (mut pieces, mut from, mut to) = (Vec::new(), 0, 0);
    for word in text.split_inclusive(' ') {
        if to > from && text[from..to + word.len()].chars().count() > PIECE {
            pieces.push(&text[from..to]);
            from = to;
        }
        to += word.len();
    }
    if to > from {
        pieces.push(&text[from..]);
    }
    pieces.into_iter().flat_map(|piece| parts(piece, LONGEST)).collect()
}

/// `text` in parts that cost `max` at most.
fn parts(text: &str, max: usize) -> Vec<&str> {
    let (mut parts, mut from, mut costs) = (Vec::new(), 0, 0);
    for (at, c) in text.char_indices() {
        if costs + cost(c) > max {
            parts.push(&text[from..at]);
            (from, costs) = (at, 0);
        }
        costs += cost(c);
    }
    parts.push(&text[from..]);
    parts
}

/// How `n` Backspaces and `text` after them go in: all at once unless that is long. Each piece
/// is some Backspaces and some text.
pub fn edit_pieces(n: usize, text: &str) -> Vec<(usize, &str)> {
    if n + text.chars().map(cost).sum::<usize>() <= 2 * LONGEST {
        return vec![(n, text)];
    }
    let mut texts = pieces(text).into_iter();
    let mut edit = vec![(LONGEST, ""); n.saturating_sub(1) / LONGEST];
    edit.push((n - edit.len() * LONGEST, texts.next().unwrap_or_default()));
    edit.extend(texts.map(|text| (0, text)));
    edit
}

/// What of `text` goes in at once: a piece, or one character when there is to be a `gap`.
fn bursts(text: &str, gap: Gap) -> Vec<&str> {
    if gap.is_none() { pieces(text) } else { text.split_inclusive(|_| true).collect() }
}

/// Deletes `n` characters before the caret and types `text`, as real key presses, in the pieces
/// of [`edit_pieces`]. `go_on` is asked right before each. None when all of it went in, else
/// after how many Backspaces it was stopped, 0 being before anything changed.
pub fn retype<G: Turn>(n: usize, text: &str, go_on: impl Fn() -> Option<G>) -> anyhow::Result<Option<usize>> {
    let mut deleted = 0;
    for (backspaces, piece) in edit_pieces(n, text) {
        let Some(turn) = go_on() else { return Ok(Some(deleted)) };
        send_as_text([backspace_inputs(backspaces), text_inputs(piece)].concat(), &turn)?;
        deleted += backspaces;
    }
    Ok(None)
}

/// Sends the `records` of each of `bursts` one after the other, with `gap` between them. They
/// are made once `go_on` has said yes, since they depend on whether Shift is held; that takes
/// no time to speak of.
fn send_while<G: Turn>(
    bursts: Vec<&str>,
    gap: Gap,
    go_on: impl Fn() -> Option<G>,
    records: impl Fn(&str) -> Vec<INPUT>,
) -> Result<bool> {
    let edit = edit_for(gap);
    for burst in bursts {
        let Some(turn) = go_on() else { return Ok(false) };
        send_and_wait(&edit, gap, records(burst), turn)?;
    }
    Ok(true)
}

/// The records of `text` as real key presses, for the layout and the modifiers of now.
fn text_inputs(text: &str) -> Vec<INPUT> {
    let (layout, live) = (foreground_layout(), live_state());
    // SAFETY: VkKeyScanExW has no preconditions.
    text.chars().flat_map(|ch| char_inputs(ch, |unit| unsafe { VkKeyScanExW(unit, layout) }, live)).collect()
}

fn foreground_layout() -> HKL {
    // SAFETY: plain Win32 queries; a null window yields the current thread's layout.
    unsafe {
        let hwnd = GetForegroundWindow();
        let tid = GetWindowThreadProcessId(hwnd, None);
        GetKeyboardLayout(tid)
    }
}

/// Keyboard state that changes what a real key press types.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Live {
    caps_lock: bool,
    /// Shift, Alt or Win is held. A Ctrl held alone is let go of ([`send_as_text`]).
    modifier_held: bool,
}

fn live_state() -> Live {
    // SAFETY: GetKeyState has no preconditions.
    let caps_lock = unsafe { GetKeyState(i32::from(VK_CAPITAL.0)) } & 1 != 0;
    Live { caps_lock, modifier_held: key_held(VK_SHIFT) || alt_or_win_held() }
}

fn key_held(vk: VIRTUAL_KEY) -> bool {
    // SAFETY: GetAsyncKeyState has no preconditions.
    unsafe { GetAsyncKeyState(i32::from(vk.0)) < 0 }
}

/// Ctrl, Alt or Win is held: a shortcut is on its way.
pub fn shortcut_modifier_held() -> bool {
    key_held(VK_CONTROL) || alt_or_win_held()
}

/// Alt or Win is held, so an injected key would fire a shortcut.
pub fn alt_or_win_held() -> bool {
    [VK_MENU, VK_LWIN, VK_RWIN].into_iter().any(key_held)
}

/// Sends `records` so that a held Ctrl does not turn them into shortcuts: it is let go of for
/// them and put back down after them. So is Shift for Tab and Enter, which are other keys with
/// it; letters go in as what they are ([`char_inputs`]).
fn send_as_text(mut records: Vec<INPUT>, turn: &impl Turn) -> Result<()> {
    let held: Vec<VIRTUAL_KEY> = in_the_way(&records).iter().copied().filter(|key| key_held(*key)).collect();
    // With Alt down too it is AltGr, and Alt alone would make the text a menu shortcut.
    let around = !records.is_empty() && !held.is_empty() && !key_held(VK_MENU);
    if around {
        records = without(records, &held);
    }
    turn.sends(&mut records);
    let sent = send_batch(&records);
    if around && sent.is_err() {
        // Part of it may have gone in, without the end that puts them back down.
        let _ = send_batch(&back_down(&held));
    }
    sent
}

/// The keys that must not be held while `records` go in.
fn in_the_way(records: &[INPUT]) -> &'static [VIRTUAL_KEY] {
    // SAFETY: cc-inject makes nothing but keyboard records.
    let changes = |r: &INPUT| matches!(unsafe { r.Anonymous.ki.wVk }, VK_RETURN | VK_TAB);
    let all = &[VK_LCONTROL, VK_RCONTROL, VK_LSHIFT, VK_RSHIFT];
    if records.iter().any(changes) { all } else { &all[..2] }
}

/// Pure record builder for `send_as_text`.
pub(crate) fn without(records: Vec<INPUT>, held: &[VIRTUAL_KEY]) -> Vec<INPUT> {
    let mut out: Vec<INPUT> = held.iter().map(|key| vk_event(key.0, true, *key == VK_RCONTROL)).collect();
    out.extend(records);
    out.extend(back_down(held));
    out
}

fn back_down(held: &[VIRTUAL_KEY]) -> Vec<INPUT> {
    held.iter()
        .map(|key| {
            let extended = if *key == VK_RCONTROL { KEYEVENTF_EXTENDEDKEY.0 } else { 0 };
            tagged_input(key.0, 0, extended, BACK_TAG)
        })
        .collect()
}

/// The records of a character that is always typed as one key, whatever the layout.
fn as_key(ch: char) -> Option<Vec<INPUT>> {
    let (key, shift) = match ch {
        '\n' => (VK_RETURN, false),
        '\t' => (VK_TAB, false),
        SHIFT_ENTER => (VK_RETURN, true),
        _ => return None,
    };
    Some(press_inputs(key.0, false, shift, false))
}

/// Records for one character: modifiers down, key down/up, modifiers up; or a unicode pair.
/// `scan` is `VkKeyScanEx` under the target's layout. A held modifier would change what the
/// key types and Caps Lock would flip a letter's case, so in those states the character goes
/// as a unicode packet, which neither affects.
pub(crate) fn char_inputs(ch: char, scan: impl Fn(u16) -> i16, live: Live) -> Vec<INPUT> {
    if let Some(records) = as_key(ch) {
        return records;
    }
    if ch == '\r' {
        return Vec::new();
    }
    let mut units = [0u16; 2];
    let encoded = ch.encode_utf16(&mut units);
    let cased = ch.is_lowercase() || ch.is_uppercase();
    if encoded.len() != 1 || live.modifier_held || (live.caps_lock && cased) {
        return encoded.iter().flat_map(|u| [unicode_event(*u, false), unicode_event(*u, true)]).collect();
    }
    let scan = scan(encoded[0]);
    if scan == -1 {
        return vec![unicode_event(encoded[0], false), unicode_event(encoded[0], true)];
    }
    let vk = (scan & 0xFF) as u16;
    let mods = ((scan >> 8) & 0xFF) as u8;
    // Ctrl or Alt modifiers (AltGr layouts) are safer as a unicode packet.
    if mods & 0b110 != 0 {
        return vec![unicode_event(encoded[0], false), unicode_event(encoded[0], true)];
    }
    let shift = mods & 1 != 0;
    let mut out = Vec::with_capacity(4);
    if shift {
        out.push(vk_event(VK_SHIFT.0, false, false));
    }
    out.push(vk_event(vk, false, false));
    out.push(vk_event(vk, true, false));
    if shift {
        out.push(vk_event(VK_SHIFT.0, true, false));
    }
    out
}

/// Inserts `text` by placing it on the clipboard and sending Ctrl+V, then restores the
/// previous clipboard text. Slower than `type_text` but immune to apps that garble long
/// bursts of KEYEVENTF_UNICODE input. Only plain text can be put back, so with anything else
/// on the clipboard (a picture, files, formatted text) `text` is typed instead. `go_on` is
/// asked right before the keys. False when it said no.
pub fn paste_text<G: Turn>(text: &str, go_on: impl Fn() -> Option<G>) -> anyhow::Result<bool> {
    if !clipboard::formats()?.iter().all(|f| clipboard::PLAIN.contains(f)) {
        return type_text_keys(text, Gap::NONE, go_on);
    }
    let previous = clipboard::get_text();
    clipboard::set_text(text)?;
    let turn = go_on();
    let go = turn.is_some();
    let pressed = turn.map_or(Ok(()), |turn| {
        let mut paste = press_inputs(VK_V.0, true, false, false);
        turn.sends(&mut paste);
        send_batch(&paste)
    });
    if go && pressed.is_ok() {
        std::thread::sleep(std::time::Duration::from_millis(150));
    }
    if let Some(prev) = previous {
        let _ = clipboard::set_text(&prev);
    }
    pressed.map(|()| go)
}

mod clipboard {
    use anyhow::{bail, Context, Result};
    use windows::Win32::Foundation::{HANDLE, HGLOBAL, HWND};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    use windows::Win32::System::Ole::{CF_LOCALE, CF_OEMTEXT, CF_TEXT, CF_UNICODETEXT};

    /// The formats of plain text. Windows makes the others from CF_UNICODETEXT.
    pub const PLAIN: [u32; 4] =
        [CF_UNICODETEXT.0 as u32, CF_TEXT.0 as u32, CF_OEMTEXT.0 as u32, CF_LOCALE.0 as u32];

    struct Open;

    impl Open {
        fn new() -> Result<Open> {
            for _ in 0..10 {
                // SAFETY: plain Win32 call; failure means another app holds the clipboard.
                if unsafe { OpenClipboard(HWND::default()) }.is_ok() {
                    return Ok(Open);
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            bail!("clipboard is busy")
        }
    }

    impl Drop for Open {
        fn drop(&mut self) {
            // SAFETY: paired with the successful OpenClipboard in `new`.
            unsafe {
                let _ = CloseClipboard();
            }
        }
    }

    /// The formats of what is on the clipboard; none when it is empty.
    pub fn formats() -> Result<Vec<u32>> {
        let _open = Open::new()?;
        // SAFETY: the clipboard is open on this thread; 0 starts and ends the list.
        let after = |f| Some(unsafe { EnumClipboardFormats(f) }).filter(|f| *f != 0);
        Ok(std::iter::successors(after(0), |f| after(*f)).collect())
    }

    pub fn get_text() -> Option<String> {
        let _open = Open::new().ok()?;
        // SAFETY: the clipboard is open on this thread; the handle stays valid until close.
        unsafe {
            let h = GetClipboardData(CF_UNICODETEXT.0 as u32).ok()?;
            let p = GlobalLock(HGLOBAL(h.0)) as *const u16;
            if p.is_null() {
                return None;
            }
            let mut len = 0;
            while *p.add(len) != 0 {
                len += 1;
            }
            let s = String::from_utf16_lossy(std::slice::from_raw_parts(p, len));
            let _ = GlobalUnlock(HGLOBAL(h.0));
            Some(s)
        }
    }

    pub fn set_text(text: &str) -> Result<()> {
        let units: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let _open = Open::new()?;
        // SAFETY: the buffer is allocated for exactly `units` and ownership passes to the
        // clipboard on a successful SetClipboardData.
        unsafe {
            EmptyClipboard().context("EmptyClipboard")?;
            let h = GlobalAlloc(GMEM_MOVEABLE, units.len() * 2).context("GlobalAlloc")?;
            let p = GlobalLock(h) as *mut u16;
            if p.is_null() {
                bail!("GlobalLock failed");
            }
            std::ptr::copy_nonoverlapping(units.as_ptr(), p, units.len());
            let _ = GlobalUnlock(h);
            SetClipboardData(CF_UNICODETEXT.0 as u32, HANDLE(h.0)).context("SetClipboardData")?;
        }
        Ok(())
    }
}

/// Sends records in batches of at most `MAX_BATCH`. Shift held by `select_back` stays
/// held across chunks because the down and up records are simply placed in the first
/// and last chunk.
fn send(inputs: &[INPUT]) -> Result<()> {
    inputs.chunks(MAX_BATCH).try_for_each(send_batch)
}

/// Sends `batch` in one call.
pub fn send_batch(batch: &[INPUT]) -> Result<()> {
    if batch.is_empty() {
        return Ok(());
    }
    // SAFETY: the slice is valid for `batch.len()` INPUT records and the size matches the
    // INPUT type.
    let sent = unsafe { SendInput(batch, std::mem::size_of::<INPUT>() as i32) };
    if sent as usize != batch.len() {
        bail!(
            "SendInput injected {} of {} records (os error: {})",
            sent,
            batch.len(),
            std::io::Error::last_os_error()
        );
    }
    Ok(())
}

fn key_input(vk: u16, scan: u16, flags: u32) -> INPUT {
    tagged_input(vk, scan, flags, INJECT_TAG)
}

fn tagged_input(vk: u16, scan: u16, flags: u32, tag: usize) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: scan,
                dwFlags: KEYBD_EVENT_FLAGS(flags),
                time: 0,
                dwExtraInfo: tag,
            },
        },
    }
}

/// A virtual-key down or up record. Extended keys get KEYEVENTF_EXTENDEDKEY.
fn vk_event(vk: u16, up: bool, extended: bool) -> INPUT {
    let mut flags = 0u32;
    if up {
        flags |= KEYEVENTF_KEYUP.0;
    }
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY.0;
    }
    key_input(vk, 0, flags)
}

/// A KEYEVENTF_UNICODE record carrying one UTF-16 code unit.
fn unicode_event(unit: u16, up: bool) -> INPUT {
    let mut flags = KEYEVENTF_UNICODE.0;
    if up {
        flags |= KEYEVENTF_KEYUP.0;
    }
    key_input(0, unit, flags)
}

/// Keys that Windows treats as extended (navigation cluster and arrows).
fn is_extended(vk: u16) -> bool {
    [
        VK_LEFT, VK_RIGHT, VK_UP, VK_DOWN, VK_HOME, VK_END, VK_PRIOR, VK_NEXT, VK_INSERT,
        VK_DELETE,
    ]
    .iter()
    .any(|k| k.0 == vk)
}

/// Pure record builder for `type_text`.
pub(crate) fn unicode_inputs(text: &str) -> Vec<INPUT> {
    let mut out = Vec::with_capacity(text.len() * 2);
    let mut buf = [0u16; 2];
    for ch in text.chars() {
        match ch {
            '\r' => {}
            '\n' | '\t' | SHIFT_ENTER => out.extend(as_key(ch).into_iter().flatten()),
            _ => {
                // A char outside the BMP encodes to two units (surrogate pair), each sent
                // as its own UNICODE down/up pair.
                for unit in ch.encode_utf16(&mut buf).iter() {
                    out.push(unicode_event(*unit, false));
                    out.push(unicode_event(*unit, true));
                }
            }
        }
    }
    out
}

/// Pure record builder for `backspace`.
pub(crate) fn backspace_inputs(n: usize) -> Vec<INPUT> {
    let mut out = Vec::with_capacity(n * 2);
    for _ in 0..n {
        out.push(vk_event(VK_BACK.0, false, false));
        out.push(vk_event(VK_BACK.0, true, false));
    }
    out
}

/// Pure record builder for `select_back`: Shift down, n x Left, Shift up.
pub(crate) fn select_back_inputs(n: usize) -> Vec<INPUT> {
    if n == 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(n * 2 + 2);
    out.push(vk_event(VK_SHIFT.0, false, false));
    for _ in 0..n {
        out.push(vk_event(VK_LEFT.0, false, true));
        out.push(vk_event(VK_LEFT.0, true, true));
    }
    out.push(vk_event(VK_SHIFT.0, true, false));
    out
}

/// Pure record builder for `press`: modifiers down (Ctrl, Shift, Alt), the key down/up,
/// then modifiers up in reverse order.
pub(crate) fn press_inputs(vk: u16, ctrl: bool, shift: bool, alt: bool) -> Vec<INPUT> {
    let mut mods: Vec<u16> = Vec::with_capacity(3);
    if ctrl {
        mods.push(VK_CONTROL.0);
    }
    if shift {
        mods.push(VK_SHIFT.0);
    }
    if alt {
        mods.push(VK_MENU.0);
    }
    let mut out = Vec::with_capacity(mods.len() * 2 + 2);
    for m in &mods {
        out.push(vk_event(*m, false, false));
    }
    out.push(vk_event(vk, false, is_extended(vk)));
    out.push(vk_event(vk, true, is_extended(vk)));
    for m in mods.iter().rev() {
        out.push(vk_event(*m, true, false));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// (wVk, wScan, dwFlags, dwExtraInfo)
    fn fields(i: &INPUT) -> (u16, u16, u32, usize) {
        assert_eq!(i.r#type, INPUT_KEYBOARD);
        // SAFETY: every record built by this module sets the keyboard arm of the union.
        let k = unsafe { i.Anonymous.ki };
        (k.wVk.0, k.wScan, k.dwFlags.0, k.dwExtraInfo)
    }

    fn is_up(flags: u32) -> bool {
        flags & KEYEVENTF_KEYUP.0 != 0
    }

    fn is_unicode(flags: u32) -> bool {
        flags & KEYEVENTF_UNICODE.0 != 0
    }

    fn scan_qwerty(unit: u16) -> i16 {
        match char::from_u32(u32::from(unit)) {
            Some(c @ 'a'..='z') => c.to_ascii_uppercase() as i16,
            Some(c @ 'A'..='Z') => 0x100 | c as i16,
            Some('1') => 0x31,
            _ => -1,
        }
    }

    #[test]
    fn char_inputs_use_real_keys_when_nothing_interferes() {
        let f: Vec<_> = char_inputs('a', scan_qwerty, Live::default()).iter().map(fields).collect();
        assert_eq!(f.len(), 2);
        assert_eq!((f[0].0, is_up(f[0].2)), (b'A' as u16, false));
        assert_eq!((f[1].0, is_up(f[1].2)), (b'A' as u16, true));
        let f: Vec<_> = char_inputs('A', scan_qwerty, Live::default()).iter().map(fields).collect();
        let vks: Vec<_> = f.iter().map(|x| (x.0, is_up(x.2))).collect();
        assert_eq!(vks, [(VK_SHIFT.0, false), (b'A' as u16, false), (b'A' as u16, true), (VK_SHIFT.0, true)]);
    }

    #[test]
    fn char_inputs_switch_letters_to_unicode_under_caps_lock() {
        let caps = Live { caps_lock: true, modifier_held: false };
        for ch in ['a', 'A'] {
            let f: Vec<_> = char_inputs(ch, scan_qwerty, caps).iter().map(fields).collect();
            assert_eq!(f.len(), 2, "{ch}");
            assert!(f.iter().all(|x| is_unicode(x.2) && x.1 == ch as u16), "{ch}");
        }
        let f: Vec<_> = char_inputs('1', scan_qwerty, caps).iter().map(fields).collect();
        assert!(f.iter().all(|x| !is_unicode(x.2) && x.0 == 0x31));
    }

    #[test]
    fn char_inputs_switch_everything_to_unicode_while_a_modifier_is_held() {
        let held = Live { caps_lock: false, modifier_held: true };
        for ch in ['a', 'A', '1'] {
            let f: Vec<_> = char_inputs(ch, scan_qwerty, held).iter().map(fields).collect();
            assert!(f.iter().all(|x| is_unicode(x.2) && x.1 == ch as u16), "{ch}");
        }
    }

    #[test]
    fn shift_is_in_the_way_of_tab_and_enter_only() {
        let shift = [VK_LSHIFT, VK_RSHIFT];
        for (records, matters) in [
            (unicode_inputs("aB "), false),
            (backspace_inputs(2), false),
            (unicode_inputs("\n"), true),
            (unicode_inputs("a\t"), true),
            (char_inputs(SHIFT_ENTER, |_| -1, Live::default()), true),
        ] {
            let keys = in_the_way(&records);
            assert!(keys.starts_with(&[VK_LCONTROL, VK_RCONTROL]));
            assert_eq!(keys[2..], shift[..if matters { 2 } else { 0 }]);
        }
        // Enter with Shift brings its own.
        for records in [unicode_inputs("\u{2028}"), char_inputs(SHIFT_ENTER, |_| -1, Live { modifier_held: true, ..Live::default() })] {
            let seq: Vec<_> = records.iter().map(fields).map(|x| (x.0, is_up(x.2))).collect();
            assert_eq!(seq, [(VK_SHIFT.0, false), (VK_RETURN.0, false), (VK_RETURN.0, true), (VK_SHIFT.0, true)]);
        }
    }

    #[test]
    fn a_held_ctrl_is_let_go_of_and_put_back_around_the_text() {
        let f: Vec<_> = without(backspace_inputs(1), &[VK_LCONTROL, VK_RCONTROL]).iter().map(fields).collect();
        let seq: Vec<_> = f.iter().map(|x| (x.0, is_up(x.2), x.3)).collect();
        let (left, right) = (VK_LCONTROL.0, VK_RCONTROL.0);
        assert_eq!(
            seq,
            [
                (left, true, INJECT_TAG),
                (right, true, INJECT_TAG),
                (VK_BACK.0, false, INJECT_TAG),
                (VK_BACK.0, true, INJECT_TAG),
                (left, false, BACK_TAG),
                (right, false, BACK_TAG),
            ]
        );
        assert!(f.iter().all(|x| (x.0 == right) == (x.2 & KEYEVENTF_EXTENDEDKEY.0 != 0)));
    }

    #[test]
    fn slow_backspaces_stop_when_told_to() {
        let gap = Gap::NONE;
        assert_eq!(backspace_slow(5, gap, || None::<()>).unwrap(), 0);
        assert_eq!(backspace_slow(0, gap, || Some(())).unwrap(), 0);
    }

    #[test]
    fn a_long_text_is_cut_after_words() {
        for (text, cut) in [
            ("", &[][..]),
            ("brown fox jumps", &["brown fox jumps"]),
            ("brown fox jumps over the lazy dog", &["brown fox jumps ", "over the lazy ", "dog"]),
            ("überraschungsvolle Wörter  hier", &["überraschungsvolle ", "Wörter  hier"]),
            (" incomprehensibilities", &[" ", "incomprehensibilities"]),
            ("https/example/org/über/a/long/address x", &["https/example/org/über/a/lo", "ng/address ", "x"]),
        ] {
            assert_eq!(pieces(text), cut);
        }
    }

    #[test]
    fn only_a_long_edit_is_cut() {
        let word = "incomprehensibilities, ";
        assert_eq!(edit_pieces(23, word), [(23, word)]);
        assert_eq!(edit_pieces(0, ""), [(0, "")]);
        let text = "with kind regards from all of us here at the office in the old town";
        let texts = pieces(text);
        assert_eq!(edit_pieces(4, text)[..2], [(4, texts[0]), (0, texts[1])]);
        assert_eq!(edit_pieces(70, "wkr "), [(32, ""), (32, ""), (6, "wkr ")]);
        assert_eq!(edit_pieces(96, ""), [(32, ""), (32, ""), (32, "")]);
        let (loud, faces) = ("THE OFFICE IN THE OLD TOWN IS CLOSED", "😀".repeat(40));
        for (n, text) in [(4, text), (64, "x"), (65, ""), (200, text), (0, text), (30, loud), (9, &faces)] {
            let edit = edit_pieces(n, text);
            assert_eq!(edit.iter().map(|(n, _)| n).sum::<usize>(), n);
            assert_eq!(edit.iter().map(|(_, text)| *text).collect::<String>(), text);
            let shift = |unit: u16| if (0x41..=0x5A).contains(&unit) { 0x100 | unit as i16 } else { unit as i16 };
            for (n, text) in edit {
                let typed = text.chars().flat_map(|c| char_inputs(c, shift, Live::default())).count();
                assert!(2 * n + typed <= 128, "{n} and {text}");
            }
        }
    }

    #[test]
    fn an_edit_that_is_stopped_says_how_far_it_came() {
        // Nothing reaches the desktop the test runs on.
        assert_eq!(retype(3, "the", || None::<()>).unwrap(), Some(0));
        assert_eq!(retype(0, "", || Some(())).unwrap(), None);
    }

    #[test]
    fn typing_stops_when_told_to() {
        for gap in [0, 1].map(|ms| Gap::fixed(std::time::Duration::from_millis(ms))) {
            assert!(!type_text_keys("text", gap, || None::<()>).unwrap());
        }
    }

    #[test]
    fn unicode_counts_and_flags() {
        let v = unicode_inputs("ab");
        assert_eq!(v.len(), 4);
        let f: Vec<_> = v.iter().map(fields).collect();
        assert_eq!(f[0].1, 'a' as u16);
        assert!(is_unicode(f[0].2) && !is_up(f[0].2));
        assert_eq!(f[1].1, 'a' as u16);
        assert!(is_unicode(f[1].2) && is_up(f[1].2));
        assert_eq!(f[2].1, 'b' as u16);
        assert!(!is_up(f[2].2));
        assert!(is_up(f[3].2));
        assert!(f.iter().all(|x| x.0 == 0 && x.3 == INJECT_TAG));
    }

    #[test]
    fn newline_and_tab_are_keys_and_cr_is_skipped() {
        let live = Live { modifier_held: true, ..Live::default() };
        let typed = |ch| char_inputs(ch, |_| panic!("no need to ask the layout"), live);
        for (v, key) in [
            (unicode_inputs("\n"), VK_RETURN),
            (unicode_inputs("\r\n"), VK_RETURN),
            (unicode_inputs("\t"), VK_TAB),
            (typed('\n'), VK_RETURN),
            (typed('\t'), VK_TAB),
        ] {
            assert_eq!(v.len(), 2, "{key:?}");
            let f: Vec<_> = v.iter().map(fields).collect();
            assert_eq!(f[0].0, key.0);
            assert!(!is_unicode(f[0].2) && !is_up(f[0].2));
            assert_eq!(f[1].0, key.0);
            assert!(!is_unicode(f[1].2) && is_up(f[1].2));
            assert!(f.iter().all(|x| x.3 == INJECT_TAG));
        }
        assert!(unicode_inputs("\r").is_empty());
    }

    #[test]
    fn surrogate_pair_becomes_two_units() {
        let v = unicode_inputs("😀");
        assert_eq!(v.len(), 4);
        let f: Vec<_> = v.iter().map(fields).collect();
        let units: Vec<u16> = "😀".encode_utf16().collect();
        assert_eq!(units, vec![0xD83D, 0xDE00]);
        assert_eq!(f[0].1, 0xD83D);
        assert_eq!(f[1].1, 0xD83D);
        assert_eq!(f[2].1, 0xDE00);
        assert_eq!(f[3].1, 0xDE00);
        assert!(!is_up(f[0].2) && is_up(f[1].2));
        assert!(!is_up(f[2].2) && is_up(f[3].2));
    }

    #[test]
    fn the_caller_is_asked_before_the_records_of_every_burst_are_made() {
        // Without records nothing reaches the desktop the test runs on.
        let text = "brown fox jumps over the lazy dog 😀";
        for (gap, first, second) in [(0, "brown fox jumps ", "over the lazy "), (1, "b", "r")] {
            let gap = Gap::fixed(std::time::Duration::from_millis(gap));
            let done = std::cell::RefCell::new(Vec::new());
            let twice = || {
                done.borrow_mut().push("asked".to_string());
                (done.borrow().len() < 5).then_some(())
            };
            let records = |burst: &str| {
                done.borrow_mut().push(burst.into());
                Vec::new()
            };
            assert!(!send_while(bursts(text, gap), gap, twice, records).unwrap());
            assert_eq!(*done.borrow(), ["asked", first, "asked", second, "asked"]);
            assert_eq!(bursts(text, gap).concat(), text);
        }
    }

    #[test]
    fn unicode_batches_start_on_key_down() {
        // 100 chars = 200 records. Every 64-record chunk must start on a key down so a
        // char is never split across batches.
        let text: String = std::iter::repeat('x').take(100).collect();
        let v = unicode_inputs(&text);
        assert_eq!(v.len(), 200);
        for chunk in v.chunks(MAX_BATCH) {
            assert!(chunk.len() <= MAX_BATCH);
            assert!(!is_up(fields(&chunk[0]).2));
        }
    }

    #[test]
    fn backspace_records() {
        let v = backspace_inputs(3);
        assert_eq!(v.len(), 6);
        for (i, rec) in v.iter().enumerate() {
            let (vk, _, flags, extra) = fields(rec);
            assert_eq!(vk, VK_BACK.0);
            assert_eq!(is_up(flags), i % 2 == 1);
            assert_eq!(flags & KEYEVENTF_EXTENDEDKEY.0, 0);
            assert_eq!(extra, INJECT_TAG);
        }
        assert!(backspace_inputs(0).is_empty());
    }

    #[test]
    fn select_back_records() {
        let v = select_back_inputs(3);
        assert_eq!(v.len(), 8);
        let f: Vec<_> = v.iter().map(fields).collect();
        assert_eq!(f[0].0, VK_SHIFT.0);
        assert!(!is_up(f[0].2));
        for i in 0..3 {
            let (vk, _, flags, _) = f[1 + i * 2];
            assert_eq!(vk, VK_LEFT.0);
            assert!(!is_up(flags));
            assert_ne!(flags & KEYEVENTF_EXTENDEDKEY.0, 0);
            let (vk, _, flags, _) = f[2 + i * 2];
            assert_eq!(vk, VK_LEFT.0);
            assert!(is_up(flags));
            assert_ne!(flags & KEYEVENTF_EXTENDEDKEY.0, 0);
        }
        assert_eq!(f[7].0, VK_SHIFT.0);
        assert!(is_up(f[7].2));
        assert!(f.iter().all(|x| x.3 == INJECT_TAG));
        assert!(select_back_inputs(0).is_empty());
    }

    #[test]
    fn press_chord_order() {
        let v = press_inputs(VK_RIGHT.0, true, true, true);
        let seq: Vec<(u16, bool)> = v
            .iter()
            .map(|r| {
                let (vk, _, flags, _) = fields(r);
                (vk, is_up(flags))
            })
            .collect();
        assert_eq!(
            seq,
            vec![
                (VK_CONTROL.0, false),
                (VK_SHIFT.0, false),
                (VK_MENU.0, false),
                (VK_RIGHT.0, false),
                (VK_RIGHT.0, true),
                (VK_MENU.0, true),
                (VK_SHIFT.0, true),
                (VK_CONTROL.0, true),
            ]
        );
        // VK_RIGHT is an extended key.
        assert_ne!(fields(&v[3]).2 & KEYEVENTF_EXTENDEDKEY.0, 0);
    }

    #[test]
    fn press_without_modifiers() {
        let v = press_inputs(0x41, false, false, false);
        assert_eq!(v.len(), 2);
        assert_eq!(fields(&v[0]).0, 0x41);
        assert!(!is_up(fields(&v[0]).2));
        assert!(is_up(fields(&v[1]).2));
    }
}
