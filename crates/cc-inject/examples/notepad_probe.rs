//! Compares ways to type into Notepad: how many letters arrive wrong, and how long a letter
//! takes. Opens Notepad with an empty file of its own, takes the front for about a minute and
//! stops when another window comes to the front:
//! cargo run --release -p cc-inject --example notepad_probe -- <empty .txt file>

use std::process::Command;
use std::time::{Duration, Instant};

use cc_inject::Gap;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::Controls::EM_SETSEL;
use windows::Win32::UI::WindowsAndMessaging::*;

const TEXT: &str = "better butter coffee cookies happy little kitten follow yellow ball valley tell letter still message summer dinner ";
const ROUNDS: usize = 6;

fn title(window: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetWindowTextW(window, &mut buf) };
    String::from_utf16_lossy(&buf[..n as usize])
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

fn main() -> anyhow::Result<()> {
    let path = std::env::args().nth(1).expect("usage: notepad_probe <empty .txt file>");
    std::fs::write(&path, "")?;
    let name = std::path::Path::new(&path).file_name().unwrap().to_string_lossy().into_owned();
    Command::new("notepad.exe").arg(&path).spawn()?;
    let since = Instant::now();
    let window = loop {
        let front = unsafe { GetForegroundWindow() };
        if title(front).contains(&name) {
            break front;
        }
        anyhow::ensure!(since.elapsed().as_secs() < 15, "Notepad did not come to the front");
        std::thread::sleep(Duration::from_millis(100));
    };
    std::thread::sleep(Duration::from_millis(1500));
    let mut info = GUITHREADINFO { cbSize: std::mem::size_of::<GUITHREADINFO>() as u32, ..Default::default() };
    unsafe { GetGUIThreadInfo(0, &mut info)? };
    let field = info.hwndFocus;
    let mut class = [0u16; 64];
    let n = unsafe { GetClassNameW(field, &mut class) };
    println!("the field is a {}", String::from_utf16_lossy(&class[..n as usize]));
    let there = || unsafe { GetForegroundWindow() == window && title(window).contains(&name) }.then_some(());
    let clear = || -> anyhow::Result<()> {
        anyhow::ensure!(there().is_some(), "another window came to the front");
        unsafe { SendMessageW(field, EM_SETSEL, WPARAM(0), LPARAM(-1)) };
        cc_inject::press(0x2E, false, false, false)?;
        std::thread::sleep(Duration::from_millis(250));
        anyhow::ensure!(text(field).is_empty(), "the field could not be emptied");
        Ok(())
    };
    let ms = Duration::from_millis;
    let ways = [
        ("12 ms", Gap::fixed(ms(12))),
        ("until it is in", Gap::until_in(ms(12), ms(100))),
        ("24 ms", Gap::fixed(ms(24))),
        ("in bursts", Gap::NONE),
    ];
    let mut sums = [(0, Duration::ZERO, 0); 4];
    let done = (|| -> anyhow::Result<()> {
        for round in 0..ROUNDS {
            for (n, (way, gap)) in ways.iter().enumerate() {
                if n > 1 && round % 3 > 0 {
                    continue;
                }
                clear()?;
                let since = Instant::now();
                anyhow::ensure!(cc_inject::type_text_keys(TEXT, *gap, there)?, "another window came to the front");
                let took = since.elapsed();
                std::thread::sleep(ms(300));
                let got = text(field);
                sums[n].0 += wrong(TEXT, &got);
                sums[n].1 += took;
                sums[n].2 += TEXT.chars().count();
                if got != TEXT {
                    println!("{way}: {got:?}");
                }
                // Then as a fix does it.
                if n == 1 {
                    let gone = cc_inject::backspace_slow(20, *gap, there)?;
                    cc_inject::type_text_keys("summer dinner ", *gap, there)?;
                    std::thread::sleep(ms(300));
                    let want = format!("{}summer dinner ", &TEXT[..TEXT.len() - 20]);
                    println!("{way}, after {gone} Backspaces: {} letters wrong", wrong(&want, &text(field)));
                }
            }
        }
        Ok(())
    })();
    for ((way, _), (wrong, took, all)) in ways.iter().zip(sums) {
        println!("{way}: {wrong} of {all} letters wrong, {:.1} ms a letter", took.as_secs_f32() * 1000.0 / all.max(1) as f32);
    }
    if done.is_ok() {
        clear()?;
        // Saves the empty file and closes its tab.
        cc_inject::press(b'S'.into(), true, false, false)?;
        std::thread::sleep(ms(600));
        if there().is_some() && !title(window).starts_with('*') {
            cc_inject::press(b'W'.into(), true, false, false)?;
        }
    }
    done
}
