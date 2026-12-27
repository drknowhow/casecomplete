# Changelog

## Unreleased

- One grey word takes the place of the grey sentence. It is the rest of the word you are typing or the next one, and it is shown only when the language model is sure enough of it and at least three letters are left. Tab types it, and the next word follows if there is one. In running text by people, about four of five words offered were right
- Ctrl+Alt+Right asks for the rest of the sentence. Tab takes all of it and Ctrl+Tab one word, as before. The key goes to the program you are in where there is nothing to go on from: in terminals, in an empty field, right after a click until the field has been read again, while CaseComplete is paused and while no model runs
- Words come faster. The app asks the model once for each word, when the word before it ends, and looks up every further letter in that answer. Until now it waited for a pause of a tenth of a second and then had the model write a whole sentence
- Ctrl+Tab switches tabs again while a grey word is on show, and Shift+Tab always goes to the program you are in
- Esc puts words away until you begin the next one. While you delete, none is offered
- No grey text is drawn when there is other text behind the cursor on the same line
- The grey text moves along when a program moves its cursor late. Before, it could stand on top of the letter just typed
- Right before a suggestion goes in, the app also checks that the text before the cursor is still the one it was made for. If your last letter is not there yet, it waits up to 0.15 seconds for it, and then leaves the text alone
- Tab and Esc go to the program you are in as soon as your next key has made the grey text wrong, even if it has not left the screen yet. Holding one of them down after it was used for a suggestion does nothing more
- The check for passwords, card numbers and other long numbers now covers all text that the language model gets. For a fix, the sentence before the one you type could go to it unchecked. The model runs on your PC, so that text did not leave it
- The confidence setting now applies to words. It starts at 0.70, and a value set in 0.1.6 or earlier is not taken over, since it was measured over a sentence. At the right end of the slider no words are offered, and fixes go on
- Words and sentences are counted apart. The keys you press for a suggestion are deducted from the characters it saved, so a word you take saves one less than it has letters
- Shift+Enter pressed while a fix or a suggestion goes in stays Shift+Enter. It arrived as Enter, which sends the message in many chat apps
- Tab pressed while a fix is being undone is typed after the undo, and Ctrl no longer stops it. In Notepad either of them could stop it half way
- In the Notepad of Windows 11, a suggestion goes in whole and at once, and Ctrl+Z takes it back in one step. It went in key by key, and a letter could get lost when Notepad was busy for a moment. Fixes still go in key by key
- A fix or a suggestion that goes in letter by letter stops when the focus moves to another field that is a control of its own in the same window, such as a search box. The rest of it could end up there
- Fixes and suggestions also work in rich text fields of web pages that Chrome reports as a plain group. Nothing happened there before
- Fixes in a long text without a click or a caret key in between keep getting the language model's view. The text sent to it could grow until the model refused it, which was most likely in terminals

## 0.1.6 (2026-12-27)

- When Windows silently stops telling the app about your keys, which it does to a program that once answered too slowly, the app notices while you type, usually within about two seconds, and reconnects. If that fails, it tries again with longer pauses. Until now fixes and suggestions stayed off until a restart
- Ctrl+Alt+Z goes to the program you are in when there is no fix to undo, and also while CaseComplete is paused. On keyboard layouts where AltGr+Z types a letter, such as Polish, it types that letter
- A grey suggestion goes away when you turn the mouse wheel or when another program presses keys, instead of staying over other text. Text that a program puts into the field without key presses can still go unnoticed until your next key
- After another program has pressed keys in your field, the field is read again shortly afterwards, where its text can be read, not only after your next key
- Right before a fix, its undo or a suggestion goes in, the app checks that the field it was made for still has the focus. A web page can move the cursor to another field of the same window by itself
- Keys you type while a fix or a suggestion goes in stay in order with a click, a caret key, a shortcut or a Tab that follows at once, and go where you typed them. If another window comes to the front by itself in that moment, they are dropped instead of typed there
- A click, a shortcut or Shift that comes while a fix goes in no longer lands in the middle of it: unless the fix is very long, all of it goes in first. The rest of it, Backspaces included, could end up in the place you clicked
- A click or a shortcut right after Tab stops a long suggestion after the few words that are just going in, for the same reason. The same goes for a long replacement from your own list. In Notepad, and in apps where a fix was read back wrong, keys go in one by one. There a click or a shortcut still stops a fix or a suggestion at once, which can leave a word cut short
- Shift or Ctrl pressed while a suggestion goes in no longer turns the words after it into capitals or shortcuts
- If the app gets stuck before or after a fix while it holds your keys, they are typed after about a second, in order and once, as long as the same window is in front. If it gets stuck while a fix is going in, they wait for it
- Pressing Backspace twice at once after a fix undoes it and then deletes a character. The second press used to be lost
- Tab takes only the part of a suggestion that is on the screen, and is an ordinary Tab as long as nothing is
- Letters that another program uses to steer the pointer while Caps Lock is held are not taken for typed text, if that program holds a mutex named `Local\CapsLockPointerKeys`
- A suggestion counts as shown only once it is on the screen, and one you take while it is still being written now counts as taken. The time from key to suggestion is measured up to the moment it appears
- What became of suggestions is counted apart: taken, typed by you, taken and deleted again, ignored, and unknown. Of the suggestions, only words that you took and did not delete again within ten seconds count as characters saved. Suggestions from before this version keep the outcome they were given then
- The tray counts only fixes known to have stayed as kept
- The main loop is now tested as a whole, with simulated typing, windows and clock

## 0.1.5 (2026-12-26)

