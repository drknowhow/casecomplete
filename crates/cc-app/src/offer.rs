//! What became of one suggestion, for the counts. A suggestion counts when it was on the screen
//! before the app took it away, and it is counted once, when nothing of it is left there. One
//! that gets painted while its removal is already on the way is gone within a frame and does
//! not count.

use std::ops::Range;
use std::time::{Duration, Instant};

use cc_store::Outcome;

use cc_hook::next_word;

/// Text taken from a suggestion and deleted this soon counts as undone.
const UNDO_WITHIN: Duration = Duration::from_secs(10);

/// Why a suggestion went away.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gone {
    /// The user went on without it, or pressed Esc.
    PassedOver,
    /// Nothing of it was left, or something else took it away: a click, another window, the
    /// wheel, the app itself. That says nothing about the suggestion.
    Other,
}

#[derive(Debug, Default)]
pub struct Offer {
    /// All of it as far as the model has written it. Places in it are counted in characters.
    pub text: String,
    /// It is a sentence that the user asked for, and not just a word.
    pub sentence: bool,
    pub confidence: f32,
    asked: Option<Instant>,
    /// From that key to the first time it was on the screen. None while it never was.
    seen_after: Option<Duration>,
    /// Its pictures that were on the screen: the number, and how far into the text it went.
    pictures: Vec<(u64, usize)>,
    /// The user typed or took it up to here.
    used: usize,
    /// What was taken with Tab or Ctrl+Tab, and when last.
    taken: String,
    taken_at: Option<Instant>,
    /// How many times.
    takes: u32,
    /// Where the taken text stands in the shadow, in characters.
    place: Range<usize>,
}

/// An offer that is over, ready to be counted.
#[derive(Debug, PartialEq)]
pub struct Ended {
    pub outcome: Outcome,
    /// The text the user took; all that they saw of the suggestion when they took none.
    pub text: String,
    pub sentence: bool,
    pub confidence: f32,
    pub latency_ms: u32,
    /// The keys that the user pressed for it: to ask for it, and to take it.
    pub keys: u32,
    /// When text was last taken, and where all of it stands in the shadow, in characters.
    pub taken: Option<(Instant, Range<usize>)>,
}

impl Offer {
    /// `asked`: when the key was pressed that it follows.
    pub fn new(text: &str, sentence: bool, confidence: f32, asked: Instant) -> Offer {
        Offer { text: text.into(), sentence, confidence, asked: Some(asked), ..Offer::default() }
    }

    /// Picture `number`, which goes up to character `end`, was on the screen from `at` on.
    pub fn seen(&mut self, number: u64, end: usize, at: Instant) {
        self.pictures.push((number, end));
        let asked = self.asked.unwrap_or(at);
        self.seen_after.get_or_insert(at.saturating_duration_since(asked));
    }

    /// How many characters picture `number` shows that the user has not typed or taken yet. 0
    /// when it was a picture of another suggestion.
    pub fn in_view(&self, number: u64) -> usize {
        let end = self.pictures.iter().find(|(n, _)| *n == number).map_or(0, |(_, end)| *end);
        end.saturating_sub(self.used)
    }

    /// From the key to the first time it was on the screen. None while it never was.
    pub fn seen_after(&self) -> Option<Duration> {
        self.seen_after
    }

    /// The user typed its next character.
    pub fn typed_along(&mut self) {
        self.used += 1;
    }

    /// The user took `text`, which now ends at character `end` of the shadow.
    pub fn take(&mut self, text: &str, end: usize, now: Instant) {
        self.taken_at = Some(now);
        self.takes += 1;
        let len = text.chars().count();
        if self.taken.is_empty() {
            self.place = end.saturating_sub(len)..end;
        }
        self.place.end = end;
        self.used += len;
        self.taken.push_str(text);
    }

    /// The taken text when it ends at character `end` of the shadow, so that nothing was typed
    /// after it.
    pub fn taken_up_to(&self, end: usize) -> bool {
        !self.taken.is_empty() && self.place.end == end
    }

    /// None when it was never on the screen: then it was no suggestion to the user.
    pub fn end(self, why: Gone) -> Option<Ended> {
        let latency_ms = self.seen_after?.as_millis() as u32;
        let end = self.pictures.iter().map(|(_, end)| *end).max().unwrap_or(0);
        let seen: String = self.text.chars().take(end).collect();
        let first_word = seen[..next_word(&seen)].trim_end().chars().count();
        let outcome = if !self.taken.is_empty() {
            Outcome::Accepted
        } else if first_word > 0 && self.used >= first_word {
            Outcome::Typed
        } else if why == Gone::PassedOver {
            Outcome::Ignored
        } else {
            Outcome::Unknown
        };
        let text = if outcome == Outcome::Accepted { self.taken } else { seen };
        let taken = self.taken_at.map(|at| (at, self.place));
        let keys = self.takes + u32::from(self.sentence);
        Some(Ended { outcome, text, sentence: self.sentence, confidence: self.confidence, latency_ms, keys, taken })
    }
}

