//! Checks an auto-fix must pass before it is typed into someone's text, and the breaker that
//! stops auto-fix in a window where fixes keep going wrong.

use std::collections::HashMap;
use std::ops::Range;
use std::time::{Duration, Instant};

use cc_correct::Severity;

/// Two undone fixes this close together in one window trip the breaker.
const UNDO_WINDOW: Duration = Duration::from_secs(15);
const UNDO_LIMIT: usize = 2;
pub const PAUSE: Duration = Duration::from_secs(60);
/// Characters compared by [`same_tail`].
pub const TAIL: usize = 32;
/// Characters the field may lag behind the shadow and still count as [`Tail::Behind`].
const LAG: usize = 8;

/// Keys that end a word for auto-fix. An apostrophe or hyphen continues the word
/// (`doesn't`, `e-mail`): fixing `doesn` at the apostrophe leaves `does't`.
pub fn closes_word(c: char) -> bool {
    c.is_whitespace() || matches!(c, '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '}' | '"')
}

/// Whether a candidate may be typed without asking at auto-fix `level`. Bold (S2) adds only
/// doubled-letter spelling fixes, which S0 refuses on capitalised words because those look
/// like names (`Outllook` -> `Outlook`).
pub fn eligible(severity: &Severity, rule: &str, original: &str, replacement: &str, level: &Severity) -> bool {
    match severity {
        Severity::S0 | Severity::S1 => severity <= level,
        Severity::S2 => {
            *level >= Severity::S2 && rule == "spell" && cc_correct::is_doubled_letter_typo(original, replacement)
        }
        Severity::S3 => false,
    }
}

/// `s` without the punctuation around it: `(teh` is `teh`, `reviews,` is `reviews`.
pub fn word_core(s: &str) -> &str {
    s.trim_matches(|c: char| !c.is_alphanumeric())
}

/// The characters before and after the letters and digits of `s`.
fn outer_punctuation(s: &str) -> (&str, &str) {
    let not_alnum = |c: char| !c.is_alphanumeric();
    let lead = &s[..s.len() - s.trim_start_matches(not_alnum).len()];
    let trail = &s[s.trim_end_matches(not_alnum).len()..];
    (lead, trail)
}

/// Why `original` -> `replacement` must not be typed, if it must not. A fix replaces one
/// word with one word and keeps the punctuation around it; only an autocorrect entry
/// (`expands`) may stand for several words (`alot` -> `a lot`). `whole_word`: the shadow
/// buffer saw where `original` starts, so the deletion cannot reach into an unseen part of
/// the word. `is_word` says whether a token is spelled right.
pub fn reject(
    original: &str,
    replacement: &str,
    whole_word: bool,
    expands: bool,
    is_word: impl Fn(&str) -> bool,
) -> Option<&'static str> {
    if original.trim().is_empty() || original.chars().any(char::is_whitespace) {
        return Some("changes more than one word");
    }
    if replacement.trim().is_empty() {
        return Some("would delete the word");
    }
    if replacement.chars().any(char::is_whitespace) && !expands {
        return Some("would split the word");
    }
    if outer_punctuation(original) != outer_punctuation(replacement) {
        return Some("would change the punctuation around the word");
    }
    if !whole_word {
        return Some("start of the word not seen");
    }
    if replacement.split_whitespace().any(|token| !is_word(token)) {
        return Some("result is not a known word");
    }
    let letters = |s: &str| s.chars().filter(|c| c.is_alphabetic()).count();
    if letters(replacement) >= 2 && !replacement.chars().any(char::is_lowercase) && original.chars().any(char::is_lowercase) {
        return Some("would turn a word into capitals");
    }
    None
}

/// Whether `field` ends with the end of `shadow`. Word breaks count, so a swallowed space
/// (`previousthe`) is caught; what apps rewrite on their own is ignored: case, smart quotes,
/// the kind and number of spaces, trailing spaces.
pub fn same_tail(field: &str, shadow: &str) -> bool {
    let (field, shadow) = (comparable(field), comparable(shadow));
    field.ends_with(&shadow[shadow.len().saturating_sub(TAIL)..])
}

