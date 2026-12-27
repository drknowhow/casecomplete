//! Which single word to offer at the caret: the rest of the one being typed, or the next one.
//!
//! The model is asked once for each word, when the one before it ends. Its answer, the
//! likeliest next tokens, then serves for every letter of the word.

/// Letters an offer has to spare the user, at least. Tab costs one key.
const MIN_LEFT: usize = 3;
/// How much of what the model's list leaves out begins with the letters typed, for each of
/// them. Measured with `examples/word_eval.rs`: 0 offers more and is wrong more often.
const UNSEEN_PER_LETTER: f32 = 0.1;
/// The text sent to the model is as long as this at most, in characters, and its start moves by
/// `STEP` at a time: while it stays, the server has all but the last word read already.
const LONGEST: usize = 1200;
const STEP: usize = 400;
/// So much more is known of the text before what is sent, in characters: a secret at the start
/// of that may have its label in there.
pub const MARGIN: usize = 200;

/// The text before the caret, cut for a question about the word at the caret.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cut<'a> {
    /// Up to the word, without the spaces before it: after a space small models answer with
    /// digits.
    pub before: &'a str,
    /// Its letters so far.
    pub typed: &'a str,
    /// The space before the word is still to come, because the user took the word before it.
    space_due: bool,
    /// The word follows `before` directly, as after a bracket or a new line.
    glued: bool,
}

/// None where no word is to be offered, as inside an address or a path. `after_taken`: the text
/// ends with a word that the user took, so the next one is meant and not the rest of this one.
pub fn cut(text: &str, after_taken: bool) -> Option<Cut<'_>> {
    if after_taken {
        return Some(Cut { before: text, typed: "", space_due: true, glued: false });
    }
    let start = text.trim_end_matches(|c: char| c.is_alphanumeric() || c == '\'').len();
    let (left, typed) = text.split_at(start);
    let before = left.trim_end_matches(' ');
    let glued = before.len() == left.len() || before.is_empty() || before.ends_with('\n');
    let opens = |c: char| c.is_whitespace() || matches!(c, '(' | '[' | '{' | '"' | '\u{201c}' | '\u{2018}');
    if glued && !before.chars().next_back().is_none_or(opens) {
        return None;
    }
    Some(Cut { before, typed, space_due: false, glued })
}

/// The last part of `text`, as much of it as is worth sending to the model. It begins with a
/// whole word. `cut`: `text` is itself only the end of a longer one.
pub fn window(text: &str, cut: bool) -> &str {
    let over = text.chars().count().saturating_sub(LONGEST).div_ceil(STEP) * STEP;
    let skip = over.max(if cut { MARGIN } else { 0 });
    if skip == 0 {
        return text;
    }
    let left = text.char_indices().nth(skip).map_or("", |(at, _)| &text[at..]);
    left.find(char::is_whitespace).map_or("", |at| left[at..].trim_start())
}

/// The part of `text` that is looked through for secrets before some of it is sent.
pub fn searched(text: &str) -> &str {
    let skip = text.chars().count().saturating_sub(LONGEST + MARGIN);
    text.char_indices().nth(skip).map_or(text, |(at, _)| &text[at..])
}

#[derive(Debug, PartialEq)]
pub struct Found {
    /// What is still to be typed, with the space before it when that is due.
    pub rest: String,
    /// This word's share of everything that begins with the letters typed so far.
    pub confidence: f32,
}

impl Found {
    pub fn is_worth_a_tab(&self) -> bool {
        self.rest.trim_start().chars().count() >= MIN_LEFT
    }
}

