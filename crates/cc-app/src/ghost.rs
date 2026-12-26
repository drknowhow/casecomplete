//! Pure text steps of a suggestion.

/// Bytes of the next word of `ghost`: the whitespace before it, the word, and one whitespace
/// character after it.
pub fn next_word(ghost: &str) -> usize {
    let start = ghost.len() - ghost.trim_start().len();
    ghost[start..]
        .char_indices()
        .find(|(_, c)| c.is_whitespace())
        .map_or(ghost.len(), |(at, c)| start + at + c.len_utf8())
}

#[derive(Debug, PartialEq, Eq)]
pub enum Healed<'a> {
    /// The completion went on from the half-typed word with this.
    Rest(&'a str),
    /// It agrees so far but is shorter than that word.
    Short,
    Differs,
}

/// What `completion` adds to `typed`, the half-typed word it has to start with in any case.
pub fn heal<'a>(completion: &'a str, typed: &str) -> Healed<'a> {
    let mut rest = completion.chars();
    for t in typed.chars() {
        match rest.next() {
            None => return Healed::Short,
            Some(c) if c == t || c.to_lowercase().eq(t.to_lowercase()) => {}
            Some(_) => return Healed::Differs,
        }
    }
    Healed::Rest(rest.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_next_word_takes_its_spaces_along() {
        for (ghost, word) in [
            (" quick brown fox", " quick "),
            ("ick brown", "ick "),
            (" end.", " end."),
            ("", ""),
            ("  ", "  "),
        ] {
            assert_eq!(&ghost[..next_word(ghost)], word, "{ghost:?}");
        }
    }

    #[test]
    fn a_wide_space_after_the_next_word_is_not_cut_in_half() {
        assert_eq!(next_word("10\u{a0}km"), "10\u{a0}".len());
        assert_eq!(next_word(" caf\u{e9}\u{202f}noir"), " caf\u{e9}\u{202f}".len());
    }

    #[test]
    fn a_completion_continues_the_half_typed_word() {
        assert_eq!(heal("quick brown", "Qui"), Healed::Rest("ck brown"));
        assert_eq!(heal("qu", "qui"), Healed::Short);
        assert_eq!(heal("slow", "qui"), Healed::Differs);
        assert_eq!(heal("qui", "qui"), Healed::Rest(""));
    }

    #[test]
    fn letters_whose_cases_differ_in_length_do_not_panic() {
        // The Kelvin sign is three bytes, its lowercase one.
        assert_eq!(heal("\u{212a}g more", "k"), Healed::Rest("g more"));
        assert_eq!(heal("\u{130}stanbul", "i"), Healed::Differs);
    }
}