/// Whether every key typed is in `field`: it ends with `shadow` to the letter, spaces included,
/// and would not if the last few keys were still on their way. `aaa` could be such a text when
/// `a` was typed after it, unless `all` of the text is in the shadow.
pub fn has_all(field: &str, shadow: &str, all: bool) -> bool {
    const LATE: usize = 8;
    let plain = |s: &str| -> Vec<char> { s.replace("\r\n", "\n").replace('\r', "\n").chars().collect() };
    let (field, shadow) = (plain(field), plain(shadow));
    if all {
        return field == shadow;
    }
    let len = shadow.len();
    field.ends_with(&shadow) && len > LATE && (1..=LATE).all(|late| shadow[late..] != shadow[..len - late])
}

/// Whether `field` differs from the end of `shadow` only by words the app mended itself, as
/// Notepad's autocorrect does. `fix` is where the last fix stands in the shadow, in
/// characters: it must read the same in both, with the same word breaks around it. Every
/// other word is the same too, or a finished one that is unknown in the shadow and has a
/// known word close to it in the field.
pub fn mended(field: &str, shadow: &str, fix: &Range<usize>, is_word: impl Fn(&str) -> bool) -> bool {
    let breaks = |s: &str| s.chars().rev().take_while(|c| c.is_whitespace()).count();
    if breaks(field) != breaks(shadow) {
        return false;
    }
    let under_way = breaks(shadow) == 0;
    let len = shadow.chars().count();
    let now = words(field);
    let (mut fix_stands, mut found) = (false, false);
    for (n, (at, typed)) in words(shadow).iter().rev().enumerate() {
        let is_fix = at.start < fix.end && fix.start < at.end;
        if !is_fix && len - at.end >= TAIL {
            break;
        }
        let Some((_, now)) = now.iter().rev().nth(n) else { return false };
        fix_stands |= is_fix && typed == now;
        // The shadow may begin inside its first word.
        if typed == now || (!is_fix && at.start == 0 && now.ends_with(typed.as_str())) {
            continue;
        }
        let close = outer_punctuation(typed) == outer_punctuation(now)
            && cc_correct::edit_distance(word_core(typed), word_core(now)) <= 2;
        if is_fix || (n == 0 && under_way) || !close || is_word(typed) || !is_word(now) {
            return false;
        }
        found = true;
    }
    fix_stands && found
}

/// The words of `s`, folded like [`comparable`], each with its place in `s` in characters.
fn words(s: &str) -> Vec<(Range<usize>, String)> {
    let chars: Vec<char> = s.chars().collect();
    let mut out = Vec::new();
    let mut at = 0;
    for word in chars.split(|c| c.is_whitespace()) {
        if !word.is_empty() {
            let text: String = word.iter().collect();
            out.push((at..at + word.len(), comparable(&text).iter().collect()));
        }
        at += word.len() + 1;
    }
    out
}

/// Field text as UIA gives it, with characters nobody typed turned into spaces one for one,
/// so lengths still match the shadow: U+FFFC stands for an embedded object (an image, a
/// mention chip), and browsers keep a typed space as a no-break space.
pub fn field_text(raw: &str) -> String {
    raw.chars().map(|c| if matches!(c, '\u{FFFC}' | '\u{A0}' | '\u{202F}') { ' ' } else { c }).collect()
}

/// Whether `field`, the text before the caret read just before a fix is typed, ends with
/// `delete`, the text the fix will remove, and has a word break before it. The last
/// character of `delete` is the key that triggered the fix; it may not have reached the
/// field yet, and will before the fix does, since input arrives in order.
pub fn ready_for(field: &str, delete: &str) -> bool {
    let fold = |c: char| match c {
        '\u{2018}' | '\u{2019}' => '\'',
        '\u{201C}' | '\u{201D}' => '"',
        c if c.is_whitespace() => ' ',
        c => c.to_lowercase().next().unwrap_or(c),
    };
    let field: Vec<char> = field_text(field).chars().map(fold).collect();
    let delete: Vec<char> = delete.chars().map(fold).collect();
    let fits = |n: usize| {
        n <= field.len()
            && field[field.len() - n..] == delete[..n]
            && field[..field.len() - n].last().is_none_or(|c| !c.is_alphanumeric())
    };
    !delete.is_empty() && (fits(delete.len()) || (delete.len() > 1 && fits(delete.len() - 1)))
}