/// The likeliest word at `cut`, given the model's likeliest next tokens after `cut.before`, as
/// (text, log probability). `is_word` keeps pieces of words out.
pub fn find(top: &[(String, f32)], cut: &Cut, is_word: impl Fn(&str) -> bool) -> Option<Found> {
    let typed: Vec<char> = cut.typed.chars().collect();
    let same = |a: char, b: char| a == b || a.to_lowercase().eq(b.to_lowercase());
    // Each word that goes on from the letters typed: what is left of it, and the word.
    let mut words: Vec<(&str, &str, f32)> = Vec::new();
    let (mut fitting, mut seen) = (0.0, 0.0);
    for (token, logprob) in top {
        let p = logprob.exp();
        seen += p;
        let word = match (token.strip_prefix(' '), cut.glued) {
            (Some(word), false) => word,
            (None, true) => token.as_str(),
            _ => continue,
        };
        if word.is_empty() || !word.chars().all(|c| c.is_alphabetic() || c == '\'') {
            continue;
        }
        let common = typed.iter().zip(word.chars()).take_while(|(t, c)| same(**t, *c)).count();
        if common == typed.len() {
            fitting += p;
            let rest = &word[word.char_indices().nth(common).map_or(word.len(), |(at, _)| at)..];
            match words.iter_mut().find(|(r, ..)| *r == rest) {
                Some(known) => known.2 += p,
                None => words.push((rest, word, p)),
            }
        } else if common == word.chars().count() {
            // The letters go on from this token: it may be the start of a longer word.
            fitting += p;
        }
    }
    fitting += (1.0 - seen).max(0.0) * UNSEEN_PER_LETTER.powi(typed.len() as i32);
    if typed.is_empty() {
        // Here everything competes, also what is no word at all.
        fitting = 1.0;
    }
    let (rest, word, p) = words.into_iter().reduce(|best, w| if w.2 > best.2 { w } else { best })?;
    let space = if cut.space_due { " " } else { "" };
    is_word(word).then(|| Found { rest: format!("{space}{rest}"), confidence: p / fitting })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn top(words: &[(&str, f32)]) -> Vec<(String, f32)> {
        words.iter().map(|(word, p)| (word.to_string(), p.ln())).collect()
    }

    fn found(words: &[(&str, f32)], text: &str) -> Option<Found> {
        find(&top(words), &cut(text, false).unwrap(), |w| w != "refrig")
    }

    fn offered(words: &[(&str, f32)], text: &str) -> Option<(String, f32)> {
        let found = found(words, text).filter(Found::is_worth_a_tab)?;
        Some((found.rest, (found.confidence * 100.0).round() / 100.0))
    }

    fn word(rest: &str, confidence: f32) -> Option<(String, f32)> {
        Some((rest.into(), confidence))
    }

    #[test]
    fn the_text_is_cut_before_the_word_at_the_caret() {
        let of = |text| cut(text, false).map(|c| (c.before, c.typed, c.glued));
        assert_eq!(of("see you tom"), Some(("see you", "tom", false)));
        assert_eq!(of("see you  "), Some(("see you", "", false)));
        assert_eq!(of("see you"), Some(("see", "you", false)));
        assert_eq!(of("well, I don't"), Some(("well, I", "don't", false)));
        assert_eq!(of("Hi,\nth"), Some(("Hi,\n", "th", true)));
        assert_eq!(of("Hi,\n  th"), Some(("Hi,\n", "th", true)));
        assert_eq!(of("so (th"), Some(("so (", "th", true)));
        assert_eq!(of("caf\u{e9} \u{e9}t"), Some(("caf\u{e9}", "\u{e9}t", false)));
        assert_eq!(of("th"), Some(("", "th", true)));
        assert_eq!(cut("see you", true).map(|c| (c.before, c.typed, c.space_due)), Some(("see you", "", true)));
        for inside in ["at www.exam", "C:\\Users", "to anna@exam", "a well-kn", "word,ne", "and/o", "done."] {
            assert_eq!(of(inside), None, "{inside}");
        }
    }

    #[test]
    fn a_long_text_keeps_its_start_while_a_word_is_typed() {
        let text = "seven letters and so on ".repeat(80);
        let window = |text| super::window(text, false);
        let long = window(&text);
        assert!((LONGEST - STEP - 10..=LONGEST).contains(&long.chars().count()), "{}", long.len());
        assert!(text.ends_with(long) && !long.starts_with(' '));
        let start = |n: usize| n - window(&text[..n]).len();
        let starts: std::collections::HashSet<usize> = (1500..1500 + STEP / 2).map(start).collect();
        assert!(starts.len() <= 2, "{starts:?}");
        assert_eq!(window("short"), "short");
        let accents = "\u{e9}t\u{e9} ".repeat(500);
        assert!(accents.ends_with(window(&accents)));
        let one_word = "\u{e9}".repeat(1500);
        assert_eq!(window(&one_word), "", "a part of a word is not sent");
    }

    #[test]
    fn what_is_sent_is_searched_with_a_margin_before_it() {
        for n in [0, 100, 201, 900, 1199, 1201, 1450, 2000] {
            let text = "\u{e9}t\u{e9} ".repeat(500).chars().take(n).collect::<String>();
            for cut in [false, true] {
                let (sent, searched) = (window(&text, cut), searched(&text));
                assert!(text.ends_with(searched) && searched.ends_with(sent), "{n}");
                let before = searched.chars().count() - sent.chars().count();
                let whole = !cut && searched.len() == text.len() && sent.len() == text.len();
                assert!(whole || sent.is_empty() || before >= MARGIN, "{n} {cut}: {before}");
            }
        }
        assert_eq!(window("short", true), "");
    }

    #[test]
    fn the_rest_of_the_word_is_offered_with_its_share_of_what_fits() {
        let after_see_you = [(" tomorrow", 0.4), (" there", 0.2), (" soon", 0.2), (" to", 0.1), (" at", 0.1)];
        assert_eq!(offered(&after_see_you, "see you "), word("tomorrow", 0.4));
        assert_eq!(offered(&after_see_you, "see you t"), word("omorrow", 0.57), "against `there` and `to`");
        assert_eq!(offered(&after_see_you, "see you to"), word("morrow", 0.8), "`to` may be all");
        assert_eq!(offered(&after_see_you, "see you tom"), word("orrow", 0.8), "or the start of another word");
        assert_eq!(offered(&after_see_you, "see you tomorr"), None, "not worth a Tab");
        assert_eq!(offered(&after_see_you, "see you tx"), None);
        assert_eq!(offered(&[], "see you t"), None);
    }

    #[test]
    fn what_the_list_leaves_out_counts_against_a_word() {
        let short = [(" tomorrow", 0.4)];
        assert_eq!(offered(&short, "see you "), word("tomorrow", 0.4));
        assert_eq!(offered(&short, "see you t"), word("omorrow", 0.87));
        assert_eq!(offered(&short, "see you to"), word("morrow", 0.99));
    }

    #[test]
    fn capitals_do_not_matter_once_a_letter_is_typed() {
        let mixed = [(" The", 0.3), (" there", 0.3), (" There", 0.3), (" a", 0.1)];
        assert_eq!(found(&mixed, "And ").unwrap().rest, "The", "of equals the first");
        assert_eq!(offered(&mixed, "And th"), word("ere", 0.67));
        assert_eq!(offered(&mixed, "And TH"), word("ere", 0.67));
        // A letter that is two in the other case.
        assert_eq!(offered(&[(" \u{130}stanbul", 0.9)], "to \u{130}s"), word("tanbul", 1.0));
    }

    #[test]
    fn only_words_are_offered() {
        assert_eq!(offered(&[(" refrig", 0.9)], "the "), None, "a piece of a word");
        assert_eq!(offered(&[(" 2026", 0.9), (" ...", 0.05)], "in "), None);
        assert_eq!(offered(&[("ation", 0.9)], "inform "), None, "the space is typed already");
        assert_eq!(offered(&[(" the", 0.1), ("them", 0.9)], "(t"), word("hem", 1.0), "after a bracket");
    }

    #[test]
    fn after_a_word_that_was_taken_the_next_one_brings_its_space() {
        let next = find(&top(&[(" morning", 0.8), ("ly", 0.1)]), &cut("this", true).unwrap(), |_| true).unwrap();
        assert_eq!(next.rest, " morning");
        assert!((next.confidence - 0.8).abs() < 1e-6);
        let short = Found { rest: " is".into(), confidence: 1.0 };
        assert!(!short.is_worth_a_tab(), "the space is typed anyway");
    }
}