/// Text just taken, to notice when the user deletes it again.
#[derive(Debug)]
pub struct Taken {
    pub event_id: i64,
    pub since: Instant,
    pub place: Range<usize>,
}

impl Taken {
    /// A Backspace left `len` characters in the shadow: more than half of the text is gone.
    pub fn deleted(&self, len: usize) -> bool {
        len < self.place.start + self.place.len().div_ceil(2)
    }

    pub fn settled(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.since) >= UNDO_WITHIN
    }
}

const NEW_LINES: [char; 4] = ['\r', '\n', '\u{2028}', '\u{2029}'];

/// What follows the empty lines at the start of `token`, None when it does not begin with one.
pub fn after_empty_lines(token: &str) -> Option<&str> {
    let text = token.trim_start().len();
    let end = token[..token.len() - text].rfind(NEW_LINES)?;
    Some(token[end..].trim_start_matches(NEW_LINES))
}

/// What a grey text shows of `token`, which the model wrote, and whether the sentence is over,
/// as it is with its line: a new line typed into a chat field sends the message, and a tab leaves
/// the field.
pub fn first_line(token: &str) -> (String, bool) {
    let end = token.find(NEW_LINES);
    let line = &token[..end.unwrap_or(token.len())];
    (line.replace('\t', " ").replace(char::is_control, ""), end.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sentence_is_over_with_its_line() {
        for (token, shown, over) in [
            (" how", " how", false),
            ("how\nare", "how", true),
            ("\r\n", "", true),
            ("so\u{2028}it", "so", true),
            ("so\tit\u{7}s", "so its", false),
        ] {
            assert_eq!(first_line(token), (shown.into(), over), "{token:?}");
        }
        for (token, rest) in [("\n\n", Some("")), (" \n Thank\n", Some(" Thank\n")), (" Thank\n", None), ("", None)] {
            assert_eq!(after_empty_lines(token), rest, "{token:?}");
        }
    }

    fn drawn(text: &str) -> Offer {
        let now = Instant::now();
        let mut offer = Offer { text: text.into(), confidence: 0.5, asked: Some(now), ..Offer::default() };
        offer.seen(1, text.chars().count(), now + Duration::from_millis(140));
        offer
    }

    fn outcome(offer: Offer, why: Gone) -> Outcome {
        offer.end(why).unwrap().outcome
    }

    #[test]
    fn one_that_was_never_drawn_does_not_count() {
        assert!(Offer { text: " brown fox".into(), ..Offer::default() }.end(Gone::PassedOver).is_none());
    }

    #[test]
    fn only_what_was_on_the_screen_counts() {
        let now = Instant::now();
        let mut offer = Offer { text: "brown fox".into(), asked: Some(now), ..Offer::default() };
        offer.seen(3, 5, now + Duration::from_millis(140));
        offer.seen(4, 9, now + Duration::from_millis(180));
        offer.typed_along();
        offer.text.push_str(" jumps");
        assert_eq!((offer.in_view(3), offer.in_view(4), offer.in_view(2)), (4, 8, 0));
        let ended = offer.end(Gone::PassedOver).unwrap();
        assert_eq!((ended.text.as_str(), ended.latency_ms, ended.taken), ("brown fox", 140, None));
    }

    #[test]
    fn passed_over_and_taken_away_are_told_apart() {
        assert_eq!(outcome(drawn(" brown fox"), Gone::PassedOver), Outcome::Ignored);
        assert_eq!(outcome(drawn(" brown fox"), Gone::Other), Outcome::Unknown);
    }

    #[test]
    fn typing_its_first_word_shows_that_it_was_right() {
        let typed = |n| {
            let mut offer = drawn("own fox jumps");
            (0..n).for_each(|_| offer.typed_along());
            offer
        };
        assert_eq!(outcome(typed(2), Gone::PassedOver), Outcome::Ignored);
        assert_eq!(outcome(typed(3), Gone::PassedOver), Outcome::Typed);
        assert_eq!(outcome(typed(3), Gone::Other), Outcome::Typed);
    }

    #[test]
    fn only_what_was_taken_is_counted_as_taken() {
        let mut offer = drawn(" brown fox jumps");
        offer.typed_along();
        let now = Instant::now();
        offer.take("brown ", 16, now);
        offer.take("fox ", 20, now);
        assert!(offer.taken_up_to(20) && !offer.taken_up_to(16));
        let ended = offer.end(Gone::PassedOver).unwrap();
        assert_eq!((ended.outcome, ended.text.as_str(), ended.latency_ms), (Outcome::Accepted, "brown fox ", 140));
        assert_eq!(ended.keys, 2);
        let (since, place) = ended.taken.unwrap();
        let taken = Taken { event_id: 1, since, place };
        assert!(!taken.deleted(15) && taken.deleted(14), "10 characters from 10 on");
    }
}