- The app starts when Windows itself has been running for less than a day. It used to quit without a word (#4)
- Suggestions no longer stop after a while. The language model's server blocked once its unread output had filled a pipe, and the app went on showing Ready
- A model server that ends or stops answering is started again, with longer pauses if it keeps failing. The tray and the dashboard say when suggestions are off, and why
- The model loads and downloads in the background: typos are fixed and the tray menu works meanwhile. A model that fails to load leaves the one before it running, and choosing a model again retries it
- The log no longer holds typed text at any level. The first start replaces an older log, which had words from fixes and suggestions in it
- The language model's server answers only this app. Before, a web page could also send it questions and see how long your last text was
- An accepted suggestion is typed instead of pasted, so the clipboard keeps what you copied, pictures and files included
- Your keys are held only while a fix goes in, no longer while the model thinks. If you type on before its answer, that fix is skipped
- A fix goes in as one piece, so a click, a shortcut or another window that comes to the front can no longer send part of it elsewhere. If one of them came first, the fix is left out
- When a program brings another window to the front, Backspace and Tab there no longer undo a fix or take a suggestion that belongs to the window before
- Notepad could lose letters while a fix or a suggestion went in. Its keys are now spaced out, and so are those of any app where a fix is read back wrong. A click during such a fix stops it, which can leave the word cut short
- A word that Notepad corrects itself no longer makes the next fix look like a failed one, which paused auto-fix for a minute
- Deleting a whole sentence no longer counts as undoing the fix in it, which paused auto-fix for a minute
- `wether` is left as you typed it, since it is a word
- A key typed at the very end of a fix could stay unseen until the next fix. It now always comes out at once
- No grey suggestions in terminals, whose text cannot be read back to check that a suggestion still fits. Typos are still fixed there
- Ctrl+Tab no longer ends the app when the next word is followed by a no-break space
- A second copy of the app says that one is running and quits
- The version is shown in the tray menu, the dashboard and the log

## 0.1.4 (2026-10-20)

- The language model is asked about each word as you start typing it, so a fix that needs its view rarely holds back your keys
- A misspelling with several possible fixes is fixed when the model clearly expects one of them in the sentence and the keyboard slip explains it; otherwise it is left as you typed it. These fixes are tracked as their own rule, `spell_context`, so undoing them demotes only them
- A doubled-key fix can take the spelling the model expects instead, when the model's answer is already in
- When the model is slow to answer (for example while another program keeps the GPU busy), fixes that need it are skipped rather than guessed

## 0.1.3 (2026-10-20)

- Auto-fix no longer joins or splits words. An edit across two words (`out side`, `every one`, `had had`) is never applied automatically, and a fix replaces one word with one word unless it comes from your autocorrect list
- A fix starts only when no key you typed is still on its way to the app and, in apps that expose their text, only after reading that the field ends with the word it replaces
- Spelling is auto-fixed only for doubled keys (`thhe`, `soo`) or a single slip that keeps the first letter in a word of four letters or more (`documnet`). Less certain guesses such as `calory` or `morth` are left as you typed them, and so are abbreviations and coined words (`xlsx`, `htmlr`)
- A guessed fix, one that is not doubled keys or on your autocorrect list, first asks the language model, and is skipped when the model expects another word or gives no answer within 300 ms
- Auto-fix works only where completions do: editable fields that are not passwords, in apps the privacy settings allow. It used to type into read-only pages, password fields and apps turned off in privacy settings, and could learn typos there
- The Bold level adds only doubled letters in capitalised words (`Outllook`); its other guesses were kept about a third of the time
- A fix you undid and never kept is not typed again, overwriting a fix within 3 s counts as undoing it, and rules demoted for too many undos stay demoted after a restart
- When more than 1 in 50 of an app's recent fixes land wrong, auto-fix turns off in that app and the dashboard says so
- Autocorrect entries are learned without the punctuation around the typo

## 0.1.2 (2026-10-15)

- Contractions survive: the apostrophe no longer ends a word, so `doesn't` is not cut down to `does't`
- Keys typed while a fix goes in come out in the order you typed them (`and` could come out as `dan`)
- Fixes keep their case when Caps Lock is on or Shift is still held from a `?`, `!` or `:`
- A typo of a common word is fixed instead of turned into a name or acronym: `fromm` becomes `from`, not `Fromm`, and `ne` is left alone instead of becoming `NE`
- Every fix is checked before it is typed: the result has to be a known word, and the start of the word has to have been seen, so a click or arrow key can no longer make a fix land on half a word
- Mouse clicks are noticed, so typing after a click no longer edits the wrong spot
- In apps that expose their text, each fix is read back once it lands. If it did not land as expected, or two fixes are undone in quick succession, auto-fix pauses in that window for a minute

## 0.1.1 (2026-10-15)

- A startup error is logged and shown in a message box instead of the app quitting without a word
- If the first-run download fails, the app stays in the tray with completions off and says why; corrections keep working
- Downloads trust the Windows certificate store and use the Windows proxy settings, so they work behind corporate TLS inspection

## 0.1.0 (2026-10-14)

First public build.

- Typo and grammar auto-fix at the word boundary (Harper plus a seeded autocorrect list), blue underline, undo with Left arrow or Backspace within 3 s, Ctrl+Alt+Z any time
- Sentence ghost text with confidence gate and token healing; Tab accepts and chains, Ctrl+Tab one word
- Learning: retyped words become autocorrect entries, double undo adds to the dictionary, rules demote after too many reverts
- Privacy gate for card numbers, SSNs, IBANs, long digit runs, labelled secrets; app and window-title denylist
- Models: Gemma 3 1B (default), SmolLM2 360M, Qwen2.5 1.5B; switch at runtime
- Tray flyout and insights dashboard (WebView2), event log, per-app stats, context panel
- Per-user MSI installer, start with Windows