/// The dictionary word close to `typo` that the language model clearly prefers over `fix`,
/// given the model's likeliest next tokens (`top`) after the text before the typo: its
/// token is at least four times as likely as any token `fix` starts with. `this morth`
/// gives `month`, where the typing model alone picks `north`.
pub fn model_prefers(typo: &str, fix: &str, top: &[(String, f32)], is_word: impl Fn(&str) -> bool) -> Option<String> {
    let typo = typo.to_lowercase();
    let fix = fix.to_lowercase();
    let reach = (typo.chars().count() / 3).max(2);
    let mut fix_lp = f32::NEG_INFINITY;
    let mut other: Option<(String, f32)> = None;
    for (token, lp) in top {
        let word = token.trim().to_lowercase();
        if word.is_empty() || !word.chars().all(char::is_alphabetic) {
            continue;
        }
        if fix.starts_with(&word) && (word.chars().count() >= 2 || word == fix) {
            fix_lp = fix_lp.max(*lp);
        } else if word.chars().count() >= 2
            && cc_correct::edit_distance(&typo, &word) <= reach
            && is_word(&word)
            && other.as_ref().is_none_or(|(_, best)| lp > best)
        {
            other = Some((word, *lp));
        }
    }
    let (word, lp) = other?;
    (lp - fix_lp >= 4f32.ln()).then_some(word)
}

/// How likely the word [`model_pick`] returns must be as the next token, at least.
const PICK_FLOOR: f32 = -4.6; // ln 0.01
/// Nats of model likelihood that one unit of typing-error cost is worth in [`model_pick`].
const COST_WEIGHT: f32 = 2.0;

/// The word the language model clearly expects where `typo` was typed, among the words the
/// typo may stand for (`options`: word and typing-error cost, from `Checker::typo_options`),
/// given the model's likeliest next tokens (`top`) after the text before the typo. Each
/// option scores how likely the model finds it next, as a whole word token (` month`), less
/// what its typo costs, so a likely word the keys do not explain loses. The best must be
/// in the list, and score four times higher than anything else that could be meant there:
/// another option, a token that starts the typo or an option (` doc` may begin what was
/// typed), or the word as typed, which is as likely as the last token in the list for all
/// the model says. `this morth` gives `month`. After `for the`, `calory` gives nothing,
/// since the model expects neither `calorie` nor `color` there.
pub fn model_pick(typo: &str, options: &[(String, f32)], top: &[(String, f32)]) -> Option<String> {
    model_pick_tuned(typo, options, top, COST_WEIGHT, true)
}

/// [`model_pick`] with its cost weight, and with or without the word as typed as a rival
/// (`typed_rival`), for tuning (examples/fix_eval.rs).
pub fn model_pick_tuned(
    typo: &str,
    options: &[(String, f32)],
    top: &[(String, f32)],
    weight: f32,
    typed_rival: bool,
) -> Option<String> {
    let typo = typo.to_lowercase();
    let floor = top.iter().map(|(_, lp)| *lp).reduce(f32::min)?;
    // Whole-word tokens; one without a leading space would continue the word before the typo.
    let words: Vec<(String, f32)> = top
        .iter()
        .filter_map(|(token, lp)| {
            let word = token.to_lowercase().strip_prefix(' ')?.to_string();
            (!word.is_empty() && word.chars().all(char::is_alphabetic)).then_some((word, *lp))
        })
        .collect();
    let listed = |w: &str| words.iter().find(|(t, _)| t == w).map(|(_, lp)| *lp);
    let options: Vec<(String, f32)> = options.iter().map(|(o, cost)| (o.to_lowercase(), *cost)).collect();
    // (option, its token's log probability if listed, score); an option not in the list is
    // at most as likely as the floor.
    let scored: Vec<(&str, Option<f32>, f32)> = options
        .iter()
        .map(|(o, cost)| {
            let lp = listed(o);
            (o.as_str(), lp, lp.unwrap_or(floor) - weight * cost)
        })
        .collect();
    let (best_at, &(word, lp, score)) = scored
        .iter()
        .enumerate()
        .filter(|(_, (_, lp, _))| lp.is_some())
        .max_by(|a, b| a.1 .2.total_cmp(&b.1 .2))?;
    let mut rival = if typed_rival { floor } else { f32::NEG_INFINITY };
    for (at, (_, _, other)) in scored.iter().enumerate() {
        if at != best_at {
            rival = rival.max(*other);
        }
    }
    for (token, token_lp) in &words {
        let is_option = options.iter().any(|(o, _)| o == token);
        let starts = typo.starts_with(token.as_str()) || options.iter().any(|(o, _)| o.starts_with(token.as_str()));
        if !is_option && token.chars().count() >= 2 && starts {
            rival = rival.max(*token_lp);
        }
    }
    let lp = lp?;
    (lp >= PICK_FLOOR && score - rival >= 4f32.ln()).then(|| word.to_string())
}

