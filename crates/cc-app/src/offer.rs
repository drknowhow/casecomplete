//! What became of one suggestion, for the counts. A suggestion counts from the moment it is
//! drawn, and it is counted once, when nothing of it is left on the screen.

use std::ops::Range;
use std::time::{Duration, Instant};

use cc_store::Outcome;

use crate::ghost;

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
    /// All of it as far as the model has written it.
    pub text: String,
    pub confidence: f32,
    /// From the last key to the first time it was drawn. None while it never was.
    pub drawn_after: Option<Duration>,
    /// Characters from the front that the user typed or took.
    used: usize,
    /// What was taken with Tab or Ctrl+Tab.
    taken: String,
    /// Where the taken text stands in the shadow, in characters.
    place: Range<usize>,
}

/// An offer that is over, ready to be counted.
#[derive(Debug, PartialEq)]
pub struct Ended {
    pub outcome: Outcome,
    /// The text the user took; all of the suggestion when they took none.
    pub text: String,
    pub confidence: f32,
    pub latency_ms: u32,
    /// Where the taken text stands in the shadow, in characters.
    pub place: Range<usize>,
}

impl Offer {
    /// The user typed its next character.
    pub fn typed_along(&mut self) {
        self.used += 1;
    }

    /// The user took `text`, which now ends at character `end` of the shadow.
    pub fn take(&mut self, text: &str, end: usize) {
        let len = text.chars().count();
        if self.taken.is_empty() {
            self.place = end.saturating_sub(len)..end;
        }
        self.place.end = end;
        self.used += len;
        self.taken.push_str(text);
    }

    /// None when it was never drawn: then it was no suggestion to the user.
    pub fn end(self, why: Gone) -> Option<Ended> {
        let latency_ms = self.drawn_after?.as_millis() as u32;
        let first_word = self.text[..ghost::next_word(&self.text)].trim_end().chars().count();
        let outcome = if !self.taken.is_empty() {
            Outcome::Accepted
        } else if first_word > 0 && self.used >= first_word {
            Outcome::Typed
        } else if why == Gone::PassedOver {
            Outcome::Ignored
        } else {
            Outcome::Unknown
        };
        let text = if outcome == Outcome::Accepted { self.taken } else { self.text };
        Some(Ended { outcome, text, confidence: self.confidence, latency_ms, place: self.place })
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

#[cfg(test)]
mod tests {
    use super::*;

    fn drawn(text: &str) -> Offer {
        Offer { text: text.into(), confidence: 0.5, drawn_after: Some(Duration::from_millis(140)), ..Offer::default() }
    }

    fn outcome(offer: Offer, why: Gone) -> Outcome {
        offer.end(why).unwrap().outcome
    }

    #[test]
    fn one_that_was_never_drawn_does_not_count() {
        assert!(Offer { text: " brown fox".into(), ..Offer::default() }.end(Gone::PassedOver).is_none());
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
        offer.take("brown ", 16);
        offer.take("fox ", 20);
        let ended = offer.end(Gone::PassedOver).unwrap();
        assert_eq!((ended.outcome, ended.text.as_str(), ended.latency_ms), (Outcome::Accepted, "brown fox ", 140));
        let taken = Taken { event_id: 1, since: Instant::now(), place: ended.place };
        assert!(!taken.deleted(15) && taken.deleted(14), "10 characters from 10 on");
    }
}
