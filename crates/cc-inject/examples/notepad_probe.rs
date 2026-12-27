//! Compares ways to type into Notepad: how many letters arrive wrong, and how long a letter
//! takes. Opens Notepad with a new file of its own, takes the front for about a minute and
//! stops when another window or tab comes to the front, or when the field holds a text that is
//! not from here:
//! cargo run --release -p cc-inject --example notepad_probe

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

use cc_inject::Put;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::Controls::{EM_GETSEL, EM_SETSEL};
use windows::Win32::UI::WindowsAndMessaging::*;

const TEXT: &str = "better butter coffee cookies happy little kitten follow yellow ball valley tell letter still message summer dinner ";
const ROUNDS: usize = 6;

fn title(window: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetWindowTextW(window, &mut buf) };
    String::from_utf16_lossy(&buf[..n as usize])
}

fn class(window: HWND) -> String {
    let mut buf = [0u16; 64];
    let n = unsafe { GetClassNameW(window, &mut buf) };
    String::from_utf16_lossy(&buf[..n as usize])
}

fn focus() -> HWND {
    let mut info = GUITHREADINFO { cbSize: std::mem::size_of::<GUITHREADINFO>() as u32, ..Default::default() };
    unsafe { GetGUIThreadInfo(0, &mut info) }.map_or(HWND::default(), |()| info.hwndFocus)
}

/// Whether Notepad's window shows the tab of this file, and no other.
fn shows(window: HWND, file: &str) -> bool {
    let title = title(window);
    let tab = title.trim_start_matches('*').strip_suffix(" - Notepad");
    class(window) == "Notepad" && tab.is_some_and(|tab| tab == file || Some(tab) == file.strip_suffix(".txt"))
}

fn text(field: HWND) -> String {
    let mut buf = vec![0u16; 4096];
    let n = unsafe { SendMessageW(field, WM_GETTEXT, WPARAM(buf.len()), LPARAM(buf.as_mut_ptr() as isize)) };
    String::from_utf16_lossy(&buf[..n.0 as usize])
}

/// Letters missing or different, by the longest part both have in common.
fn wrong(want: &str, got: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (want.chars().collect(), got.chars().collect());
    let mut row = vec![0; b.len() + 1];
    for x in &a {
        let mut diagonal = 0;
        for (n, y) in b.iter().enumerate() {
            let up = row[n + 1];
            row[n + 1] = if x == y { diagonal + 1 } else { up.max(row[n]) };
            diagonal = up;
        }
    }
    a.len().max(b.len()) - row[b.len()]
}

/// Whether the field can have got `got` from the keys of `sent` alone. Some may be missing or
/// swapped. Anything else is not from here, and is neither shown nor deleted.
fn only_from(sent: &str, got: &str) -> bool {
    let mut left: Vec<char> = sent.chars().collect();
    got.chars().all(|c| left.iter().position(|&l| l == c).map(|at| left.swap_remove(at)).is_some())
}

/// How the text goes in.
enum Way {
    Keys(u64),
    /// With 12 ms between them, and Notepad is asked for its caret all the while.
    KeysAsked,
    /// Each second word without keys and the next one with 12 ms between its keys, as when
    /// somebody types on after a suggestion.
    WordsWithout,
}