/// The end of `s` with letters written as `a` or `A`, digits as `0` and signs as `.`, for the
/// log: it shows a joined or doubled word without showing what was typed.
pub fn shape(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    chars[chars.len().saturating_sub(TAIL)..]
        .iter()
        .map(|&c| match c {
            c if c.is_uppercase() => 'A',
            c if c.is_alphabetic() => 'a',
            c if c.is_numeric() => '0',
            c if c.is_whitespace() => ' ',
            _ => '.',
        })
        .collect()
}

/// How the end of the field's text relates to the end of the shadow buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tail {
    Same,
    /// All but spaces at the end, which some fields never give.
    SpacesDue,
    /// The field has a space or a new line at its end where the shadow ends with a word.
    SpaceAdded,
    /// The field is the shadow without its last few characters: UIA has not caught up.
    Behind,
    /// Something changed the text without the shadow seeing it.
    Different,
}

/// `all`: the shadow holds all of the field's text before the caret, and not just its end.
pub fn compare(field: &str, shadow: &str, all: bool) -> Tail {
    if if all { comparable(field) == comparable(shadow) } else { same_tail(field, shadow) } {
        return match (spaces_at_end(field), spaces_at_end(shadow)) {
            (there, typed) if there < typed => Tail::SpacesDue,
            (1.., 0) if !shadow.is_empty() => Tail::SpaceAdded,
            _ => Tail::Same,
        };
    }
    let chars: Vec<char> = shadow.chars().collect();
    for k in 1..=LAG.min(chars.len()) {
        let older: String = chars[..chars.len() - k].iter().collect();
        // The end of a short text tells little: there all of it has to be the same.
        let short = comparable(&older);
        let behind = if all || short.len() < TAIL / 2 { !short.is_empty() && comparable(field) == short } else { same_tail(field, &older) };
        if behind {
            return Tail::Behind;
        }
    }
    Tail::Different
}

fn spaces_at_end(s: &str) -> usize {
    s.chars().rev().take_while(|c| c.is_whitespace()).count()
}

fn comparable(s: &str) -> Vec<char> {
    let mut out = Vec::new();
    for c in s.trim_end().chars() {
        let c = match c {
            '\u{2018}' | '\u{2019}' => '\'',
            '\u{201C}' | '\u{201D}' => '"',
            c if c.is_whitespace() => ' ',
            c => c,
        };
        if c == ' ' && out.last() == Some(&' ') {
            continue;
        }
        out.extend(c.to_lowercase());
    }
    out
}

/// Pauses auto-fix per window after fixes are undone in quick succession or a fix check
/// fails: both mean the shadow buffer and the field disagree, and further fixes would
/// compound the damage.
#[derive(Default)]
pub struct Breaker {
    undone: HashMap<isize, Vec<Instant>>,
    paused_until: HashMap<isize, Instant>,
}

impl Breaker {
    /// Records an undone fix; true when that trips the breaker.
    pub fn undone(&mut self, hwnd: isize, now: Instant) -> bool {
        let recent = self.undone.entry(hwnd).or_default();
        recent.retain(|t| now.duration_since(*t) < UNDO_WINDOW);
        recent.push(now);
        if recent.len() < UNDO_LIMIT {
            return false;
        }
        recent.clear();
        self.trip(hwnd, now);
        true
    }

    pub fn trip(&mut self, hwnd: isize, now: Instant) {
        self.paused_until.insert(hwnd, now + PAUSE);
    }

