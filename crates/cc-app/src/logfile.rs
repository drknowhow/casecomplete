//! The log file, which holds no typed text.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;

/// First line of the file. A log without it is from 0.1.4 or earlier, which wrote typed words
/// into it, and is replaced.
const MARK: &str = "CaseComplete log. No typed text is written here.";
const MAX_BYTES: u64 = 5 << 20;

pub fn open(path: &Path) -> std::io::Result<File> {
    let keep = File::open(path).is_ok_and(|f| {
        let small = f.metadata().is_ok_and(|m| m.len() <= MAX_BYTES);
        let mut first = String::new();
        small && BufReader::new(f).read_line(&mut first).is_ok() && first.trim_end() == MARK
    });
    if keep {
        return OpenOptions::new().append(true).open(path);
    }
    let _ = std::fs::remove_file(path);
    let mut log = OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(log, "{MARK}")?;
    Ok(log)
}

/// The name of an event or command without what it carries: `Char('a')` gives `Char`.
pub fn kind(value: &impl std::fmt::Debug) -> String {
    let text = format!("{value:?}");
    text[..text.find(['(', ' ', '{']).unwrap_or(text.len())].to_string()
}

/// A panic message without the text it quotes: slicing in the middle of a character quotes
/// the whole string.
pub fn panic_text(message: &str) -> &str {
    if message.starts_with("called `") {
        return message;
    }
    let end = ["; it is inside", " of `", " when slicing", "`"].iter().filter_map(|cut| message.find(cut)).min();
    &message[..end.unwrap_or(message.len())]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message_of(f: impl FnOnce() + std::panic::UnwindSafe) -> String {
        let payload = std::panic::catch_unwind(f).unwrap_err();
        payload.downcast_ref::<String>().cloned().or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string())).unwrap()
    }

    #[test]
    fn a_log_from_before_the_mark_is_replaced_and_a_marked_one_goes_on() {
        let path = std::env::temp_dir().join(format!("cc-log-{}.log", std::process::id()));
        std::fs::write(&path, "fix \"hunter2\" -> \"hunter\"\n").unwrap();
        writeln!(open(&path).unwrap(), "first run").unwrap();
        writeln!(open(&path).unwrap(), "second run").unwrap();
        let log = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(log.lines().collect::<Vec<_>>(), [MARK, "first run", "second run"]);
    }

    #[test]
    fn panic_messages_do_not_quote_what_was_typed() {
        let typed = "caf\u{e9} hunter2".to_string();
        let (a, b) = (typed.clone(), typed.clone());
        for message in [
            message_of(move || drop(typed[..4].to_string())),
            message_of(move || drop(a[..99].to_string())),
            message_of(move || drop(b[std::hint::black_box(3)..std::hint::black_box(1)].to_string())),
        ] {
            assert!(message.contains("hunter2"), "this Rust quotes no text any more: {message}");
            let kept = panic_text(&message);
            assert!(!kept.contains("hunter2") && !kept.contains('\u{e9}') && !kept.is_empty(), "{kept}");
        }
        assert_eq!(panic_text("called `Option::unwrap()` on a `None` value"), "called `Option::unwrap()` on a `None` value");
    }

    #[test]
    fn kinds_leave_out_what_an_event_carries() {
        assert_eq!(kind(&cc_hook::HookEvent::Char('x')), "Char");
        assert_eq!(kind(&cc_hook::HookEvent::Backspace), "Backspace");
        assert_eq!(kind(&cc_ui::UiCommand::SetAutocorrect("a".into(), "b".into())), "SetAutocorrect");
    }
}