/// Asks the field for its caret every millisecond until `stop`.
fn ask(field: isize, stop: &AtomicBool) {
    while !stop.load(Ordering::Relaxed) {
        unsafe { SendMessageW(HWND(field as *mut _), EM_GETSEL, WPARAM(0), LPARAM(0)) };
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn main() -> anyhow::Result<()> {
    let id = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?.as_millis();
    let name = format!("notepad-probe-{}-{id}.txt", std::process::id());
    let path = std::env::temp_dir().join(&name);
    // Fails when there is such a file: no text of anybody else is ever opened here.
    std::fs::File::create_new(&path)?;
    Command::new("notepad.exe").arg(&path).spawn()?;
    let since = Instant::now();
    let window = loop {
        let front = unsafe { GetForegroundWindow() };
        if shows(front, &name) {
            break front;
        }
        anyhow::ensure!(since.elapsed().as_secs() < 15, "Notepad did not come to the front");
        std::thread::sleep(Duration::from_millis(100));
    };
    std::thread::sleep(Duration::from_millis(1500));
    let field = focus();
    println!("the field is a {}", class(field));
    anyhow::ensure!(class(field) == "RichEditD2DPT", "that is not Notepad's text field");
    anyhow::ensure!(unsafe { GetAncestor(field, GA_ROOT) } == window, "the field is in another window");
    // The text as it was when last looked at.
    let ours = RefCell::new(String::new());
    let look = |sent: &str| -> anyhow::Result<()> {
        let got = text(field);
        anyhow::ensure!(only_from(sent, &got), "the field holds a text that is not from here");
        ours.replace(got);
        Ok(())
    };
    let there = || {
        let front = unsafe { GetForegroundWindow() } == window && focus() == field;
        (front && shows(window, &name)).then_some(())
    };
    let clear = || -> anyhow::Result<()> {
        anyhow::ensure!(there().is_some(), "another window or tab came to the front");
        anyhow::ensure!(text(field) == *ours.borrow(), "the field holds a text that is not from here");
        // To this very field, whatever is in front by now.
        unsafe {
            SendMessageW(field, EM_SETSEL, WPARAM(0), LPARAM(-1));
            SendMessageW(field, WM_CLEAR, WPARAM(0), LPARAM(0));
        }
        std::thread::sleep(Duration::from_millis(250));
        look(&TEXT.repeat(2))?;
        anyhow::ensure!(ours.borrow().is_empty(), "the field could not be emptied");
        Ok(())
    };
    let ms = Duration::from_millis;
    let ways = [
        ("12 ms", Way::Keys(12)),
        ("words without keys", Way::WordsWithout),
        ("12 ms, asked all the while", Way::KeysAsked),
        ("in bursts", Way::Keys(0)),
    ];
    let keys = |text: &str, gap| -> anyhow::Result<()> {
        anyhow::ensure!(cc_inject::type_text_keys(text, ms(gap), there)?, "another window or tab came to the front");
        Ok(())
    };
    let put = |text: &str| -> anyhow::Result<()> {
        let put = cc_inject::put(field.0 as isize, text, there);
        anyhow::ensure!(put == Some(Put::In), "a word did not go in: {put:?}");
        Ok(())
    };
    let mut sums = [(0, Duration::ZERO, 0); 4];
    let mut puts: Vec<Duration> = Vec::new();
    let (mut fixes, mut fixed) = (0, 0);
    let done = (|| -> anyhow::Result<()> {
        for round in 0..ROUNDS {
            for (n, (way, how)) in ways.iter().enumerate() {
                if n > 1 && round % 3 > 0 {
                    continue;
                }
                clear()?;
                let since = Instant::now();
                match how {
                    Way::Keys(gap) => keys(TEXT, *gap)?,
                    Way::KeysAsked => {
                        let (stop, field) = (AtomicBool::new(false), field.0 as isize);
                        std::thread::scope(|scope| {
                            scope.spawn(|| ask(field, &stop));
                            let done = keys(TEXT, 12);
                            stop.store(true, Ordering::Relaxed);
                            done
                        })?;
                    }
                    Way::WordsWithout => {
                        for (n, word) in TEXT.split_inclusive(' ').enumerate() {
                            if n % 2 == 1 {
                                keys(word, 12)?;
                                // The app looks whether the last letter is there first.
                                std::thread::sleep(ms(30));
                                continue;
                            }
                            let since = Instant::now();
                            put(word)?;
                            puts.push(since.elapsed());
                            std::thread::sleep(ms(30));
                        }
                    }
                }
                let took = since.elapsed();
                std::thread::sleep(ms(300));
                look(TEXT)?;
                let got = ours.borrow().clone();
                sums[n].0 += wrong(TEXT, &got);
                sums[n].1 += took;
                sums[n].2 += TEXT.chars().count();
                if got != TEXT {
                    println!("{way}: {got:?}");
                    continue;
                }
                // Then a fix, which goes in key by key, and the user types on at once.
                if matches!(how, Way::WordsWithout) {
                    let (delete, typed) = ("dinner ", "dinners still ");
                    let gone = cc_inject::backspace_slow(delete.len(), ms(12), there)?;
                    anyhow::ensure!(gone == delete.len(), "another window or tab came to the front");
                    keys(typed, 12)?;
                    std::thread::sleep(ms(300));
                    look(&format!("{TEXT}{typed}"))?;
                    let want = format!("{}{typed}", TEXT.strip_suffix(delete).unwrap());
                    let bad = wrong(&want, &ours.borrow());
                    fixes += bad;
                    fixed += 1;
                    if bad > 0 {
                        println!("{way}, after a fix: {:?}", ours.borrow());
                    }
                }
            }
        }
        Ok(())
    })();
    for ((way, _), (wrong, took, all)) in ways.iter().zip(sums) {
        println!("{way}: {wrong} of {all} letters wrong, {:.1} ms a letter", took.as_secs_f32() * 1000.0 / all.max(1) as f32);
    }
    puts.sort();
    if let Some(slowest) = puts.last() {
        println!("{} words without keys: half within {:.1?}, the slowest {slowest:.1?}", puts.len(), puts[puts.len() / 2]);
        println!("{fixed} fixes with keys after them: {fixes} letters wrong");
    }
    if done.is_ok() {
        clear()?;
        // Saves the empty file and closes its tab.
        anyhow::ensure!(there().is_some(), "another window or tab came to the front");
        cc_inject::press(b'S'.into(), true, false, false)?;
        std::thread::sleep(ms(600));
        if there().is_some() && !title(window).starts_with('*') {
            cc_inject::press(b'W'.into(), true, false, false)?;
            std::thread::sleep(ms(600));
        }
    }
    if shows(window, &name) {
        println!("left open: {}", path.display());
    } else if std::fs::metadata(&path)?.len() == 0 {
        std::fs::remove_file(&path)?;
    }
    done
}
