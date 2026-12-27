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
}
