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
    // Removed rather than emptied: a copy of 0.1.4 that still runs keeps writing to the old one.
    if std::fs::remove_file(path).is_err() && path.exists() {
        File::create(path)?;
    }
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
/// the whole string, and `unwrap` shows the error it met.
pub fn panic_text(message: &str) -> &str {
    let cuts: &[&str] = if message.starts_with("index out of bounds: ") {
        &[]
    } else if message.starts_with("called `") {
        &[": "]
    } else {
        &["; it is inside", " of `", " when slicing", "`", ": "]
    };
    let end = cuts.iter().filter_map(|cut| message.find(cut)).min();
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

    /// Another program holds the file open without letting it be deleted.
    #[test]
    fn an_old_log_that_cannot_be_removed_is_emptied() {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ_WRITE: u32 = 3;
        let path = std::env::temp_dir().join(format!("cc-log-held-{}.log", std::process::id()));
        std::fs::write(&path, "fix \"hunter2\" -> \"hunter\"\n").unwrap();
        let held = OpenOptions::new().read(true).share_mode(FILE_SHARE_READ_WRITE).open(&path).unwrap();
        writeln!(open(&path).unwrap(), "first run").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), format!("{MARK}\nfirst run\n"));
        drop(held);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn panic_messages_do_not_quote_what_was_typed() {
        let typed = "caf\u{e9} hunter2".to_string();
        let (a, b, c, d) = (typed.clone(), typed.clone(), typed.clone(), typed.clone());
        // The wording changes between Rust versions, and newer ones quote less.
        let older = [
            "byte index 4 is not a char boundary; it is inside '\u{e9}' (bytes 3..5) of `caf\u{e9} hunter2`",
            "end byte index 99 is out of bounds of `caf\u{e9} hunter2`",
            "begin <= end (3 <= 1) when slicing `caf\u{e9} hunter2`",
        ];
        let from_this_rust = [
            message_of(move || drop(typed[..4].to_string())),
            message_of(move || drop(a[..99].to_string())),
            message_of(move || drop(b[std::hint::black_box(3)..std::hint::black_box(1)].to_string())),
            message_of(move || Err::<(), _>(c).unwrap()),
            message_of(move || Err::<(), _>(d).expect("the answer")),
        ];
        for message in older.map(String::from).into_iter().chain(from_this_rust) {
            let kept = panic_text(&message);
            assert!(!kept.contains("hunter2") && !kept.contains('\u{e9}') && !kept.is_empty(), "{kept}");
        }
        for whole in ["called `Option::unwrap()` on a `None` value", "index out of bounds: the len is 3 but the index is 5"] {
            assert_eq!(panic_text(whole), whole);
        }
        assert_eq!(panic_text("called `Result::unwrap()` on an `Err` value: \"x\""), "called `Result::unwrap()` on an `Err` value");
    }

    #[test]
    fn kinds_leave_out_what_an_event_carries() {
        assert_eq!(kind(&cc_hook::HookEvent::Char('x')), "Char");
        assert_eq!(kind(&cc_hook::HookEvent::Backspace), "Backspace");
        assert_eq!(kind(&cc_ui::UiCommand::SetAutocorrect("a".into(), "b".into())), "SetAutocorrect");
    }
}
