//! Measures the words the app would offer in running text: how many, how many are right, and
//! how many keys they would save a user who takes every right one, at once or after typing one
//! or two letters more.
//!
//! cargo run --release -p cc-app --example word_eval -- http://127.0.0.1:8090 <text files...>
//!
//! The server is a llama-server with the completion model loaded. A file holds messages with a
//! line `=====` between them; each counts as a field of its own. Text that a language model
//! wrote, or that was on the web when this one was made, comes out far too well: with Gemma 3
//! 1B at 0.70, such text gave 18 to 30% of keys saved, and fresh comments by people 17%.

#[allow(dead_code)]
#[path = "../src/word.rs"]
mod word;

use cc_correct::{Checker, PersonalDictionary};
use cc_engine::CompletionClient;

const NEXT_TOKENS: u32 = 100;
const LIMITS: [f32; 5] = [0.5, 0.6, 0.7, 0.8, 0.9];
/// Letters typed between the offer and the Tab.
const LATE: [usize; 3] = [0, 1, 2];

#[derive(Default)]
struct Tally {
    offers: usize,
    /// Those made before the first letter of the word.
    ahead: usize,
    right: usize,
    saved: [usize; LATE.len()],
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (server, files) = args.split_first().expect("usage: word_eval <server url> <text files...>");
    let (checker, dict) = (Checker::new(), PersonalDictionary::default());
    let client = CompletionClient::new(server);
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    for file in files {
        let text = std::fs::read_to_string(file)?.replace('\r', "");
        let (mut keys, mut words) = (0, 0);
        let mut tallies: [Tally; LIMITS.len()] = Default::default();
        let mut asked = Vec::new();
        for message in text.split("\n=====\n").map(str::trim) {
            keys += message.chars().count();
            let mut end = 0;
            for piece in message.split_inclusive(char::is_whitespace) {
                let start = end;
                end += piece.len();
                words += 1;
                let truth: &str = &piece[..piece.find(|c: char| !(c.is_alphanumeric() || c == '\'')).unwrap_or(piece.len())];
                let Some(before) = word::cut(&message[..start], false).map(|cut| cut.before) else { continue };
                if truth.is_empty() || before.trim().is_empty() {
                    continue;
                }
                let since = std::time::Instant::now();
                let top = rt.block_on(client.next_tokens(word::window(before, false), NEXT_TOKENS))?;
                asked.push(since.elapsed().as_secs_f32() * 1000.0);
                let letters: Vec<usize> = truth.char_indices().map(|(at, _)| at).collect();
                // What is offered with each letter, from the same answer.
                let offers: Vec<Option<word::Found>> = letters
                    .iter()
                    .map(|&at| {
                        let cut = word::cut(&message[..start + at], false)?;
                        word::find(&top, &cut, |w| checker.is_word(w, &dict)).filter(word::Found::is_worth_a_tab)
                    })
                    .collect();
                for (tally, limit) in tallies.iter_mut().zip(LIMITS) {
                    let mut shown: Option<String> = None;
                    let mut taken = [false; LATE.len()];
                    let mut right_since = None;
                    for (n, offer) in offers.iter().enumerate() {
                        let Some(offer) = offer.as_ref().filter(|o| o.confidence >= limit) else { continue };
                        let whole = format!("{}{}", &truth[..letters[n]], offer.rest).to_lowercase();
                        let right = whole == truth.to_lowercase();
                        if shown.as_ref() != Some(&whole) {
                            tally.offers += 1;
                            tally.ahead += usize::from(n == 0);
                            tally.right += usize::from(right);
                            shown = Some(whole);
                        }
                        if right {
                            right_since.get_or_insert(n);
                        }
                    }
                    // Once on show it stays while the user types along.
                    for (late, taken) in LATE.iter().zip(&mut taken) {
                        if let Some(at) = right_since.map(|n: usize| n + late) {
                            let left = letters.len().saturating_sub(at);
                            if left >= 2 && !*taken {
                                *taken = true;
                                tally.saved[*late] += left - 1;
                            }
                        }
                    }
                }
            }
        }
        asked.sort_by(f32::total_cmp);
        let ms = |part: usize| asked.get(asked.len() * part / 100).copied().unwrap_or_default();
        println!("{file}: {words} words, {keys} keys; one question {:.0} ms, p95 {:.0} ms", ms(50), ms(95));
        println!("  limit  offers per 100 words  before a letter  right  keys saved: at once, after 1 letter, after 2");
        for (t, limit) in tallies.iter().zip(LIMITS) {
            let part = |n: usize, of: usize| 100.0 * n as f32 / of.max(1) as f32;
            println!(
                "  {limit:.2}   {:19.1}  {:15.1}  {:4.1}%  {:22.1}% {:14.1}% {:7.1}%",
                part(t.offers, words),
                part(t.ahead, words),
                part(t.right, t.offers),
                part(t.saved[0], keys),
                part(t.saved[1], keys),
                part(t.saved[2], keys)
            );
        }
    }
    Ok(())
}