    pub fn paused(&self, hwnd: isize, now: Instant) -> bool {
        self.paused_until.get(&hwnd).is_some_and(|t| now < *t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known(token: &str) -> bool {
        let token = token.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase();
        ["the", "does", "doesn't", "i", "a", "lot"].contains(&token.as_str())
    }

    #[test]
    fn a_field_has_all_keys_only_to_the_letter() {
        for (field, shadow, all, has) in [
            ("the quick ", "the quick ", true, true),
            ("the quick", "the quick ", true, false),
            ("the quick ", "the quick  ", true, false),
            ("The quick ", "the quick ", true, false),
            ("a\rthe ", "a\nthe ", true, true),
            ("a\r\nthe ", "a\nthe ", true, true),
            // More of it stands before what was typed here.
            ("see the quick ", "the quick ", false, true),
            ("see the quick ", "the quick ", true, false),
            ("see the quick", "the quick ", false, false),
            ("quick ", "the quick ", false, false),
            // One key more may be on its way, or three.
            ("aaaaaaaaaaaa", "aaaaaaaaaa", false, false),
            ("ha ha ha ha ha ", "ha ha ha ha ", false, false),
            ("see so ", "so ", false, false),
        ] {
            assert_eq!(has_all(field, shadow, all), has, "{field:?} {shadow:?} {all}");
        }
    }

    #[test]
    fn apostrophes_and_hyphens_continue_a_word() {
        for c in ['\'', '\u{2019}', '-', '_', '/', '@'] {
            assert!(!closes_word(c), "{c:?}");
        }
        for c in [' ', '\n', '\t', '.', ',', '?', '!', ':', ';', ')', '"'] {
            assert!(closes_word(c), "{c:?}");
        }
    }

    #[test]
    fn reject_explains_unsafe_fixes() {
        assert_eq!(reject("teh", "the", true, false, known), None);
        assert_eq!(reject("alot", "a lot", true, true, known), None);
        assert_eq!(reject("alot", "a lot", true, false, known), Some("would split the word"));
        assert_eq!(reject("Every one", "Everyone", true, false, |_| true), Some("changes more than one word"));
        assert_eq!(reject("the the", "the", true, true, known), Some("changes more than one word"));
        assert_eq!(reject("teh", "", true, true, known), Some("would delete the word"));
        assert_eq!(
            reject("reeviews,", "reviews", true, true, |_| true),
            Some("would change the punctuation around the word")
        );
        assert_eq!(reject("(teh", "(the", true, false, known), None);
        assert_eq!(reject("erge", "edge", false, false, known), Some("start of the word not seen"));
        assert_eq!(reject("doesn", "does't", true, false, known), Some("result is not a known word"));
        assert_eq!(reject("ne", "NE", true, false, |_| true), Some("would turn a word into capitals"));
        assert_eq!(reject("i", "I", true, false, known), None);
        assert_eq!(reject("Teh", "The", true, false, known), None);
    }

    #[test]
    fn bold_adds_only_doubled_letter_spelling_fixes() {
        use Severity::*;
        assert!(eligible(&S0, "spell", "thhe", "the", &S0));
        assert!(!eligible(&S1, "sentence_capitalization", "this", "This", &S0));
        assert!(eligible(&S1, "sentence_capitalization", "this", "This", &S1));
        assert!(eligible(&S2, "spell", "Outllook", "Outlook", &S2));
        assert!(!eligible(&S2, "spell", "Outllook", "Outlook", &S1));
        assert!(!eligible(&S2, "spell", "pc", "pd", &S2));
        assert!(!eligible(&S2, "compound_nouns", "quick start", "quickstart", &S2));
        assert!(!eligible(&S3, "repeated_words", "the the", "the", &S2));
    }

    #[test]
    fn word_core_drops_surrounding_punctuation_only() {
        assert_eq!(word_core("(teh"), "teh");
        assert_eq!(word_core("reeviews,"), "reeviews");
        assert_eq!(word_core("don't"), "don't");
        assert_eq!(word_core("..."), "");
    }

    fn checker() -> &'static cc_correct::Checker {
        static CHECKER: std::sync::OnceLock<cc_correct::Checker> = std::sync::OnceLock::new();
        CHECKER.get_or_init(cc_correct::Checker::new)
    }

    /// What `on_word_boundary` would type after each word of `sentence` at `level`, as
    /// `(text so far, original, replacement)`.
    fn auto_fixes(sentence: &str, level: &Severity) -> Vec<(String, String, String)> {
        let dict = cc_correct::PersonalDictionary::default();
        let mut typed = String::new();
        let mut out = Vec::new();
        for word in sentence.split(' ') {
            if !typed.is_empty() {
                typed.push(' ');
            }
            typed.push_str(word);
            let n = typed.chars().count();
            for c in checker().check(&typed, &dict) {
                let at_caret = c.end == n && typed.ends_with(&c.original);
                if at_caret
                    && eligible(&c.severity, &c.rule, &c.original, &c.replacement, level)
                    && reject(&c.original, &c.replacement, true, false, |t| checker().is_word(t, &dict)).is_none()
                {
                    out.push((typed.clone(), c.original, c.replacement));
                }
            }
        }
        out
    }

    /// Sentences for which Harper offers to join, split or delete words.
    const JOIN_BAIT: &[&str] = &[
        "Every one of them came to the quick start meeting",
        "We should check out the new web site some time",
        "They had had enough and I know that that is true",
        "It is a good idea and also a cheap one",
        "The more friendly option is more better",
        "He should of known better alot of times",
        "This is a test of the the system",
        "Please make sure to double check the work",
        "The data base is on line now",
        "The kids played out side all day long",
        "Any one of these will do and some one who knows can help",
        "Some time ago some times I would go every where",
        "Every thing is fine with out a doubt",
        "Where as the old one failed there fore we left",
        "How ever you do it what ever happens is fine",
        "I need to up date the over load setting",
        "Our team is under way with the work",
        "It was a long while ago and we waited a while",
        "She is in deed right and in fact over joyed",
        "The book shelf and the note book are on the table",
        "I sent an e mail to my class mate yesterday",
        "We had a work shop on Monday and a lunch break",
    ];

    #[test]
    fn no_auto_fix_joins_splits_or_deletes_words() {
        for level in [Severity::S0, Severity::S1, Severity::S2] {
            for sentence in JOIN_BAIT {
                for (typed, original, replacement) in auto_fixes(sentence, &level) {
                    assert!(
                        original.split_whitespace().count() == 1 && replacement.split_whitespace().count() == 1,
                        "{level:?} after {typed:?}: {original:?} -> {replacement:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn typos_are_still_fixed_at_their_level() {
        let fixes = |s: &str, level: Severity| -> Vec<(String, String)> {
            auto_fixes(s, &level).into_iter().map(|(_, o, r)| (o, r)).collect()
        };
        let pair = |o: &str, r: &str| (o.to_string(), r.to_string());
        assert_eq!(fixes("I want thhe cat", Severity::S0), vec![pair("thhe", "the")]);
        assert_eq!(fixes("I said soo", Severity::S0), vec![pair("soo", "so")]);
        assert!(fixes("We use Outllook", Severity::S1).is_empty());
        assert_eq!(fixes("We use Outllook", Severity::S2), vec![pair("Outllook", "Outlook")]);
        assert!(fixes("My name is Dimitri", Severity::S2).is_empty());
    }

    #[test]
    fn same_tail_ignores_what_apps_rewrite() {
        assert!(same_tail("He said it doesn't work. ", "it doesn't work. "));
        assert!(same_tail("it doesn\u{2019}t\u{a0}work", "it doesn't work"));
        assert!(same_tail("New sentence", "new sentence"));
        assert!(same_tail("anything", ""));
        assert!(same_tail("the end", "the  end "));
        assert!(same_tail("line one\r\nline two", "line one\nline two"));
        assert!(!same_tail("it does't work ", "it doesn't work "));
        assert!(!same_tail("medge ", "merge "));
        assert!(!same_tail("previousthe ", "previous the "));
    }

    #[test]
    fn a_word_the_app_mended_is_no_failed_fix() {
        let is_word = |w: &str| {
            ["i", "receive", "the", "mail", "every", "day", "form", "from", "a", "lot"].contains(&word_core(w))
        };
        // The last fix is the text between the bars.
        let mended = |field: &str, shadow: &str| {
            let parts: Vec<&str> = shadow.split('|').collect();
            let start = parts[0].chars().count();
            mended(field, &parts.concat(), &(start..start + parts[1].chars().count()), is_word)
        };
        // Notepad mended "recieve", then the app fixed "teh".
        assert!(mended("I receive the mail every ", "I recieve |the| mail every "));
        assert!(mended("I receive the mail ev", "I recieve |the| mail ev"), "the next word is under way");
        assert!(mended("The mail, every day. ", "|the| mail, evrey day. "), "after the fix");
        assert!(mended("every mail a lot, every ", "evrey mail |a lot|, evrey "), "a fix of two words");
        assert!(mended("Every day I receive the ", "ery day I recieve |the| "), "the shadow begins inside a word");
        assert!(mended("\u{e9}t\u{e9} receive the mail ", "\u{e9}t\u{e9} recieve |the| mail "), "places count characters");
        // Nothing was mended.
        assert!(!mended("I receive the mail ", "I receive |the| mail "));
        assert!(!mended("anything", "||"));
        // The fix itself did not land, whatever happened beside it.
        assert!(!mended("I mail ", "I |mailx| "), "its last letter is lost, and what is left is a word");
        assert!(!mended("tthe receive ", "|the| recieve "), "a stray letter in front of it");
        assert!(!mended("I receive teh mail ", "I recieve |the| mail "));
        assert!(!mended("I receivethe mail ", "I recieve |the| mail "));
        assert!(!mended("I receive mail ", "I recieve |the| mail "));
        assert!(!mended("I receive the, mail ", "I recieve |the| mail "));
        // Letters beside it suffered.
        assert!(!mended("I receive the mial ", "I recieve |the| mail "));
        assert!(!mended("I receive the form ", "I recieve |the| from "), "from was typed right");
        assert!(!mended("the mail every ", "I recieve |the| mail every "));
        // The field has not caught up, or the last word is not finished.
        assert!(!mended("I receive the mail eve", "I recieve |the| mail every"));
        assert!(!mended("I receive the", "I recieve |the| "));
        assert!(!mended("I receive the ", "I recieve |the|  "));
        assert!(!mended("the mail every", "|the| mail evrey"));
        // Too far back to be compared.
        let after = "mail every day from the form a lot ";
        assert!(!mended(&format!("receive {after}the "), &format!("recieve {after}|the| ")));
    }

    #[test]
    fn field_text_keeps_lengths_and_drops_what_was_never_typed() {
        assert_eq!(field_text("a\u{FFFC}b\u{A0}c"), "a b c");
        assert_eq!(field_text("plain").chars().count(), 5);
    }

    #[test]
    fn compare_tells_a_lagging_field_from_a_changed_one() {
        let compare = |field, shadow| super::compare(field, shadow, false);
        let shadow = "the quick brown fox jumps over the lazy dog";
        assert_eq!(compare("Once more: the quick brown fox jumps over the lazy dog", shadow), Tail::Same);
        assert_eq!(compare("the quick brown fox jumps over the lazy d", shadow), Tail::Behind);
        assert_eq!(compare("the quick brown fox jumps over the lazydog", shadow), Tail::Different);
        assert_eq!(compare("something else entirely", shadow), Tail::Different);
        assert_eq!(compare("anything", ""), Tail::Same, "an empty shadow knows nothing");
        assert_eq!(compare("see you to", "see you tom"), Tail::Behind);
        assert_eq!(compare("I see you to", "see you tom"), Tail::Different, "the end alone is too short");
        assert_eq!(compare("see you", "see you tom"), Tail::Behind, "a space at the end does not count");
        assert_eq!(compare("", "ab"), Tail::Different, "as after a chat message was sent");
        assert_eq!(compare("the quick", "the quick "), Tail::SpacesDue);
        assert_eq!(compare("the quick  ", "the quick "), Tail::Same);
        assert_eq!(compare("the quick ", "the quick"), Tail::SpaceAdded);
        assert_eq!(compare("anything ", ""), Tail::Same);
        assert_eq!(compare("the qui", "the quick "), Tail::Behind);
    }

    #[test]
    fn all_of_a_text_is_compared_when_all_of_it_is_known() {
        for (field, shadow, all, end) in [
            ("abc", "abc", Tail::Same, Tail::Same),
            ("other abc", "abc", Tail::Different, Tail::Same),
            ("ab", "abc", Tail::Behind, Tail::Behind),
            ("Once more: the quick brown fox", "the quick brown fox j", Tail::Different, Tail::Behind),
            ("the quick brown fox", "the quick brown fox j", Tail::Behind, Tail::Behind),
            ("the quick", "the quick ", Tail::SpacesDue, Tail::SpacesDue),
        ] {
            assert_eq!(compare(field, shadow, true), all, "{field:?} for {shadow:?}");
            assert_eq!(compare(field, shadow, false), end, "{field:?} for {shadow:?}");
        }
    }

    #[test]
    fn ready_for_needs_the_whole_word_before_the_caret() {
        assert!(ready_for("I want teh ", "teh "));
        assert!(ready_for("I want teh", "teh "), "the space may still be on its way");
        assert!(ready_for("teh ", "teh "), "at the start of the field");
        assert!(ready_for("(Teh\u{a0}", "teh "));
        assert!(!ready_for("I want teh ", "tehh "), "the shadow counted a letter twice");
        assert!(!ready_for("I want xteh ", "teh "), "part of a longer word");
        assert!(!ready_for("I want teh t", "teh "), "a key got typed after the space");
        assert!(!ready_for("I want te", "teh "));
        assert!(!ready_for("anything", ""));
    }

    #[test]
    fn model_prefers_a_close_word_it_rates_far_higher() {
        let top = |pairs: &[(&str, f32)]| pairs.iter().map(|(t, lp)| (t.to_string(), *lp)).collect::<Vec<_>>();
        let words = |w: &str| ["month", "north", "week", "the", "ten", "calorie", "cal"].contains(&w);
        assert_eq!(
            model_prefers("morth", "north", &top(&[(" month", -0.7), (" week", -1.9)]), words).as_deref(),
            Some("month")
        );
        assert_eq!(model_prefers("teh", "the", &top(&[(" the", -0.2), (" ten", -3.0)]), words), None);
        assert_eq!(
            model_prefers("calory", "calorie", &top(&[(" cal", -0.5), (" month", -0.4)]), words),
            None,
            "a token the fix starts with counts for the fix, and month is too far from the typo"
        );
        assert_eq!(model_prefers("morth", "north", &top(&[(" mxrth", -0.1)]), words), None, "not a word");
        assert_eq!(
            model_prefers("morth", "north", &top(&[(" north", -1.0), (" month", -0.5)]), words),
            None,
            "not four times as likely"
        );
    }

    #[test]
    fn model_pick_takes_the_option_the_model_clearly_expects() {
        let top = |pairs: &[(&str, f32)]| pairs.iter().map(|(t, lp)| (t.to_string(), *lp)).collect::<Vec<_>>();
        let options = |words: &[(&str, f32)]| words.iter().map(|(w, c)| (w.to_string(), *c)).collect::<Vec<_>>();
        let morth = options(&[("north", 0.3), ("moth", 0.6), ("month", 0.9), ("worth", 1.4)]);
        let after_this = top(&[(" month", -1.2), (" week", -1.9), (" year", -2.0), (" north", -5.0), (" time", -6.0)]);
        assert_eq!(model_pick("morth", &morth, &after_this).as_deref(), Some("month"));
        // Neither option is expected: nothing below the list can be ruled out.
        let after_the = top(&[(" meeting", -1.4), (" next", -2.7), (" first", -2.8), (" time", -3.9)]);
        assert_eq!(model_pick("calory", &options(&[("calorie", 1.0)]), &after_the), None);
        // Close to another option once the typing cost counts.
        let close = top(&[(" month", -1.2), (" moth", -1.9), (" time", -6.0)]);
        assert_eq!(model_pick("morth", &morth, &close), None);
        // Likely, but the keys do not explain it well enough.
        let costly = top(&[(" worth", -1.5), (" time", -4.5)]);
        assert_eq!(model_pick("morth", &morth, &costly), None);
        // A token the typo starts with may be the start of the word as typed.
        let typed = top(&[(" document", -2.0), (" doc", -2.5), (" time", -6.0)]);
        assert_eq!(model_pick("documnet", &options(&[("document", 0.4)]), &typed), None);
        // Too unlikely on its own, and a token that continues the word before is not a word.
        assert_eq!(model_pick("morth", &morth, &top(&[(" month", -5.0), (" a", -9.0)])), None);
        assert_eq!(model_pick("morth", &morth, &top(&[("month", -0.5), (" a", -6.0)])), None);
        assert_eq!(model_pick("morth", &morth, &[]), None);
    }

    #[test]
    fn shape_hides_letters_and_digits_only() {
        assert_eq!(shape("Previous the 2nd, ok!\n\u{1f600}"), "Aaaaaaaa aaa 0aa. aa. .");
        assert_eq!(shape(&"x".repeat(40)).len(), TAIL);
    }

    #[test]
    fn breaker_trips_on_two_quick_undos_in_one_window() {
        let mut b = Breaker::default();
        let t0 = Instant::now();
        assert!(!b.undone(1, t0));
        assert!(!b.undone(2, t0), "another window");
        assert!(!b.undone(1, t0 + UNDO_WINDOW + Duration::from_secs(1)), "too far apart");
        assert!(b.undone(1, t0 + UNDO_WINDOW + Duration::from_secs(5)));
        let tripped = t0 + UNDO_WINDOW + Duration::from_secs(5);
        assert!(b.paused(1, tripped + Duration::from_secs(1)));
        assert!(!b.paused(2, tripped));
        assert!(!b.paused(1, tripped + PAUSE));
    }
}
