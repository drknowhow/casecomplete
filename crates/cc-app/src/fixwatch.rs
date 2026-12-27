//! Follows the last fix until it counts as kept, to notice when the user types over it.
//! Deleting the text around it says nothing about the fix.

use std::ops::Range;
use std::time::Instant;

pub struct FixWatch {
    pub event_id: i64,
    pub since: Instant,
    /// Where the fixed word stands in the shadow buffer, in characters. None when that can no
    /// longer be told.
    word: Option<Range<usize>>,
    /// The shadow starts where the field does, so that places in it stay the same when the
    /// field is read again.
    whole: bool,
    /// The shadow holds the text `word` was counted in. Not so between a click or a shortcut
    /// and the next read of the field.
    known: bool,
}

impl FixWatch {
    pub fn new(event_id: i64, since: Instant, word: Range<usize>, whole: bool) -> FixWatch {
        FixWatch { event_id, since, word: Some(word), whole, known: true }
    }

    /// The user types a character behind `len` others. True when that is inside the fixed
    /// word, whose end is then deleted.
    pub fn typed_over(&self, len: usize) -> bool {
        self.known && len > 0 && self.word.as_ref().is_some_and(|w| w.contains(&len))
    }

    /// A Backspace left `len` characters. False when the word and more before it is gone.
    pub fn survives(&self, len: usize) -> bool {
        !self.known || self.word.as_ref().is_none_or(|w| len > 0 && len >= w.start)
    }

    /// The caret may have moved: the shadow is empty until the field is read again.
    pub fn lose_sight(&mut self) {
        self.known = false;
    }

    /// The user went to another field, whose text may have the same length.
    pub fn leave(&mut self) {
        self.word = None;
    }

    /// Where the fixed word stands in the shadow, in characters, as long as that is known.
    pub fn word(&self) -> Option<Range<usize>> {
        self.word.clone().filter(|_| self.known)
    }

    /// The shadow, `old` characters long, was replaced by the `new` ones read from the field.
    pub fn read_again(&mut self, old: usize, new: usize, whole: bool) {
        self.word = match self.word.take() {
            // The same text, with more or less of it in front.
            Some(w) if self.known => (w.start + new).checked_sub(old).map(|start| start..start + w.len()),
            Some(w) if self.whole && whole && new > 0 && new >= w.start => Some(w),
            _ => None,
        };
        self.whole = whole;
        self.known = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// "I receive ", fixed just now.
    fn fixed() -> FixWatch {
        FixWatch::new(1, Instant::now(), 2..9, true)
    }

    #[test]
    fn typing_on_or_deleting_the_text_is_no_undo() {
        let mut w = fixed();
        assert!((10..40).all(|len| !w.typed_over(len)), "typing on");
        assert!((2..10).all(|len| w.survives(len)));
        assert!(!w.survives(1), "deleted past the word");
        assert!(!FixWatch::new(1, Instant::now(), 0..7, true).survives(0), "the word was all there was");
        // Ctrl+A, Backspace, and the next sentence starts the same.
        w.lose_sight();
        assert!(w.survives(0));
        w.read_again(0, 0, true);
        assert!((0..12).all(|len| !w.typed_over(len)));
    }

    #[test]
    fn typing_where_the_word_stood_is_an_undo() {
        let w = fixed();
        assert!(w.typed_over(8), "receiv|");
        assert!(w.typed_over(2), "I |, retyped from its start");
        assert!(!w.typed_over(9), "receive|s adds to it");
    }

    #[test]
    fn a_click_into_the_word_is_followed_when_the_whole_field_is_known() {
        let mut w = fixed();
        w.lose_sight();
        assert!(!w.typed_over(5), "not before the field is read");
        w.read_again(0, 5, true);
        assert!(w.typed_over(5));
        let mut part = FixWatch::new(1, Instant::now(), 2..9, false);
        part.lose_sight();
        part.read_again(0, 5, true);
        assert!(!part.typed_over(5), "counted from another place");
    }

    #[test]
    fn another_field_of_the_same_length_is_not_taken_for_this_one() {
        let mut w = fixed();
        assert_eq!(w.word(), Some(2..9));
        w.leave();
        w.lose_sight();
        w.read_again(0, 5, true);
        assert!(!w.typed_over(5) && w.word().is_none());
    }

    #[test]
    fn the_word_moves_with_text_read_in_front_of_it() {
        let mut w = FixWatch::new(1, Instant::now(), 2..9, false);
        w.read_again(10, 110, true);
        assert!(w.typed_over(102) && !w.typed_over(8) && !w.typed_over(110));
        w.read_again(110, 5, false);
        assert!(!w.typed_over(3));
    }
}
