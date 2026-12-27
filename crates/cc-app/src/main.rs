//! CaseComplete orchestrator. Wires hook -> context -> engine -> overlay -> inject.
#![windows_subsystem = "windows"]
//!
//! One orchestrator thread owns all state and receives every event on one channel:
//! keys from the hook thread, streamed tokens from the engine's thread, and a periodic tick.
//! The hook thread never does work; downloads, starts and requests of the language model
//! happen on the engine's thread (`cc_engine::Engine`); UIA calls happen only on the
//! orchestrator thread (which calls `cc_context::init_thread`).

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use std::collections::{HashMap, HashSet, VecDeque};

mod autostart;
mod desk;
mod fixgate;
mod fixwatch;
mod ghost;
mod logfile;
mod offer;
mod privacy;
#[cfg(test)]
mod scenes;
mod trace;
use desk::{Desk, How};
use fixwatch::FixWatch;
use offer::{Gone, Offer, Taken};
use privacy::Policy;
use trace::Trace;

use cc_ui::{ContextSnapshot, ModelInfo, UiCommand, UiServer, UiSettings, UiState};

use anyhow::Context;
use cc_correct::{AutocorrectList, Checker, PersonalDictionary, Severity};
use cc_engine::{Answer, Completion, Engine, Event, Status};
use cc_hook::{HookEvent, ShadowBuffer, SwallowState, Turn};
use cc_overlay::{GhostStyle, Overlay};
use cc_store::{Action, Landing, NewEvent, Outcome, Source, Store};
use cc_tray::{Tray, TrayEvent, TrayState};
use crossbeam_channel::{unbounded, Receiver, RecvTimeoutError};
use tokio_util::sync::CancellationToken;
use windows::core::{w, HSTRING};
use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS, HWND};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{
    MessageBoxW, MB_ICONERROR, MB_ICONINFORMATION, MB_ICONWARNING, MB_OK, MESSAGEBOX_STYLE,
};

const DEBOUNCE: Duration = Duration::from_millis(100);
const N_PREDICT: u32 = 24;
const CONTEXT_CHARS: usize = 800;
const REVERT_WINDOW_MS: u64 = 3000;
/// A fix nobody touched for this long counts as kept.
const KEPT_AFTER: Duration = Duration::from_secs(10);
const TUNE_EVERY: Duration = Duration::from_secs(6 * 3600);
const STATUS_EVERY: Duration = Duration::from_secs(60);
const STYLE_EVERY: Duration = Duration::from_secs(300);
const UNDERLINE_FADE_MS: u32 = 1500;
/// A fix that reads back wrong is read again this many times before it counts as failed:
/// Electron apps can take a while to update what UIA sees.
const FIX_CHECK_RETRIES: u8 = 2;
const FIX_RECHECK_AFTER: Duration = Duration::from_millis(200);
/// A capture whose last key has not arrived after this many turns of the main loop is given
/// up: 2 s at rest. Turns and not time, because each takes a waiting event first. After a
/// stall the key is still among those, and the next one would overtake it.
const CAPTURE_TURNS: u32 = 100;
/// How long a fix waits for the language model's view of the word, with the keys free. A fix
/// that needs that view and gets no answer in time, or before the next key, is not typed.
const MODEL_CHECK_TIMEOUT: Duration = Duration::from_millis(300);
/// Next-token candidates asked for in that check.
const MODEL_CHECK_TOKENS: u32 = 40;
/// Rule of a spelling fix the language model chose (`App::settle`), so that its undos are
/// counted, and it is demoted, apart from the typing model's fixes.
const CONTEXT_RULE: &str = "spell_context";
const DEFAULT_MODEL: &str = "gemma-3-1b-pt";
/// Terminals: UIA reports the whole screen buffer, not an edit field, so the shadow buffer
/// is the only context and editability is assumed.
const TERMINAL_EXES: &[&str] = &["windowsterminal.exe", "conhost.exe", "openconsole.exe", "wezterm-gui.exe", "alacritty.exe"];

/// Apps that lose and swap letters when keys come in one burst, as a gap between them avoids.
/// An app where a fix read back wrong joins them until the app ends (`App::bursts_fail`).
const BURSTS_FAIL_EXES: &[&str] = &["notepad.exe"];

enum Msg {
    /// A hook event and how many keys and clicks had reached the app with it.
    Key(u64, HookEvent),
    Engine(Event),
}

/// The last auto-applied correction, revertable while the hook's revert window is open.
struct Fix {
    original: String,
    replacement: String,
    boundary: char,
    event_id: i64,
}

/// A fix found at the end of a word, typed once it is known to be right.
struct Planned {
    c: cc_correct::Candidate,
    /// The rules could not settle the word: only the language model can.
    guess: bool,
    word: String,
    sentence: String,
    boundary: char,
    hwnd: isize,
    element: u64,
    since: Instant,
}

/// What the language model makes of a fix.
enum Verdict {
    Type(String),
    /// Its answer is still on the way.
    Wait,
    Leave(&'static str),
}

/// A fix to compare against the field once its keys have landed (UIA fields only).
#[derive(Clone, Copy)]
struct FixCheck {
    hwnd: isize,
    event_id: i64,
    due: Instant,
    give_up: Instant,
    /// Reads so far that disagreed with the shadow.
    tries: u8,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Settings {
    enabled: bool,
    auto_fix_level: String,
    #[serde(default = "default_model")]
    model: String,
    #[serde(default = "default_min_confidence")]
    min_confidence: f32,
}

fn default_min_confidence() -> f32 {
    0.12
}

fn default_model() -> String {
    DEFAULT_MODEL.into()
}

impl Default for Settings {
    fn default() -> Self {
        Settings { enabled: true, auto_fix_level: "S1".into(), model: default_model(), min_confidence: 0.12 }
    }
}

fn parse_level(s: &str) -> Option<Severity> {
    match s {
        "off" => None,
        "S0" => Some(Severity::S0),
        "S2" => Some(Severity::S2),
        _ => Some(Severity::S1),
    }
}

fn level_name(level: &Option<Severity>) -> String {
    match level {
        None => "off".into(),
        Some(Severity::S0) => "S0".into(),
        Some(Severity::S1) => "S1".into(),
        Some(_) => "S2".into(),
    }
}

struct App {
    checker: Checker,
    dict: PersonalDictionary,
    dict_path: PathBuf,
    auto: AutocorrectList,
    auto_path: PathBuf,
    /// The last word closed by a boundary and the shadow length right after it, used to
    /// notice when the user goes back and retypes that word differently.
    prev_boundary: Option<(String, usize)>,
    auto_level: Option<Severity>,
    last_fix: Option<Fix>,
    /// The fix that waits for the language model. Any key withdraws it.
    planned: Option<Planned>,
    fix_check: Option<FixCheck>,
    breaker: fixgate::Breaker,
    store: Store,
    desk: Rc<dyn Desk>,
    profile: PathBuf,
    root: PathBuf,
    policy: Policy,
    model_id: String,
    /// The model answers requests.
    engine_ready: bool,
    /// What the engine does or why it does not answer, for the status line.
    engine_line: String,
    /// The box that says suggestions are off was shown.
    engine_box_shown: bool,
    trace: Trace,
    denied_hwnd: isize,
    ui_state: Arc<UiState>,
    ui_cmds: Receiver<UiCommand>,
    /// Tail of the prompt sent for the current completion, for the context panel.
    last_prompt_tail: String,
    enabled: bool,
    paused_until: Option<Instant>,
    /// Rules the nightly tuning demoted to suggest-only.
    demoted: HashSet<String>,
    /// `(typed, fix)` pairs, lowercase, the user undid (`Store::undone_pairs`); never typed again.
    undone: HashSet<(String, String)>,
    /// The prompt for the text before the word being typed, the model's answer to it, and
    /// the token that withdraws the question: asked when the word started, so a fix at its
    /// end rarely waits.
    ahead: Option<(String, Answer, CancellationToken)>,
    /// The last auto fix, until its outcome is known.
    fix_watch: Option<FixWatch>,
    /// The suggestion on its way or on show.
    offer: Offer,
    /// Text taken from the last one, for as long as deleting it counts as undoing it.
    taken: Option<Taken>,
    completion_latency_ms: u32,
    /// Raw streamed text of the current completion, before healing strips the partial word.
    raw: String,
    /// The half-typed word the prompt was cut before; the completion must start with it.
    heal: String,
    /// The prompt was trimmed of trailing spaces the user already typed, so the completion
    /// must begin with whitespace and the ghost shows it without.
    need_space: bool,
    last_prompt_ms: f32,
    /// The dashboard shows what the model saw for this event; None while that suggestion is
    /// still on show.
    context_event: Option<i64>,
    context_open: bool,
    tok_count: u32,
    logprob_sum: f32,
    min_conf: f32,
    style_lines: Vec<String>,
    style_refreshed: Option<Instant>,
    last_tune: Option<Instant>,
    last_status: Option<Instant>,
    /// Keys the hook swallowed during an injection, each with its number and the window it was
    /// typed into, replayed once the channel has drained.
    replay: Vec<(char, u64, isize)>,
    replay_at: Option<Instant>,
    /// The number of the last captured character that came in; capture ends only when it is
    /// the hook's last one too.
    captured_seen: u64,
    /// Turns waited for a captured key that has not come in (`CAPTURE_TURNS`).
    capture_turns: u32,
    /// A click may have moved the caret: re-read the field once it has landed.
    resync_at: Option<Instant>,
    dont_touch: HashSet<String>,
    reverts: HashMap<String, u32>,
    shadow: ShadowBuffer,
    /// The count (`SwallowState::passed`) of keys and clicks the shadow has taken in. While
    /// the hook's count is higher, keys are still on their way to this thread.
    applied: u64,
    ghost: String,
    /// It is on the screen, at least in part, and Tab takes it.
    ghost_visible: bool,
    /// Ghosts on their way to the screen: their number, and how far into the suggestion they go.
    pictures: VecDeque<(u64, usize)>,
    /// Turns of the wheel handled, for `SwallowState::arm_tab`.
    wheels: u64,
    /// What the event being handled would hide the ghost for (`Trace`, `Gone`).
    hides: &'static str,
    /// What was typed along or accepted from the current completion, so that later tokens
    /// do not show it again.
    consumed: String,
    gen: u64,
    cancel: CancellationToken,
    pending: bool,
    last_key: Instant,
    req_started: Option<Instant>,
    first_token_logged: bool,
    swallow: Arc<SwallowState>,
    style: GhostStyle,
    last_exe: String,
    last_hwnd: isize,
    /// `FocusInfo::window` of the last field seen.
    last_window: isize,
    /// `FocusInfo::element` of the last field seen, 0 when unknown.
    last_element: u64,
    /// The window whose field last gave its text through UIA. Once a field has, a fix there
    /// is typed only after reading that the field ends with the word.
    text_hwnd: isize,
    /// How fixes landed per app (`Store::landing`), cached; refreshed with each check.
    landing: HashMap<String, Landing>,
    in_terminal: bool,
    /// Apps that need a gap between the keys sent to them (`BURSTS_FAIL_EXES`).
    bursts_fail: HashSet<String>,
}

impl App {
    fn new(
        desk: Rc<dyn Desk>,
        swallow: Arc<SwallowState>,
        settings: Settings,
        store: Store,
        root: &Path,
        ui_state: Arc<UiState>,
        ui_cmds: Receiver<UiCommand>,
    ) -> App {
        let profile = profile_dir(root);
        let auto_path = profile.join("autocorrect.txt");
        let dict_path = profile.join("dictionary.txt");
        let auto = AutocorrectList::load(&auto_path);
        if auto.file_is_stale() {
            if let Err(e) = auto.save(&auto_path) {
                log::warn!("autocorrect save failed: {e}");
            }
        }
        App {
            // Demotions and undone pairs from earlier sessions; tuning only reports new demotions.
            demoted: store.demoted_rules().unwrap_or_default().into_iter().collect(),
            undone: store.undone_pairs().unwrap_or_default().into_iter().collect(),
            store,
            last_key: desk.now(),
            desk,
            policy: Policy::load(&profile.join("privacy.toml")),
            profile,
            root: root.to_path_buf(),
            model_id: settings.model,
            engine_ready: false,
            engine_line: "Starting".into(),
            engine_box_shown: false,
            trace: Trace::from_env(),
            denied_hwnd: 0,
            ui_state,
            ui_cmds,
            last_prompt_tail: String::new(),
            enabled: settings.enabled,
            paused_until: None,
            ahead: None,
            fix_watch: None,
            offer: Offer::default(),
            taken: None,
            completion_latency_ms: 0,
            raw: String::new(),
            heal: String::new(),
            need_space: false,
            last_prompt_ms: 0.0,
            context_event: None,
            context_open: false,
            tok_count: 0,
            logprob_sum: 0.0,
            min_conf: settings.min_confidence,
            style_lines: Vec::new(),
            style_refreshed: None,
            last_tune: None,
            last_status: None,
            checker: Checker::new(),
            dict: PersonalDictionary::load(&dict_path),
            auto,
            auto_path,
            prev_boundary: None,
            dict_path,
            auto_level: parse_level(&settings.auto_fix_level),
            last_fix: None,
            planned: None,
            fix_check: None,
            breaker: fixgate::Breaker::default(),
            replay: Vec::new(),
            replay_at: None,
            captured_seen: 0,
            capture_turns: 0,
            resync_at: None,
            dont_touch: HashSet::new(),
            reverts: HashMap::new(),
            shadow: ShadowBuffer::new(),
            applied: 0,
            ghost: String::new(),
            ghost_visible: false,
            pictures: VecDeque::new(),
            wheels: 0,
            hides: "other",
            consumed: String::new(),
            gen: 0,
            cancel: CancellationToken::new(),
            pending: false,
            req_started: None,
            first_token_logged: false,
            swallow,
            style: GhostStyle::default(),
            last_exe: String::new(),
            last_hwnd: 0,
            last_window: 0,
            last_element: 0,
            text_hwnd: 0,
            landing: HashMap::new(),
            in_terminal: false,
            bursts_fail: BURSTS_FAIL_EXES.iter().map(|exe| exe.to_string()).collect(),
        }
    }

    fn since(&self, t: Instant) -> Duration {
        self.desk.now().saturating_duration_since(t)
    }

    fn active(&self) -> bool {
        self.enabled && self.paused_until.is_none_or(|t| self.desk.now() >= t)
    }

    fn settings_path(&self) -> PathBuf {
        self.profile.join("settings.json")
    }

    fn save_settings(&self) {
        let s = Settings {
            enabled: self.enabled,
            auto_fix_level: level_name(&self.auto_level),
            model: self.model_id.clone(),
            min_confidence: self.min_conf,
        };
        self.push_ui_settings();
        if let Ok(json) = serde_json::to_string_pretty(&s) {
            if let Err(e) = std::fs::write(self.settings_path(), json) {
                log::warn!("settings save failed: {e}");
            }
        }
    }

    fn outcome(&mut self, id: i64, outcome: Outcome) {
        if let Err(e) = self.store.set_outcome(id, outcome) {
            log::warn!("store outcome failed: {e:#}");
        }
        if Some(id) == self.context_event {
            if let Ok(mut c) = self.ui_state.last_context.lock() {
                if let Some(c) = c.as_mut() {
                    c.outcome = Some(outcome.as_str().into());
                }
            }
        }
    }

    /// The suggestion is over: counts it, if it was ever drawn, with what became of it.
    fn end_offer(&mut self) {
        let offer = std::mem::take(&mut self.offer);
        let in_context = std::mem::take(&mut self.context_open);
        let why = if matches!(self.hides, "key" | "esc") { Gone::PassedOver } else { Gone::Other };
        let Some(ended) = offer.end(why) else { return };
        self.trace.say("ended", &self.last_exe, ended.text.chars().count(), ended.outcome.as_str());
        let event = NewEvent {
            app_exe: self.last_exe.clone(),
            source: Source::LlmComplete,
            rule: "complete".into(),
            severity: "S4".into(),
            confidence: ended.confidence,
            context_before: None,
            original: String::new(),
            replacement: ended.text,
            action: Action::Suggested,
            latency_ms: ended.latency_ms,
        };
        match self.store.log(&event) {
            Ok(id) => {
                if in_context {
                    self.context_event = Some(id);
                }
                self.outcome(id, ended.outcome);
                if let Some((since, place)) = ended.taken {
                    self.taken = Some(Taken { event_id: id, since, place });
                }
            }
            Err(e) => log::warn!("store log failed: {e:#}"),
        }
    }

    /// The user deleted what was taken from the last suggestion. Later than `UNDO_WITHIN` that
    /// is ordinary editing, also when the rest of the suggestion was on show until now.
    fn take_undone(&mut self) {
        let now = self.desk.now();
        if let Some(taken) = self.taken.take().filter(|taken| !taken.settled(now)) {
            self.trace.say("ended", &self.last_exe, 0, Outcome::Reverted.as_str());
            self.outcome(taken.event_id, Outcome::Reverted);
        }
    }

    /// Mirrors the live settings into the web UI's shared state.
    fn push_ui_settings(&self) {
        let models = cc_engine::MODELS
            .iter()
            .map(|m| ModelInfo {
                id: m.id.to_string(),
                label: m.label.to_string(),
                origin: m.origin.to_string(),
                installed: cc_engine::model_installed(&self.root, m.id),
            })
            .collect();
        let paused_until_ms = self.paused_until.and_then(|t| {
            let left = t.checked_duration_since(self.desk.now())?;
            Some(unix_ms() + left.as_millis() as i64)
        });
        if let Ok(mut s) = self.ui_state.settings.lock() {
            let status_line = std::mem::take(&mut s.status_line);
            *s = UiSettings {
                enabled: self.enabled,
                paused_until_ms,
                auto_fix_level: level_name(&self.auto_level),
                model: self.model_id.clone(),
                min_confidence: self.min_conf,
                models,
                profile_dir: self.profile.display().to_string(),
                autostart: autostart::is_enabled(),
                status_line,
                engine: if self.engine_ready { String::new() } else { self.engine_line.clone() },
            };
        }
    }

    /// One line per block in the profile's privacy_log.jsonl; only the reason, never the text.
    fn log_privacy(&self, reason: &str) {
        use std::io::Write;
        let line = format!("{{\"ts\":{},\"reason\":{}}}\n", unix_ms(), serde_json::to_string(reason).unwrap_or_default());
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(self.profile.join("privacy_log.jsonl")) {
            let _ = f.write_all(line.as_bytes());
        }
    }

    fn record_context(&mut self, completion: &str, confidence: f32, privacy_block: Option<String>) {
        let snap = ContextSnapshot {
            ts_ms: unix_ms(),
            app_exe: self.last_exe.clone(),
            style_lines: self.style_lines.clone(),
            prompt_tail: self.last_prompt_tail.clone(),
            heal: self.heal.clone(),
            need_space: self.need_space,
            completion: completion.to_string(),
            confidence,
            tokens: self.tok_count,
            latency_ms: self.completion_latency_ms,
            prompt_ms: self.last_prompt_ms,
            outcome: None,
            privacy_block,
        };
        if let Ok(mut c) = self.ui_state.last_context.lock() {
            *c = Some(snap);
        }
    }

    fn on_ui_command(&mut self, cmd: UiCommand) {
        log::info!("ui: {}", logfile::kind(&cmd));
        self.withdraw_planned("a setting changed");
        match cmd {
            UiCommand::SetEnabled(b) => self.on_tray(TrayEvent::Enabled(b)),
            UiCommand::PauseMinutes(m) => self.on_tray(TrayEvent::PauseMinutes(m)),
            UiCommand::SetAutoFixLevel(s) => self.on_tray(TrayEvent::AutoFixLevel(s)),
            UiCommand::SetModel(id) => self.on_tray(TrayEvent::Model(id)),
            UiCommand::SetMinConfidence(c) => {
                self.min_conf = c.clamp(0.0, 1.0);
                self.save_settings();
            }
            UiCommand::AddDictionaryWord(w) => {
                self.dict.add(&w);
                let _ = self.dict.save(&self.dict_path);
            }
            UiCommand::RemoveDictionaryWord(w) => {
                self.dict = PersonalDictionary::load(&self.dict_path);
                let keep: Vec<String> = std::fs::read_to_string(&self.dict_path)
                    .unwrap_or_default()
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty() && !l.eq_ignore_ascii_case(&w))
                    .map(String::from)
                    .collect();
                let _ = std::fs::write(&self.dict_path, keep.join("\n") + "\n");
                self.dict = PersonalDictionary::load(&self.dict_path);
            }
            UiCommand::SetAutocorrect(typo, fix) => {
                self.auto.add(&typo, &fix);
                let _ = self.auto.save(&self.auto_path);
            }
            UiCommand::RemoveAutocorrect(typo) => {
                self.auto.remove(&typo);
                let _ = self.auto.save(&self.auto_path);
            }
            UiCommand::SetAutostart(b) => {
                if let Err(e) = autostart::set(b) {
                    log::warn!("autostart: {e:#}");
                }
                self.push_ui_settings();
            }
            UiCommand::OpenProfileFolder => self.on_tray(TrayEvent::OpenProfileFolder),
            UiCommand::OpenDashboard(page) => {
                self.desk.close_flyout();
                let view = if page.is_empty() { "dashboard".to_string() } else { format!("dashboard/{page}") };
                self.desk.open_dashboard(&view);
            }
            UiCommand::Quit => self.on_tray(TrayEvent::Quit),
        }
    }

    fn cancel_ghost(&mut self) {
        // First, so that no Tab is swallowed for a suggestion that is on its way out.
        self.swallow.disarm_tab();
        // Also one that is still on its way, and whose text the user has typed to the end.
        let on_show = self.on_show();
        // What was painted since the last look was on the screen too.
        self.note_painted();
        self.end_offer();
        if on_show {
            self.desk.hide_overlay();
        }
        if self.ghost_visible {
            self.trace.say("hidden", &self.last_exe, 0, self.hides);
        }
        self.ghost.clear();
        self.ghost_visible = false;
        self.pictures.clear();
        self.cancel.cancel();
        self.cancel = CancellationToken::new();
        // Tokens already on their way belong to the cancelled completion.
        self.gen += 1;
    }

    /// Takes the field's text as the shadow. Not while keys are on their way to this thread:
    /// the field already shows them, and their events would add them a second time.
    fn resync(&mut self) {
        self.cancel_ghost();
        self.pending = false;
        self.forget_text();
        if self.in_terminal {
            return;
        }
        if self.keys_in_flight() {
            self.resync_at = Some(self.desk.now() + Duration::from_millis(50));
            return;
        }
        if let Some(t) = self.desk.text_before_caret(CONTEXT_CHARS) {
            self.text_hwnd = self.last_hwnd;
            if self.keys_in_flight() {
                self.resync_at = Some(self.desk.now() + Duration::from_millis(50));
            } else {
                self.take_text(&fixgate::field_text(&t));
            }
        }
    }

    /// The shadow no longer describes the field. A fix not compared with the field by now can
    /// no longer be: the next shadow is read from the field itself.
    fn forget_text(&mut self) {
        self.shadow.reset_unknown();
        self.fix_check = None;
        self.taken = None;
        if let Some(w) = &mut self.fix_watch {
            w.lose_sight();
        }
    }

    /// The last fix can no longer be undone.
    fn withdraw_undo(&mut self) {
        self.swallow.withdraw_undo();
        self.last_fix = None;
    }

    /// Another window came to the front, or another field took the focus: the suggestion on
    /// show and the undo of the last fix belong to the one before.
    fn leave_field(&mut self) {
        self.withdraw_undo();
        self.hides = "window";
        self.cancel_ghost();
        self.hides = "other";
        if let Some(w) = &mut self.fix_watch {
            w.leave();
        }
    }

    /// Takes `field`, the text before the caret, as the shadow.
    fn take_text(&mut self, field: &str) {
        let old = self.shadow.text().chars().count();
        self.shadow.reset(field);
        let new = field.chars().count();
        if let Some(w) = &mut self.fix_watch {
            w.read_again(old, new, new < CONTEXT_CHARS);
        }
    }

    /// Forgets the shadow now and re-reads the field shortly, once the event that moved the
    /// caret has reached the app.
    fn resync_soon(&mut self) {
        self.cancel_ghost();
        self.forget_text();
        self.prev_boundary = None;
        self.resync_at = Some(self.desk.now() + Duration::from_millis(150));
    }

    /// Keys or clicks have reached the app whose events this thread has not handled yet.
    fn keys_in_flight(&self) -> bool {
        self.swallow.passed() > self.applied
    }

    /// Takes the field's text as the shadow when it ends with what the shadow says was typed.
    /// A field that only lags behind leaves the shadow alone; one that disagrees changed
    /// behind the shadow's back, so it is read again once things settle.
    fn adopt_field_text(&mut self) {
        let Some(field) = self.desk.text_before_caret(CONTEXT_CHARS) else { return };
        self.text_hwnd = self.last_hwnd;
        if self.keys_in_flight() {
            return;
        }
        let field = fixgate::field_text(&field);
        match fixgate::compare(&field, self.shadow.text()) {
            fixgate::Tail::Same => self.take_text(&field),
            fixgate::Tail::Behind => {}
            fixgate::Tail::Different => {
                log::debug!("field text differs from the shadow; reading it again");
                self.resync_soon();
            }
        }
    }

    fn field_allowed(&mut self) -> bool {
        match self.desk.focus_info() {
            Some(fi) => {
                if !self.active() {
                    return false;
                }
                if fi.hwnd != self.last_hwnd || fi.window != self.last_window {
                    log::info!("focus: {} editable={} password={}", fi.exe, fi.is_editable, fi.is_password);
                    // A different window means the shadow buffer describes the wrong field.
                    self.leave_field();
                    self.forget_text();
                    // Only now: the hook goes by the window for what `leave_field` turned off.
                    self.swallow.set_window(fi.window);
                    self.last_window = fi.window;
                    self.last_hwnd = fi.hwnd;
                    self.last_exe = fi.exe.clone();
                } else if fi.element != 0 && self.last_element != 0 && fi.element != self.last_element {
                    // Another input of the same window, such as the next field of a web form.
                    self.leave_field();
                    self.forget_text();
                }
                if fi.element != 0 {
                    self.last_element = fi.element;
                }
                self.in_terminal = TERMINAL_EXES.contains(&fi.exe.as_str());
                if let Some(why) = self.policy.denies(&fi.exe, &self.desk.window_title()) {
                    if self.denied_hwnd != fi.hwnd {
                        self.denied_hwnd = fi.hwnd;
                        log::info!("privacy: off here ({why})");
                        self.log_privacy(&why);
                    }
                    return false;
                }
                !fi.is_password && (fi.is_editable || self.in_terminal)
            }
            None => false,
        }
    }

    fn request_completion(&mut self) {
        self.pending = false;
        if self.keys_in_flight() {
            self.pending = true;
            return;
        }
        // No suggestions in a terminal: its text cannot be read back, so nothing could check
        // that one still fits.
        if !self.engine_ready || !self.field_allowed() || self.in_terminal {
            return;
        }
        self.adopt_field_text();
        let ctx = self.shadow.text().to_string();
        if ctx.trim().split_whitespace().count() < 2 {
            return;
        }
        if let Some(why) = privacy::sensitive(&ctx) {
            log::debug!("privacy: no completion ({why})");
            self.log_privacy(why);
            self.last_prompt_tail.clear();
            self.record_context("", 0.0, Some(why.to_string()));
            return;
        }
        self.cancel_ghost();
        // Token healing: cut the prompt before a half-typed word so the model completes a
        // whole word; the stream is then required to start with what was typed.
        let partial = self.shadow.current_word().to_string();
        let heal = if partial.chars().all(|c| c.is_alphanumeric() || c == '\'') && !partial.is_empty() {
            partial
        } else {
            String::new()
        };
        // A prompt that ends in a space makes small base models answer with digits (bench:
        // top-1 drops from 13% to ~1%), so the prompt always ends at a word and the
        // completion must supply the space itself.
        let cut = ctx[..ctx.len() - heal.len()].to_string();
        let trimmed = cut.trim_end_matches(' ');
        self.need_space = trimmed.len() < cut.len() && !trimmed.is_empty() && !trimmed.ends_with('\n');
        let ctx = trimmed.to_string();
        self.heal = heal;
        self.raw.clear();
        self.consumed.clear();
        self.tok_count = 0;
        self.logprob_sum = 0.0;
        // Recently accepted sentences in this app give the base model your voice.
        self.last_prompt_tail = ctx.chars().rev().take(200).collect::<Vec<_>>().into_iter().rev().collect();
        let ctx = self.prompt_for(ctx);
        self.gen += 1;
        self.offer.asked = Some(self.last_key);
        self.req_started = Some(self.desk.now());
        self.first_token_logged = false;
        self.desk.complete(self.gen, ctx, N_PREDICT, self.cancel.clone());
    }

    /// The model prompt for `ctx`: recently accepted sentences in this app give the base
    /// model your voice. The model's second opinion on a fix uses the same prompt, so it
    /// mostly reuses the completion's cached prefix.
    fn prompt_for(&self, ctx: String) -> String {
        if self.style_lines.is_empty() {
            ctx
        } else {
            format!("{}\n\n{}", self.style_lines.join("\n"), ctx)
        }
    }

    /// The model's answer to `prompt`: the one already asked for, or a new question. A
    /// new question withdraws the last one, so that on a busy engine questions about words
    /// already typed do not queue up in front of it.
    fn ask_model(&mut self, prompt: String) -> Answer {
        if let Some((asked, answer, cancel)) = &self.ahead {
            if *asked == prompt {
                return answer.clone();
            }
            cancel.cancel();
        }
        let answer: Answer = Arc::new(Mutex::new(None));
        let cancel = CancellationToken::new();
        self.desk.next_tokens(prompt.clone(), MODEL_CHECK_TOKENS, answer.clone(), cancel.clone());
        self.ahead = Some((prompt, answer.clone(), cancel));
        answer
    }

    /// A word was just started: ask the model now what may follow the text before it, so a
    /// fix at the word's end finds the answer there. Only where a completion could go.
    fn ask_ahead(&mut self) {
        if !self.engine_ready || self.auto_level.is_none() || !self.field_allowed() {
            return;
        }
        let text = self.shadow.text();
        let Some(last) = text.chars().last() else { return };
        let before = text[..text.len() - last.len_utf8()].trim_end_matches(' ');
        if before.trim().is_empty() || privacy::sensitive(before).is_some() {
            return;
        }
        let prompt = self.prompt_for(before.to_string());
        self.ask_model(prompt);
    }

    /// The model's answer about `ctx` if it is already in: one asked for when the word
    /// started. Never asks and never waits.
    fn model_top_now(&self, ctx: &str) -> Option<Vec<(String, f32)>> {
        let prompt = self.prompt_for(ctx.to_string());
        let (asked, answer, _) = self.ahead.as_ref()?;
        if *asked != prompt {
            return None;
        }
        let top = answer.lock().unwrap_or_else(|p| p.into_inner()).clone()?;
        top.ok()
    }

    /// The word to type for the spelling fix `c` once the language model has read `ctx`, the
    /// text up to the typo. The model may pick another of the typo's spellings than the typing
    /// model did (`fixgate::model_pick`); a `guess`, which the rules could not settle, needs
    /// that pick. Without one, a rules fix goes in unless the model clearly expects another
    /// word close to the typo (`fixgate::model_prefers`). With no engine, or no text before
    /// the typo to ask about, a rules fix goes in as it is. Never waits.
    fn settle(&mut self, ctx: &str, c: &cc_correct::Candidate, guess: bool) -> Verdict {
        if !self.engine_ready || ctx.trim().is_empty() {
            return if guess { Verdict::Leave("there is no model to ask") } else { Verdict::Type(c.replacement.clone()) };
        }
        let answer = self.ask_model(self.prompt_for(ctx.to_string()));
        let top = match answer.lock().unwrap_or_else(|p| p.into_inner()).clone() {
            None => return Verdict::Wait,
            Some(Err(_)) => return Verdict::Leave("the model gave no answer"),
            Some(Ok(top)) => top,
        };
        if !self.demoted.contains(CONTEXT_RULE) {
            let options = self.checker.typo_options(&c.original, &self.dict);
            if let Some(pick) = fixgate::model_pick(&c.original, &options, &top) {
                return Verdict::Type(pick);
            }
        }
        if guess {
            return Verdict::Leave("the model expects none of its spellings");
        }
        match fixgate::model_prefers(&c.original, &c.replacement, &top, |w| self.checker.is_word(w, &self.dict)) {
            Some(_) => Verdict::Leave("the model expects another word"),
            None => Verdict::Type(c.replacement.clone()),
        }
    }

    /// The ghost is on the screen or on its way there.
    fn on_show(&self) -> bool {
        self.ghost_visible || !self.pictures.is_empty()
    }

    /// Draws the ghost at the caret; `look_at_pictures` tells when it is on the screen. False
    /// when there is no telling where the caret is, or the focus went to another field.
    fn show_ghost(&mut self) -> bool {
        if !self.same_field() {
            log::debug!("the focus is in another field; the ghost is not drawn");
            return false;
        }
        let Some(rect) = self.desk.caret_rect() else {
            log::debug!("no caret rect; the ghost cannot be drawn");
            return false;
        };
        if let Some((family, px)) = self.desk.font_at_caret() {
            self.style.font_family = family;
            self.style.font_px = px;
        } else {
            self.style.font_px = (rect.h as f32 * 0.8).clamp(11.0, 40.0);
        }
        let number = self.desk.show_ghost(&self.ghost, rect.x + rect.w, rect.y, &self.style);
        // The ghost is what is left of the suggestion, so both end at the same place.
        self.pictures.push_back((number, self.offer.text.chars().count()));
        true
    }

    /// Notes which ghosts have reached the screen since the last look. Returns the number of the
    /// newest one.
    fn note_painted(&mut self) -> Option<u64> {
        if self.pictures.is_empty() {
            return None;
        }
        let painted = self.desk.painted();
        let mut newest = None;
        while let Some((number, end)) = self.pictures.pop_front_if(|(n, _)| *n <= painted.shown) {
            // One that was replaced before its turn was never there.
            if number == painted.shown {
                self.offer.seen(number, end, painted.at.unwrap_or_else(|| self.desk.now()));
                self.trace.say("shown", &self.last_exe, self.ghost.chars().count(), "");
                self.ghost_visible = true;
                newest = Some(number);
            }
        }
        newest
    }

    /// Lets Tab take the ghost once it is on the screen, and only as far as it is to be seen.
    fn look_at_pictures(&mut self) {
        if let Some(number) = self.note_painted() {
            self.swallow.arm_tab(number, self.applied, self.wheels);
        }
        let failed = self.desk.painted().failed;
        if self.pictures.front().is_some_and(|(number, _)| *number <= failed) {
            // The one before it is gone from the screen too.
            self.cancel_ghost();
        }
    }

    /// Tells, while keys go in, whether the caret can still be where it was after the last event
    /// handled: no key or click has reached an app since, the same window is in front, and no
    /// Alt or Win is held. Clicks and shortcuts go through while text keys are held.
    /// The answer holds for as long as the turn it returns lasts.
    fn steady<'s>(&self, swallow: &'s SwallowState) -> impl Fn() -> Option<Turn<'s>> + 's {
        let (desk, applied, window) = (self.desk.clone(), self.applied, self.last_window);
        move || {
            let turn = swallow.turn();
            swallow.keep_hold();
            (swallow.passed() == applied && desk.foreground() == window && !desk.alt_or_win_held()).then_some(turn)
        }
    }

    /// Whether the focus is still in the field that was last seen, and that field may still be
    /// typed in. A page can move it to another one by itself, without a key, a click or a new
    /// window. A field that no longer says which it is does not count as the same.
    fn same_field(&self) -> bool {
        // A field with no id of its own is told apart from others by a window of its own.
        let known = |f: &cc_context::FocusInfo| f.element != 0 || f.hwnd != f.window;
        self.desk.focus_info().is_some_and(|f| {
            f.window == self.last_window
                && f.hwnd == self.last_hwnd
                && (self.in_terminal || (f.is_editable && !f.is_password && f.element == self.last_element && known(&f)))
        })
    }

    /// The gap between keys typed into this app.
    fn key_gap(&self) -> Duration {
        if self.bursts_fail.contains(&self.last_exe) { Duration::from_millis(fix_key_gap_ms()) } else { Duration::ZERO }
    }

    /// Types the ghost, or its next word unless `whole`. False when there is none. `picture` is
    /// the one that was on the screen when the user pressed the key.
    fn accept(&mut self, whole: bool, picture: u64) -> bool {
        // Only what the user saw: the model may have written on since.
        let seen: usize = self.ghost.chars().take(self.offer.in_view(picture)).map(char::len_utf8).sum();
        if seen == 0 {
            return false;
        }
        // Hide first so the hook stops swallowing Tab/Esc while the text goes in.
        self.desk.hide_overlay();
        self.ghost_visible = false;
        self.pictures.clear();
        self.swallow.disarm_tab();
        // A key that reached the app after the Tab, or another window in front, would put the
        // text in the wrong place.
        let swallow = self.swallow.clone();
        let steady = self.steady(&swallow);
        if steady().is_none() || !swallow.begin_capture(self.applied) {
            log::debug!("completion not inserted: typed ahead of it");
            self.trace.say("hidden", &self.last_exe, 0, self.hides);
            self.hides = "other";
            self.cancel_ghost();
            self.pending = true;
            return true;
        }
        if !self.same_field() {
            log::info!("completion not inserted: the focus moved to another field");
            self.trace.say("hidden", &self.last_exe, 0, "field");
            self.end_capture();
            self.leave_field();
            self.resync_soon();
            return true;
        }
        let end = if whole { seen } else { ghost::next_word(&self.ghost[..seen]) };
        let rest = self.ghost.split_off(end);
        let text = std::mem::replace(&mut self.ghost, rest);
        log::debug!("inject {} characters", text.chars().count());
        let how = accept_mode();
        let gap = if matches!(how, How::Keys) { self.key_gap() } else { Duration::ZERO };
        let result = self.desk.type_text(&text, how, gap, &steady);
        self.end_capture();
        if !matches!(result, Ok(true)) {
            match result {
                Err(e) => log::warn!("inject failed: {e:#}"),
                _ => log::info!("completion stopped half way: the caret may have moved"),
            }
            self.hides = "other";
            self.resync_soon();
            return true;
        }
        for c in text.chars() {
            self.shadow.push(c);
        }
        self.offer.take(&text, self.shadow.text().chars().count(), self.desk.now());
        self.trace.say("taken", &self.last_exe, text.chars().count(), "");
        let more = !self.ghost.is_empty();
        if more {
            self.consumed.push_str(&text);
            if !self.show_ghost() {
                self.cancel_ghost();
            }
        } else {
            self.cancel_ghost();
            // Tab-Tab chaining: ask for the next sentence once the injected keys have been
            // consumed. UIA calls into the target while it is still processing injected
            // VK_PACKET events garble the text, so hold off for a while first.
            self.last_key = self.desk.now() + inject_settle(text.chars().count());
            self.pending = true;
        }
        true
    }

    /// Runs after the word before `boundary` is closed. Auto-applies one candidate that the
    /// auto-fix level allows (`fixgate::eligible`) and that replaces exactly that word;
    /// anything else is left alone. Never runs after Enter, because in chat fields the text
    /// has already been sent.
    fn on_word_boundary(&mut self, boundary: char) {
        let Some(level) = self.auto_level.clone() else { return };
        if self.breaker.paused(self.last_hwnd, self.desk.now()) || self.landing_too_low() {
            return;
        }
        let (hwnd, element) = (self.last_hwnd, self.last_element);
        let text = self.shadow.text();
        let body = &text[..text.len() - boundary.len_utf8()];
        let body_len = body.len();
        let start = body.rfind(|c| matches!(c, '.' | '!' | '?' | '\n')).map_or(0, |i| i + 1);
        let sentence = body[start..].trim_start().to_string();
        let word = sentence.rsplit(char::is_whitespace).next().unwrap_or("").to_string();
        if let Some(why) = privacy::sensitive(&sentence) {
            self.log_privacy(why);
            self.prev_boundary = None;
            return;
        }
        self.learn_self_correction(&word);
        if word.is_empty() || self.dont_touch.contains(&word) || cc_correct::is_code_like(&word) {
            self.prev_boundary = Some((word, self.shadow.text().chars().count()));
            return;
        }
        let t0 = self.desk.now();
        let n_chars = sentence.chars().count();
        // The autocorrect list holds bare words: `(teh` looks up `teh`. A word with
        // punctuation after it was already looked up when that punctuation was typed.
        let core = word.trim_start_matches(|c: char| !c.is_alphanumeric());
        let listed = if core.ends_with(char::is_alphanumeric) { self.auto.lookup(core) } else { None };
        // A misspelling the rules leave open (S2) is a guess: the language model may choose
        // one of its spellings (`settle`).
        let mut guess = false;
        let candidate = match listed {
            Some(fix) => Some(cc_correct::Candidate {
                start: n_chars - core.chars().count(),
                end: n_chars,
                original: core.to_string(),
                replacement: fix,
                rule: "autocorrect".into(),
                severity: Severity::S0,
                confidence: 1.0,
            }),
            None => {
                let mut found = self.checker.check(&sentence, &self.dict);
                let at_end = |c: &cc_correct::Candidate| c.end == n_chars && sentence.ends_with(&c.original);
                let ruled = found.iter().position(|c| {
                    at_end(c)
                        && fixgate::eligible(&c.severity, &c.rule, &c.original, &c.replacement, &level)
                        && !self.demoted.contains(&c.rule)
                });
                let open = || {
                    found.iter().position(|c| {
                        at_end(c)
                            && c.rule == "spell"
                            && c.severity == Severity::S2
                            && self.engine_ready
                            && !self.demoted.contains(CONTEXT_RULE)
                            && !self.checker.typo_options(&c.original, &self.dict).is_empty()
                    })
                };
                let at = ruled.or_else(|| open().inspect(|_| guess = true));
                at.map(|i| found.swap_remove(i))
            }
        };
        let Some(c) = candidate else {
            self.prev_boundary = Some((word, self.shadow.text().chars().count()));
            return;
        };
        if !guess && self.was_undone(&c.original, &c.replacement) {
            self.leave(&c, word, "undone before");
            return;
        }
        // The fix deletes `original` back from the caret. Unless the shadow saw what precedes
        // it, that may be the tail of a longer word, and the result would be a mangled word.
        let whole_word = body_len > c.original.len() || self.shadow.anchored();
        let listed = c.rule == "autocorrect";
        let taught = listed && self.auto.is_user_entry(&c.original);
        let is_word = |token: &str| taught || self.checker.is_word(token, &self.dict);
        if let Some(why) = fixgate::reject(&c.original, &c.replacement, whole_word, listed, is_word) {
            self.leave(&c, word, why);
            return;
        }
        self.try_fix(Planned { c, guess, word, sentence, boundary, hwnd, element, since: t0 });
    }

    fn was_undone(&self, original: &str, replacement: &str) -> bool {
        self.undone.contains(&(original.to_lowercase(), replacement.to_lowercase()))
    }

    /// Leaves `word` as typed. Retyped, it may still teach a correction.
    fn leave(&mut self, c: &cc_correct::Candidate, word: String, why: &str) {
        self.dropped(&c.rule, why);
        self.prev_boundary = Some((word, self.shadow.text().chars().count()));
    }

    fn dropped(&mut self, rule: &str, why: &str) {
        log::info!("fix [{rule}] not applied: {why}");
        self.trace.say("dropped", &self.last_exe, 0, why);
    }

    /// Something happened before the model answered about the planned fix.
    fn withdraw_planned(&mut self, why: &str) {
        if let Some(p) = self.planned.take() {
            self.leave(&p.c, p.word, why);
        }
    }

    /// The model has answered about the planned fix, or takes too long.
    fn planned_is_due(&self) -> bool {
        self.planned.as_ref().is_some_and(|p| {
            let answered = self.ahead.as_ref().is_some_and(|(_, a, _)| a.lock().unwrap_or_else(|p| p.into_inner()).is_some());
            answered || self.since(p.since) >= MODEL_CHECK_TIMEOUT
        })
    }

    /// Types a fix, or puts it by while the language model has not answered yet. The user's
    /// keys are held only while the fix goes in (`replace_tail`), never for the model.
    fn try_fix(&mut self, p: Planned) {
        let Planned { mut c, guess, word, sentence, boundary, hwnd, element, since } = p;
        // A fix goes only where a completion may: an editable field, not a password, in an app
        // the privacy settings allow. The focus is read again: the last read may be from
        // before a click or a window switch, and then the shadow describes another field.
        let allowed = self.field_allowed();
        if !allowed || self.last_hwnd != hwnd || (element != 0 && self.last_element != element) {
            self.dropped(&c.rule, if allowed { "the focus moved" } else { "the focus is not a field it may type in" });
            self.prev_boundary = None;
            return;
        }
        // Reading the focus or the field forgets the shadow when something else changed them.
        let text = self.shadow.text();
        let Some(ctx) = text.strip_suffix(boundary).and_then(|t| t.strip_suffix(c.original.as_str())) else {
            self.dropped(&c.rule, "the field changed");
            self.prev_boundary = None;
            return;
        };
        let ctx = ctx.trim_end_matches(' ').to_string();
        self.prev_boundary = None;
        self.cancel_ghost();
        // A spelling the typing model guessed, other than doubled keys, gets the language
        // model's view of the word first.
        let guessed = c.rule == "spell" && c.severity == Severity::S0 && !cc_correct::is_doubled_letter_typo(&c.original, &c.replacement);
        if guess || guessed {
            let verdict = self.settle(&ctx, &c, guess);
            let late = self.since(since) >= MODEL_CHECK_TIMEOUT;
            match verdict {
                Verdict::Type(fix) if !late => {
                    if guess || fix != c.replacement {
                        c.rule = CONTEXT_RULE.into();
                    }
                    c.replacement = fix;
                }
                Verdict::Wait if !late => {
                    self.planned = Some(Planned { c, guess, word, sentence, boundary, hwnd, element, since });
                    return;
                }
                Verdict::Leave(why) => {
                    self.leave(&c, word, why);
                    return;
                }
                Verdict::Type(_) | Verdict::Wait => {
                    self.leave(&c, word, "the model gave no answer in time");
                    return;
                }
            }
            if self.was_undone(&c.original, &c.replacement) {
                self.leave(&c, word, "undone before");
                return;
            }
        }
        // Doubled keys are fixed without waiting for the model, but when its view of the
        // word is already in, it may pick another spelling (`madd` after `It` is `made`).
        if !guess && !guessed && c.rule == "spell" && !self.demoted.contains(CONTEXT_RULE) {
            let pick = self.model_top_now(&ctx).and_then(|top| {
                fixgate::model_pick(&c.original, &self.checker.typo_options(&c.original, &self.dict), &top)
            });
            if let Some(pick) = pick.filter(|p| *p != c.replacement) {
                if self.was_undone(&c.original, &pick) {
                    self.leave(&c, word, "undone before");
                    return;
                }
                c.rule = CONTEXT_RULE.into();
                c.replacement = pick;
            }
        }
        let check_ms = self.since(since).as_millis() as u32;
        log::info!("fix [{} {:?} {:.2}] checked in {check_ms} ms", c.rule, c.severity, c.confidence);
        let caret = self.desk.caret_rect();
        let mut typed = c.replacement.clone();
        typed.push(boundary);
        let mut delete = c.original.clone();
        delete.push(boundary);
        let captured_before = self.swallow.captured();
        if !self.replace_tail(&delete, &typed) {
            return;
        }
        self.trace.say("fixed", &self.last_exe, c.replacement.chars().count(), &c.rule);
        let event_id = self
            .store
            .log(&NewEvent {
                app_exe: self.last_exe.clone(),
                source: if c.rule == "autocorrect" { Source::Autocorrect } else { Source::Harper },
                rule: c.rule.clone(),
                severity: format!("{:?}", c.severity),
                confidence: c.confidence,
                context_before: self
                    .policy
                    .store_context
                    .then(|| sentence.chars().rev().take(200).collect::<Vec<_>>().into_iter().rev().collect()),
                original: c.original.clone(),
                replacement: c.replacement.clone(),
                action: Action::Auto,
                latency_ms: check_ms,
            })
            .unwrap_or_else(|e| {
                log::warn!("store log failed: {e:#}");
                0
            });
        if !self.in_terminal {
            let now = self.desk.now();
            let due = now + inject_settle(delete.chars().count() + typed.chars().count());
            let give_up = now + Duration::from_secs(3);
            self.fix_check = Some(FixCheck { hwnd: self.last_hwnd, event_id, due, give_up, tries: 0 });
        }
        if let Some(r) = caret {
            let w = (typed.chars().count() as f32 * self.style.font_px * 0.55) as i32;
            self.desk.show_underline(cc_context::Rect { x: r.x - w, y: r.y, w, h: r.h }, UNDERLINE_FADE_MS);
        }
        let len = self.shadow.text().chars().count();
        let end = len.saturating_sub(1);
        let word = end.saturating_sub(c.replacement.chars().count())..end;
        let watch = FixWatch::new(event_id, self.desk.now(), word, self.shadow.anchored() && len < CONTEXT_CHARS);
        if let Some(before) = self.fix_watch.replace(watch) {
            self.outcome(before.event_id, Outcome::Kept);
        }
        // Keys typed while the fix went in come after it, so Backspace then is a Backspace.
        if self.swallow.captured() == captured_before {
            self.swallow.offer_undo(self.desk.hook_ms() + REVERT_WINDOW_MS);
            self.last_fix = Some(Fix { original: c.original, replacement: c.replacement, boundary, event_id });
        }
    }

    /// If the user went back over the previous word and retyped it as a near variant, the
    /// pair becomes an autocorrect entry: that is how the list learns your own typos.
    fn learn_self_correction(&mut self, word: &str) {
        let Some((prev, prev_len)) = self.prev_boundary.take() else { return };
        // Punctuation typed around a word is not part of the typo.
        let (prev, word) = (fixgate::word_core(&prev), fixgate::word_core(word));
        let now_len = self.shadow.text().chars().count();
        if now_len > prev_len || prev == word || prev.chars().count() < 3 || word.chars().count() < 2 {
            return;
        }
        if cc_correct::is_code_like(prev) || cc_correct::is_code_like(word) || !self.checker.is_word(word, &self.dict) {
            return;
        }
        if cc_correct::edit_distance(&prev.to_lowercase(), &word.to_lowercase()) > 2 {
            return;
        }
        let prev_is_unknown = self.checker.check(prev, &self.dict).iter().any(|c| c.rule == "spell");
        // Nothing is learned from a field it may not type in, such as a password.
        if !prev_is_unknown || !self.field_allowed() {
            return;
        }
        self.auto.add(prev, word);
        if let Err(e) = self.auto.save(&self.auto_path) {
            log::warn!("autocorrect save failed: {e}");
        }
        log::info!("learned a correction");
    }

    /// Deletes `delete` from before the caret and types `typed`, keeping the shadow in step.
    fn replace_tail(&mut self, delete: &str, typed: &str) -> bool {
        let del = delete.chars().count();
        let passed = self.applied;
        let swallow = self.swallow.clone();
        let steady = self.steady(&swallow);
        // Ctrl, Alt or Win held would turn Backspace into delete-word or a shortcut. Ctrl+Alt+Z
        // (revert) is usually still being released here, so give the modifiers a moment.
        let wait_until = self.desk.now() + Duration::from_millis(500);
        while self.desk.shortcut_modifier_held() && self.swallow.passed() == passed && self.desk.now() < wait_until {
            self.swallow.keep_hold();
            self.desk.sleep(Duration::from_millis(10));
        }
        // Hold the user's keys while the edit goes in. A key or click that already reached the
        // app after the one being handled means the field no longer ends where the shadow does.
        if !self.swallow.begin_capture(passed) {
            self.dropped("edit", "typed ahead of it");
            return false;
        }
        // Let the boundary key that triggered us settle in the target before deleting behind it.
        self.desk.sleep(Duration::from_millis(fix_pre_delay_ms()));
        if self.desk.shortcut_modifier_held() || steady().is_none() {
            self.dropped("edit", "a shortcut key is held or the caret may have moved");
            self.end_capture();
            return false;
        }
        if !self.in_terminal && !self.field_ends_with(delete) {
            self.dropped("edit", "the field does not end with the word");
            self.end_capture();
            return false;
        }
        // Last, since reading the text can take a while. While a slow edit goes in key by key,
        // only the window is watched: apps that need one must not be asked meanwhile.
        if !self.same_field() {
            self.dropped("edit", "the focus moved to another field");
            self.end_capture();
            self.resync_soon();
            return false;
        }
        let result = self.type_edit(del, typed, &steady);
        self.end_capture();
        match result {
            Ok(None) => {}
            Ok(Some(0)) => {
                self.dropped("edit", "the caret may have moved");
                self.resync_soon();
                return false;
            }
            // Going on would edit another place.
            Ok(Some(deleted)) => {
                log::warn!("edit stopped half way, after {deleted} of {del} Backspaces: the caret may have moved");
                self.trace.say("dropped", &self.last_exe, deleted, "stopped half way");
                self.resync_soon();
                return false;
            }
            Err(e) => {
                log::warn!("correction inject failed: {e:#}");
                self.resync();
                return false;
            }
        }
        for _ in 0..del {
            self.shadow.backspace();
        }
        for ch in typed.chars() {
            self.shadow.push(ch);
        }
        self.last_key = self.desk.now() + inject_settle(del + typed.chars().count());
        self.pending = true;
        true
    }

    /// Presses Backspace `del` times and types `typed`, for as long as `steady` says so.
    /// Some(n) when it was stopped after n Backspaces, 0 being before anything changed.
    fn type_edit<'t>(&self, del: usize, typed: &str, steady: desk::GoOn<'_, 't>) -> anyhow::Result<Option<usize>> {
        let mode = fix_inject_mode();
        if mode == "keys" && self.key_gap().is_zero() {
            // In one piece, so nothing can come between.
            return Ok(if self.desk.retype(del, typed, steady)? { None } else { Some(0) });
        }
        let gap = Duration::from_millis(fix_key_gap_ms());
        let deleted = self.desk.backspace(del, if mode == "fast" { Duration::ZERO } else { gap }, steady)?;
        if deleted < del || steady().is_none() {
            return Ok(Some(deleted));
        }
        let done = match mode.as_str() {
            "fast" => self.desk.type_text(typed, How::Unicode, Duration::ZERO, steady),
            "paste" => self.desk.type_text(typed, How::Paste, Duration::ZERO, steady),
            "slow" => self.desk.type_text(typed, How::Unicode, gap, steady),
            _ => self.desk.type_text(typed, How::Keys, gap, steady),
        }?;
        Ok((!done).then_some(deleted))
    }

    /// Whether the text before the caret ends with `delete` (`fixgate::ready_for`). A field
    /// that has never given its text through UIA has only the shadow to go by.
    fn field_ends_with(&mut self, delete: &str) -> bool {
        match self.desk.text_before_caret(CONTEXT_CHARS) {
            Some(field) => {
                self.text_hwnd = self.last_hwnd;
                fixgate::ready_for(&field, delete)
            }
            None => self.text_hwnd != self.last_hwnd,
        }
    }

    /// Captured keys are replayed on a later tick, once the hook thread has delivered them.
    /// Capture stays on until then, so a key typed meanwhile cannot overtake them.
    fn end_capture(&mut self) {
        self.replay_at = Some(self.desk.now() + Duration::from_millis(30));
    }

    /// Ends the capture once every captured key has arrived and been replayed. Runs right
    /// after `flush_replay`.
    fn release_capture(&mut self) {
        if !self.swallow.end_capture(self.captured_seen) {
            self.capture_turns += 1;
            if self.capture_turns < CAPTURE_TURNS {
                self.swallow.keep_hold();
                self.replay_at = Some(self.desk.now() + Duration::from_millis(5));
                return;
            }
            log::warn!("capture given up with captured keys still missing");
            self.captured_seen = self.swallow.give_up_capture();
        }
        self.capture_turns = 0;
    }

    /// A fix was undone. Twice in quick succession in one window means the shadow buffer and
    /// the field disagree: auto-fix pauses there instead of compounding the damage.
    fn note_undo(&mut self) {
        if self.breaker.undone(self.last_hwnd, self.desk.now()) {
            log::warn!("auto-fix paused for {}s in {}: two fixes undone in a row", fixgate::PAUSE.as_secs(), self.last_exe);
            self.desk.set_status("Auto-fix paused here for a minute: two fixes in a row were undone");
            self.resync_soon();
        }
    }

    /// The field must end with what the shadow buffer says was typed. A read that disagrees
    /// is repeated, since UIA can lag. If it still disagrees, the fix went somewhere else:
    /// auto-fix pauses in this window, the field is read again once quiet, and the miss
    /// counts against the app.
    fn verify_field(&mut self, check: FixCheck) {
        let Some(field) = self.desk.text_before_caret(CONTEXT_CHARS) else { return };
        if self.keys_in_flight() {
            self.fix_check = Some(check);
            return;
        }
        self.text_hwnd = self.last_hwnd;
        let len = self.shadow.text().chars().count();
        let fix = self.fix_watch.as_ref().filter(|w| w.event_id == check.event_id).and_then(FixWatch::word);
        let Some(fix) = fix.filter(|w| len.saturating_sub(w.start) <= fixgate::TAIL) else {
            // Typed on, or gone: what is compared below no longer holds the fix.
            self.trace.say("checked", &self.last_exe, 0, "out of reach");
            return;
        };
        let field = fixgate::field_text(&field);
        if fixgate::same_tail(&field, self.shadow.text()) {
            self.trace.say("checked", &self.last_exe, 0, "ok");
            self.record_fix_check(check.event_id, true);
            return;
        }
        if fixgate::mended(&field, self.shadow.text(), &fix, |w| self.checker.is_word(w, &self.dict)) {
            // The fix is in, but a letter lost beside it could look the same: no verdict.
            self.trace.say("checked", &self.last_exe, 0, "the app mended another word");
            return;
        }
        if check.tries < FIX_CHECK_RETRIES {
            let due = self.desk.now() + FIX_RECHECK_AFTER;
            self.fix_check = Some(FixCheck { due, tries: check.tries + 1, ..check });
            return;
        }
        log::warn!(
            "fix check failed in {}: the field ends {:?} where {:?} was typed; auto-fix paused for {}s",
            self.last_exe,
            fixgate::shape(&field),
            fixgate::shape(self.shadow.text()),
            fixgate::PAUSE.as_secs()
        );
        self.trace.say("checked", &self.last_exe, 0, "failed");
        self.bursts_fail.insert(self.last_exe.clone());
        self.record_fix_check(check.event_id, false);
        self.breaker.trip(check.hwnd, self.desk.now());
        self.desk.set_status("Auto-fix paused here for a minute: a fix did not land as expected");
        self.resync_soon();
    }

    /// Stores whether a fix read back as typed, and reports when that turns auto-fix off in
    /// the app (`Landing::too_low`).
    fn record_fix_check(&mut self, event_id: i64, landed: bool) {
        if let Err(e) = self.store.log_fix_check(event_id, &self.last_exe, landed) {
            log::warn!("store fix check failed: {e:#}");
            return;
        }
        let was_low = self.landing.get(&self.last_exe).is_some_and(Landing::too_low);
        match self.store.landing(&self.last_exe) {
            Ok(l) => {
                if l.too_low() && !was_low {
                    let line = format!(
                        "Auto-fix is off in {}: {} of its last {} fixes did not land as typed",
                        self.last_exe, l.failed, l.checked
                    );
                    log::warn!("{line}");
                    self.trace.say("autooff", &self.last_exe, 0, "");
                    self.desk.set_status(&line);
                }
                self.landing.insert(self.last_exe.clone(), l);
            }
            Err(e) => log::warn!("landing failed: {e:#}"),
        }
    }

    /// Auto-fix is off in the focused app because too many of its fixes landed wrong.
    fn landing_too_low(&mut self) -> bool {
        if !self.landing.contains_key(&self.last_exe) {
            let l = self.store.landing(&self.last_exe).unwrap_or_default();
            self.landing.insert(self.last_exe.clone(), l);
        }
        self.landing.get(&self.last_exe).is_some_and(Landing::too_low)
    }

    fn flush_replay(&mut self) {
        if self.replay.is_empty() {
            return;
        }
        let keys = std::mem::take(&mut self.replay);
        log::debug!("replay {} keys", keys.len());
        let mut failed = false;
        let swallow = self.swallow.clone();
        for (c, number, window) in keys {
            swallow.keep_hold();
            let gap = self.key_gap();
            let elsewhere = Cell::new(false);
            let desk = self.desk.clone();
            let mine = || {
                let turn = swallow.turn();
                // Not when the hook thread has typed it, because this one was stuck or something
                // was about to overtake the key. It has said so with an event that has the
                // field read again.
                let mine = swallow.claim(&turn, number);
                elsewhere.set(mine && desk.foreground() != window);
                (mine && !elsewhere.get()).then_some(turn)
            };
            let sent = match c {
                '\u{8}' => self.desk.backspace(1, gap, &mine).map(|n| n == 1),
                _ => self.desk.type_text(c.encode_utf8(&mut [0; 4]), How::Keys, gap, &mine),
            };
            if elsewhere.get() {
                log::warn!("a held key was dropped: its window is no longer in front");
            }
            match sent {
                Ok(true) => {}
                Ok(false) => {
                    failed |= elsewhere.get();
                    continue;
                }
                Err(e) => {
                    log::warn!("a held key could not be typed: {e:#}");
                    failed = true;
                    continue;
                }
            }
            let ev = match c {
                '\u{8}' => HookEvent::Backspace,
                '\n' => HookEvent::Enter,
                _ => HookEvent::Char(c),
            };
            self.on_key(self.applied, ev);
        }
        if failed {
            self.resync_soon();
        }
    }

    /// The hook holds the keys that come after the one that asked for this.
    fn revert_fix(&mut self) {
        self.undo_last_fix();
        self.end_capture();
    }

    fn undo_last_fix(&mut self) {
        self.swallow.take_undo();
        self.swallow.withdraw_undo();
        let Some(fix) = self.last_fix.take() else { return };
        self.cancel_ghost();
        let mut typed = fix.original.clone();
        typed.push(fix.boundary);
        let mut delete = fix.replacement.clone();
        delete.push(fix.boundary);
        if !self.replace_tail(&delete, &typed) {
            return;
        }
        let n = self.reverts.entry(fix.original.clone()).or_insert(0);
        *n += 1;
        if *n >= 2 {
            self.dict.add(&fix.original);
            if let Err(e) = self.dict.save(&self.dict_path) {
                log::warn!("dictionary save failed: {e}");
            }
            log::info!("added a word to the personal dictionary");
        }
        self.fix_watch = None;
        self.outcome(fix.event_id, Outcome::Reverted);
        self.note_undo();
        self.undone.insert((fix.original.to_lowercase(), fix.replacement.to_lowercase()));
        self.dont_touch.insert(fix.original.clone());
        self.auto.remove(&fix.original);
        if let Err(e) = self.auto.save(&self.auto_path) {
            log::warn!("autocorrect save failed: {e}");
        }
        log::info!("fix undone");
        self.trace.say("undone", &self.last_exe, fix.original.chars().count(), "");
    }

    /// `seq`: how many keys and clicks had reached the app with this event; events replayed
    /// from a capture pass `self.applied`.
    fn on_key(&mut self, seq: u64, ev: HookEvent) {
        log::trace!("key #{seq} {} ghost_visible={}", logfile::kind(&ev), self.ghost_visible);
        let hides = match ev {
            HookEvent::Esc => "esc",
            HookEvent::Click => "click",
            HookEvent::Wheel => "wheel",
            HookEvent::Unseen => "unseen",
            _ => "key",
        };
        // A held key can be handled in the middle of another event.
        let before = std::mem::replace(&mut self.hides, hides);
        self.handle_key(seq, ev);
        self.hides = before;
    }

    fn handle_key(&mut self, seq: u64, ev: HookEvent) {
        // The event's own key went to the app (Tab and Esc reach it only with no ghost).
        let reached_app = seq > self.applied;
        // A skipped number is input that reached the app with no event: a dead key, another
        // program's keys, an event lost on the way.
        let unseen = seq > self.applied + 1;
        self.applied = self.applied.max(seq);
        if let HookEvent::Captured(c, number, window) = ev {
            // The hook swallowed it, so it is replayed even while paused, or after its capture
            // was given up. It comes after whatever was going in, so that can no longer be
            // undone with Backspace.
            self.captured_seen = self.captured_seen.max(number);
            self.replay.push((c, number, window));
            self.replay_at.get_or_insert(self.desk.now());
            self.capture_turns = 0;
            self.last_fix = None;
            return;
        }
        if !reached_app && matches!(ev, HookEvent::Tab(_) | HookEvent::CtrlTab(_) | HookEvent::Esc) {
            // The keys held when it was pressed come before it, and may change what is left of
            // the suggestion.
            self.flush_replay();
        }
        if ev == HookEvent::Wheel {
            self.wheels += 1;
            // The text moves away from under the ghost; the caret in it stays where it is.
            self.cancel_ghost();
            return;
        }
        if !self.active() {
            if ev == HookEvent::RevertRequested {
                self.swallow.take_undo();
                self.end_capture();
            }
            // Keys typed while paused are not tracked, so the shadow no longer matches.
            self.planned = None;
            self.cancel_ghost();
            self.shadow.reset_unknown();
            return;
        }
        if unseen {
            log::debug!("input reached the app without an event; reading the field again");
            self.resync_soon();
        }
        self.last_key = self.desk.now();
        let modifier_only = matches!(ev, HookEvent::Other(vk) if is_modifier_vk(vk));
        if !modifier_only {
            self.withdraw_planned("typed ahead of it");
        }
        if self.last_fix.is_some() && !modifier_only && ev != HookEvent::RevertRequested {
            self.withdraw_undo();
        }
        match ev {
            HookEvent::Char(c) => {
                let len = self.shadow.text().chars().count();
                if let Some(fix) = self.fix_watch.take_if(|w| w.typed_over(len)) {
                    self.outcome(fix.event_id, Outcome::Overwritten);
                    self.note_undo();
                }
                self.shadow.push(c);
                if fixgate::closes_word(c) {
                    self.on_word_boundary(c);
                    if self.last_fix.is_some() {
                        return;
                    }
                } else if c.is_alphanumeric() {
                    let text = self.shadow.text();
                    let prev = text[..text.len() - c.len_utf8()].chars().next_back();
                    if prev.is_some_and(|p| p.is_whitespace() || fixgate::closes_word(p)) {
                        self.ask_ahead();
                    }
                }
                if self.on_show() && self.ghost.starts_with(c) {
                    self.ghost.remove(0);
                    self.consumed.push(c);
                    self.offer.typed_along();
                    if self.ghost.trim().is_empty() || !self.show_ghost() {
                        self.cancel_ghost();
                        self.pending = true;
                    }
                } else {
                    self.cancel_ghost();
                    self.pending = true;
                }
            }
            HookEvent::Backspace => {
                self.shadow.backspace();
                let len = self.shadow.text().chars().count();
                self.fix_watch.take_if(|w| !w.survives(len));
                self.cancel_ghost();
                if self.taken.as_ref().is_some_and(|taken| taken.deleted(len)) {
                    self.take_undone();
                }
                self.pending = true;
            }
            HookEvent::Enter => {
                self.shadow.push('\n');
                self.cancel_ghost();
                self.pending = true;
            }
            HookEvent::Tab(picture) | HookEvent::CtrlTab(picture) => {
                // A Tab the hook let through went to the app, so focus may have moved.
                if reached_app || !self.accept(matches!(ev, HookEvent::Tab(_)), picture) {
                    self.cancel_ghost();
                    self.resync_soon();
                }
            }
            HookEvent::Esc => {
                self.cancel_ghost();
                if reached_app {
                    self.resync_soon();
                }
            }
            HookEvent::Other(vk) if is_modifier_vk(vk) => {}
            // The app moves the caret or edits the text only once it has handled the key.
            HookEvent::Left | HookEvent::Right | HookEvent::Nav | HookEvent::Other(_) => self.resync_soon(),
            HookEvent::RevertRequested => self.revert_fix(),
            HookEvent::Click | HookEvent::Unseen => self.resync_soon(),
            HookEvent::AppUndo => {
                // Takes back what went in last: the text just taken, if nothing came after it.
                let len = self.shadow.text().chars().count();
                let last = self.offer.taken_up_to(len);
                self.cancel_ghost();
                if last || self.taken.as_ref().is_some_and(|taken| taken.place.end == len) {
                    self.take_undone();
                }
                self.resync_soon();
            }
            HookEvent::Captured(..) | HookEvent::Wheel => {}
        }
    }

    fn on_token(&mut self, gen: u64, text: String, logprob: Option<f32>) {
        if gen != self.gen {
            return;
        }
        if let Some(lp) = logprob {
            self.logprob_sum += lp;
        }
        self.tok_count += 1;
        if !self.first_token_logged {
            self.first_token_logged = true;
            self.completion_latency_ms = self.since(self.last_key).as_millis() as u32;
            if let Some(t0) = self.req_started {
                log::info!(
                    "latency: keystroke->first token {} ms (request->first {} ms)",
                    self.completion_latency_ms,
                    self.since(t0).as_millis()
                );
            }
        }
        // A newline in a ghost would submit the line in chat fields and terminals.
        self.raw.push_str(&text.replace(['\r', '\n'], ""));
        if degenerate(&self.raw) {
            self.cancel_ghost();
            return;
        }
        if self.need_space && !self.raw.is_empty() && !self.raw.starts_with(char::is_whitespace) {
            log::debug!("continuation glued to the last word, dropped");
            self.cancel_ghost();
            return;
        }
        // Healing: the raw text must reproduce the half-typed word before the ghost begins.
        let candidate = self.raw.trim_start();
        let ghost = if self.heal.is_empty() {
            if self.need_space { candidate.to_string() } else { self.raw.clone() }
        } else {
            match ghost::heal(candidate, &self.heal) {
                ghost::Healed::Rest(rest) => rest.to_string(),
                ghost::Healed::Short => return, // still consistent, wait for more
                ghost::Healed::Differs => {
                    log::debug!("the completion does not continue the half-typed word");
                    self.cancel_ghost();
                    return;
                }
            }
        };
        self.offer.text.clone_from(&ghost);
        self.offer.confidence = (self.logprob_sum / self.tok_count as f32).exp();
        // What was typed along or accepted from this completion is no longer ghost text.
        let Some(ghost) = ghost.strip_prefix(self.consumed.as_str()).map(str::to_string) else {
            log::debug!("completion no longer matches what was typed");
            self.cancel_ghost();
            return;
        };
        if ghost.trim().is_empty() {
            return;
        }
        // Confidence gate on the running mean token probability, judged after a few tokens.
        if self.tok_count >= 3 {
            let conf = (self.logprob_sum / self.tok_count as f32).exp();
            if conf < self.min_conf {
                log::debug!("low confidence {conf:.2} < {:.2}, hidden", self.min_conf);
                self.cancel_ghost();
                return;
            }
        } else if !self.on_show() {
            self.ghost = ghost;
            return; // not enough evidence yet; keep accumulating silently
        }
        self.ghost = ghost;
        // The next key decides whether this ghost stays; not worth UIA calls before that.
        if !self.keys_in_flight() && !self.show_ghost() && self.on_show() {
            self.cancel_ghost();
        }
    }

    fn on_done(&mut self, gen: u64, result: anyhow::Result<Completion>) {
        if gen != self.gen {
            return;
        }
        match result {
            Ok(c) => {
                log::info!(
                    "completion: {} characters logprob={:?} prompt_ms={:.0} predicted_ms={:.0}",
                    c.text.chars().count(),
                    c.mean_logprob,
                    c.prompt_ms,
                    c.predicted_ms
                );
                let conf = c.mean_logprob.map_or(1.0, f32::exp);
                if c.text.trim().is_empty() || degenerate(&c.text) || conf < self.min_conf {
                    self.cancel_ghost();
                } else if self.ghost.trim().is_empty() {
                    self.cancel_ghost();
                } else {
                    // Short completions never reached the 3-token gate; show them now. One that
                    // cannot be drawn is no suggestion: Tab must not take it.
                    if !self.on_show() && !self.show_ghost() {
                        self.cancel_ghost();
                        return;
                    }
                    self.offer.confidence = conf;
                    self.last_prompt_ms = c.prompt_ms;
                    self.record_context(&c.text, conf, None);
                    self.context_open = true;
                }
            }
            Err(e) => {
                if !self.cancel.is_cancelled() {
                    log::warn!("completion error: {e:#}");
                }
                self.cancel_ghost();
            }
        }
    }

    fn on_tray(&mut self, ev: TrayEvent) {
        log::info!("tray: {ev:?}");
        self.withdraw_planned("a setting changed");
        match ev {
            TrayEvent::Enabled(b) => {
                self.enabled = b;
                self.paused_until = None;
                if !b {
                    self.leave_field();
                }
                self.save_settings();
            }
            TrayEvent::PauseMinutes(m) => {
                self.paused_until = Some(self.desk.now() + Duration::from_secs(u64::from(m) * 60));
                self.leave_field();
            }
            TrayEvent::AutoFixLevel(s) => {
                self.auto_level = parse_level(&s);
                self.save_settings();
            }
            TrayEvent::OpenProfileFolder => {
                let _ = std::process::Command::new("explorer.exe").arg(&self.profile).spawn();
            }
            TrayEvent::ShowMetrics => self.refresh_status(true),
            TrayEvent::Model(id) => {
                // The running model too: that calls off a change that is still downloading.
                if cc_engine::model_spec(&id).is_some() {
                    self.desk.load_model(&id);
                }
            }
            TrayEvent::IconClick => self.desk.toggle_flyout(),
            TrayEvent::OpenDashboard => self.desk.open_dashboard("dashboard"),
            TrayEvent::Quit => {
                log::info!("quit from tray");
                self.cancel_ghost();
                std::process::exit(0);
            }
        }
        self.push_state();
    }

    fn on_engine(&mut self, event: Event) {
        match event {
            Event::Token { gen, text, logprob } => self.on_token(gen, text, logprob),
            Event::Done { gen, result } => self.on_done(gen, result),
            Event::Status(status) => self.on_engine_status(status),
        }
    }

    fn on_engine_status(&mut self, status: Status) {
        let was_ready = self.engine_ready;
        match status {
            Status::Fetching(line) => {
                log::info!("{line}");
                if !self.engine_ready {
                    self.engine_line = line.clone();
                }
                self.desk.set_status(&line);
                self.push_ui_settings();
                return;
            }
            Status::Starting { model } => {
                self.engine_ready = false;
                self.engine_line = format!("Loading {}", cc_engine::model_label(&model));
                self.trace.say("engine", "", 0, "restarting");
            }
            Status::Ready { model } => {
                self.engine_ready = true;
                self.engine_line.clear();
                self.trace.say("engine", "", 0, "up");
                self.trace.say("ready", "", 0, "");
                if model != self.model_id {
                    self.model_id = model;
                    self.save_settings();
                }
            }
            Status::Down { why, tries, retry } => {
                self.engine_ready = false;
                self.engine_line = match retry {
                    Some(pause) => format!("Suggestions off: {}; next try in {} s", brief(&why), pause.as_secs()),
                    None => format!("Suggestions off: {}; choose the model again to retry", brief(&why)),
                };
                log::error!("engine down after {tries} failures in a row: {why}");
                self.trace.say("engine", "", 0, "down");
                if !self.engine_box_shown && (retry.is_none() || tries >= 3) {
                    self.engine_box_shown = true;
                    let text = format!(
                        "Suggestions are off because the language model does not run.\n\n{}\n\nTypos are still fixed. {}\n\nLog: {}",
                        why.chars().take(600).collect::<String>(),
                        if retry.is_some() { "CaseComplete keeps trying." } else { "To try again, choose the model in the tray menu." },
                        log_path().display()
                    );
                    // On its own thread: a modal box here would stall the orchestrator.
                    std::thread::spawn(move || message_box(&text, MB_ICONWARNING));
                }
            }
            Status::NotChanged { model, why } => {
                log::warn!("model not changed to {model}: {why}");
                self.push_state();
                self.push_ui_settings();
                self.desk.set_status(&format!("{} could not be loaded: {}", cc_engine::model_label(&model), brief(&why)));
                return;
            }
        }
        if was_ready && !self.engine_ready {
            self.cancel_ghost();
        }
        // What the model before was asked says nothing about this one.
        self.withdraw_planned("the model changed");
        if let Some((_, _, cancel)) = self.ahead.take() {
            cancel.cancel();
        }
        self.push_state();
        self.push_ui_settings();
        self.refresh_status(true);
    }

    /// Shows the live settings in the tray menu.
    fn push_state(&self) {
        self.desk.set_tray(&TrayState {
            enabled: self.enabled,
            auto_fix_level: level_name(&self.auto_level),
            model: self.model_id.clone(),
            status_line: String::new(),
        });
    }

    fn refresh_status(&mut self, log_it: bool) {
        self.last_status = Some(self.desk.now());
        let day_ago = unix_ms() - 24 * 3600 * 1000;
        match self.store.metrics(Some(day_ago)) {
            Ok(m) => {
                let state = if !self.enabled {
                    "Off"
                } else if self.paused_until.is_some_and(|t| self.desk.now() < t) {
                    "Paused"
                } else if !self.engine_ready {
                    &self.engine_line
                } else {
                    "Ready"
                };
                let line = format!(
                    "{state} · 24h: {} fixes kept, {} reverted, {} sentences accepted, {} chars saved, p50 {} ms",
                    m.fixes_kept, m.fixes_reverted, m.completions_accepted, m.chars_saved, m.p50_latency_ms
                );
                if log_it {
                    log::info!("{line}");
                }
                self.desk.set_status(&line);
                if let Ok(mut s) = self.ui_state.settings.lock() {
                    s.status_line = line;
                }
            }
            Err(e) => log::warn!("metrics failed: {e:#}"),
        }
    }

    fn run_tuning(&mut self) {
        self.last_tune = Some(self.desk.now());
        // Week-old fix checks age out, which can give an app its auto-fix back.
        self.landing.clear();
        match self.store.expire_pending(24 * 3600 * 1000) {
            Ok(n) if n > 0 => log::info!("expired {n} pending events"),
            Err(e) => log::warn!("expire failed: {e:#}"),
            _ => {}
        }
        match self.store.tune() {
            Ok(changes) => {
                for c in &changes {
                    log::info!("tuning: {c:?}");
                    if let cc_store::Tuning::Demote { rule, .. } = c {
                        self.demoted.insert(rule.clone());
                    }
                }
            }
            Err(e) => log::warn!("tune failed: {e:#}"),
        }
    }

    fn refresh_style(&mut self) {
        self.style_refreshed = Some(self.desk.now());
        let app = if self.last_exe.is_empty() { None } else { Some(self.last_exe.as_str()) };
        match self.store.recent_accepted(6, app) {
            Ok(lines) => {
                let lines: Vec<String> = lines.into_iter().map(|l| l.trim().to_string()).filter(|l| l.len() > 10).collect();
                if lines != self.style_lines {
                    log::debug!("style prefix: {} lines", lines.len());
                    self.style_lines = lines;
                }
            }
            Err(e) => log::warn!("recent_accepted failed: {e:#}"),
        }
    }

    fn tick(&mut self) {
        while let Some(ev) = self.desk.tray_event() {
            self.on_tray(ev);
        }
        while let Ok(cmd) = self.ui_cmds.try_recv() {
            self.on_ui_command(cmd);
        }
        let now = self.desk.now();
        if let Some(fix) = self.fix_watch.take_if(|w| now.saturating_duration_since(w.since) >= KEPT_AFTER) {
            self.outcome(fix.event_id, Outcome::Kept);
        }
        self.taken.take_if(|taken| taken.settled(now));
        self.look_at_pictures();
        // Another window can come to the front without any key or click.
        if (self.on_show() || self.last_fix.is_some()) && self.desk.foreground() != self.last_window {
            self.leave_field();
        }
        if due(now, self.last_status, STATUS_EVERY) {
            self.refresh_status(false);
        }
        if due(now, self.last_tune, TUNE_EVERY) {
            self.run_tuning();
        }
        if due(now, self.style_refreshed, STYLE_EVERY) {
            self.refresh_style();
        }
        if let Some(at) = self.replay_at {
            if self.desk.now() >= at {
                self.replay_at = None;
                self.flush_replay();
                if self.replay_at.is_none() {
                    self.release_capture();
                }
            }
        }
        if let Some(check) = self.fix_check {
            let now = self.desk.now();
            if now >= check.give_up || check.hwnd != self.last_hwnd {
                self.fix_check = None;
            } else if now >= check.due
                && self.since(self.last_key) >= DEBOUNCE
                && self.replay_at.is_none()
                && !self.keys_in_flight()
            {
                self.fix_check = None;
                self.verify_field(check);
            }
        }
        if self.resync_at.is_some_and(|t| self.desk.now() >= t) {
            self.resync_at = None;
            if self.field_allowed() {
                self.resync();
            }
        }
        if self.planned_is_due() && !self.keys_in_flight() {
            if let Some(p) = self.planned.take() {
                self.try_fix(p);
            }
        }
        // A fix is compared with the field first: asking for a completion takes the field's
        // text as the shadow, and then the two always agree.
        if self.pending && self.planned.is_none() && self.fix_check.is_none() && self.since(self.last_key) >= DEBOUNCE {
            self.request_completion();
        }
    }
}

fn run(rx: Receiver<Msg>, mut app: App) {
    loop {
        match rx.recv_timeout(Duration::from_millis(20)) {
            Ok(Msg::Key(seq, ev)) => app.on_key(seq, ev),
            Ok(Msg::Engine(event)) => app.on_engine(event),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        app.tick();
    }
}

/// Whether something done every `every` is to be done now. `last` is None before the first
/// time: an `Instant` cannot stand for a time before Windows started, so there is no "long
/// ago" to begin with.
fn due(now: Instant, last: Option<Instant>, every: Duration) -> bool {
    last.is_none_or(|t| now.saturating_duration_since(t) >= every)
}

/// The first line of an error, short enough for the tray.
fn brief(why: &str) -> String {
    why.lines().next().unwrap_or_default().trim_end_matches(':').chars().take(100).collect()
}

/// Runaway output such as `100000000000` or `aaaaaaa` is never worth showing.
fn degenerate(text: &str) -> bool {
    let mut run = 0;
    let mut prev = None;
    for c in text.chars() {
        if Some(c) == prev {
            run += 1;
            if run >= 5 && !c.is_whitespace() {
                return true;
            }
        } else {
            run = 0;
            prev = Some(c);
        }
    }
    false
}

fn unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn data_root() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("CaseComplete")
}

/// The user's settings, words and history, under the app's own folder.
fn profile_dir(root: &Path) -> PathBuf {
    root.join("profiles").join("default")
}

/// A windowed app has no stderr, so an error returned from `main`, or a panic on its thread,
/// would vanish without a trace: it is logged and shown in a message box instead.
fn main() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = info.payload();
        let message = payload.downcast_ref::<&str>().copied().or(payload.downcast_ref::<String>().map(String::as_str));
        let place = info.location().map(ToString::to_string).unwrap_or_default();
        log::error!("panic at {place}: {}", logfile::panic_text(message.unwrap_or_default()));
        default_hook(info);
    }));
    let problem = match std::panic::catch_unwind(start) {
        Ok(Ok(())) => return,
        Ok(Err(e)) => {
            log::error!("fatal: {e:#}");
            format!("CaseComplete could not start.\n\n{e:#}")
        }
        Err(_) => "CaseComplete stopped because of an internal error.".to_string(),
    };
    message_box(&format!("{problem}\n\nLog: {}", log_path().display()), MB_ICONERROR);
    std::process::exit(1);
}

/// Whether this is the only copy of the app. Two would both edit the same field. The mutex is
/// left open: it lasts as long as the process, and tells other programs that the app runs.
fn only_copy() -> bool {
    // SAFETY: plain Win32 calls; GetLastError is read right after the call it is about.
    unsafe {
        CreateMutexW(None, false, w!("Local\\CaseComplete")).is_err() || GetLastError() != ERROR_ALREADY_EXISTS
    }
}

fn log_path() -> PathBuf {
    data_root().join("casecomplete.log")
}

fn message_box(text: &str, icon: MESSAGEBOX_STYLE) {
    // SAFETY: plain Win32 call with valid strings and no owner window.
    unsafe {
        MessageBoxW(HWND::default(), &HSTRING::from(text), w!("CaseComplete"), MB_OK | icon);
    }
}

fn start() -> anyhow::Result<()> {
    if !only_copy() {
        message_box("CaseComplete is already running. Its icon is in the system tray.", MB_ICONINFORMATION);
        return Ok(());
    }
    let root = data_root();
    std::fs::create_dir_all(&root)?;
    // A windowed app: no console unless CC_CONSOLE=1 asks for one; otherwise the log
    // goes to %LOCALAPPDATA%\CaseComplete\casecomplete.log (started over past 5 MB).
    let mut logger = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"));
    if std::env::var_os("CC_CONSOLE").is_some() {
        // SAFETY: plain Win32 call; failure only means a console already exists.
        unsafe {
            let _ = windows::Win32::System::Console::AllocConsole();
        }
    } else {
        let log = logfile::open(&log_path()).context("open log file")?;
        logger.target(env_logger::Target::Pipe(Box::new(log)));
    }
    logger.init();
    log::info!("CaseComplete {} starting", env!("CARGO_PKG_VERSION"));

    let (tx, rx) = unbounded::<Msg>();
    let engine = {
        let tx = tx.clone();
        Engine::spawn(root.clone(), move |event| {
            let _ = tx.send(Msg::Engine(event));
        })?
    };

    let overlay = Overlay::new().context("overlay")?;
    let swallow = Arc::new(SwallowState::default());

    let (ktx, krx) = unbounded::<cc_hook::Stamped>();
    let _hook = cc_hook::start(ktx, swallow.clone(), give_back).context("keyboard hook")?;
    {
        let tx = tx.clone();
        std::thread::Builder::new()
            .name("cc-keyfwd".into())
            .spawn(move || {
                for (seq, ev) in krx {
                    if tx.send(Msg::Key(seq, ev)).is_err() {
                        break;
                    }
                }
            })?;
    }

    cc_context::init_thread().context("UIA init")?;
    let profile = profile_dir(&root);
    std::fs::create_dir_all(&profile)?;
    let mut settings: Settings = std::fs::read_to_string(profile.join("settings.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    if let Ok(level) = std::env::var("CC_AUTO_APPLY_UP_TO") {
        settings.auto_fix_level = level;
    }
    if let Some(floor) = std::env::var("CC_MIN_CONFIDENCE").ok().and_then(|v| v.parse().ok()) {
        settings.min_confidence = floor;
    }
    settings.model = match std::env::var("CC_MODEL") {
        Ok(m) if cc_engine::model_spec(&m).is_some() => m,
        _ if cc_engine::model_spec(&settings.model).is_some() => settings.model,
        _ => DEFAULT_MODEL.to_string(),
    };
    let store = Store::open(&profile.join("events.db")).context("open events.db")?;
    let tray = Tray::new(TrayState {
        enabled: settings.enabled,
        auto_fix_level: level_name(&parse_level(&settings.auto_fix_level)),
        model: settings.model.clone(),
        status_line: "Starting".into(),
    })
    .context("tray icon")?;
    let ui_state = Arc::new(UiState::default());
    let (ui_tx, ui_cmds) = unbounded::<UiCommand>();
    let ui = UiServer::start(&profile.join("events.db"), &profile, ui_state.clone(), ui_tx).context("ui server")?;
    let windows = cc_window::Windows::new().context("ui windows")?;
    let desk = Rc::new(desk::Windows { overlay, tray, ui, windows, engine });
    let model_id = settings.model.clone();
    let mut app = App::new(desk, swallow, settings, store, &root, ui_state, ui_cmds);
    // Loads on the engine's own thread: typos are fixed, and the tray answers, meanwhile.
    app.desk.load_model(&model_id);
    app.run_tuning();
    app.push_ui_settings();
    app.refresh_status(true);
    log::info!(
        "casecomplete running. Tab accepts, Ctrl+Tab one word, Esc dismisses; auto-fix up to {:?}, Left/Backspace within 3 s reverts.",
        app.auto_level
    );
    run(rx, app);
    Ok(())
}

/// Types held keys on the hook thread, when the main loop cannot in time, as long as `window`
/// is in front.
fn give_back(keys: &str, window: isize) {
    let there = || (cc_context::foreground() == window).then_some(());
    // With a gap for apps that lose keys in a burst, but a tenth of a second in all: Windows
    // does not wait longer than 300 ms for the hook.
    let gap = Duration::from_millis(fix_key_gap_ms().min(100 / keys.chars().count().max(1) as u64));
    for c in keys.chars() {
        let sent = match c {
            '\u{8}' => cc_inject::backspace_slow(1, gap, there).map(|n| n == 1),
            _ => cc_inject::type_text_keys(c.encode_utf8(&mut [0; 4]), gap, there),
        };
        match sent {
            Ok(true) => {}
            Ok(false) => log::warn!("a held key was dropped: its window is no longer in front"),
            Err(e) => log::warn!("a held key could not be typed: {e:#}"),
        }
    }
}

/// CC_FIX_INJECT=keys (default) | slow | paste | fast: how a correction is written into the field.
fn fix_inject_mode() -> String {
    static MODE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    MODE.get_or_init(|| std::env::var("CC_FIX_INJECT").unwrap_or_else(|_| "keys".into())).clone()
}

/// Wait before deleting behind a just-typed boundary key (CC_FIX_PRE_DELAY_MS, default 40).
fn fix_pre_delay_ms() -> u64 {
    static D: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *D.get_or_init(|| std::env::var("CC_FIX_PRE_DELAY_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(40))
}

/// Gap between injected keys that must not come in one burst (CC_FIX_KEY_GAP_MS, default 12).
fn fix_key_gap_ms() -> u64 {
    static GAP: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *GAP.get_or_init(|| std::env::var("CC_FIX_KEY_GAP_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(12))
}

/// CC_INJECT: real key presses unless it says `type` (KEYEVENTF_UNICODE, which Windows 11
/// Notepad garbles) or `paste` (through the clipboard).
fn accept_mode() -> How {
    static MODE: std::sync::OnceLock<How> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("CC_INJECT").as_deref() {
        Ok("type") => How::Unicode,
        Ok("paste") => How::Paste,
        _ => How::Keys,
    })
}

/// How long the target app may take to drain `chars` injected key events before we touch
/// it through UIA again. Overridable with CC_SETTLE_MS_PER_CHAR for experiments.
fn inject_settle(chars: usize) -> Duration {
    static PER_CHAR: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let per = *PER_CHAR.get_or_init(|| {
        std::env::var("CC_SETTLE_MS_PER_CHAR").ok().and_then(|v| v.parse().ok()).unwrap_or(8)
    });
    Duration::from_millis((chars as u64 * per).max(100))
}

/// Shift/Ctrl/Alt/Win/CapsLock presses carry no text and must not trigger a resync.
fn is_modifier_vk(vk: u32) -> bool {
    matches!(vk, 0x10 | 0x11 | 0x12 | 0x14 | 0x5B | 0x5C | 0xA0..=0xA5)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_task_never_done_is_due_even_right_after_windows_started() {
        let now = Instant::now();
        assert!(due(now, None, Duration::from_secs(24 * 3600)));
        assert!(!due(now, Some(now), Duration::from_secs(3600)));
        assert!(due(now, Some(now), Duration::ZERO));
    }

    #[test]
    fn the_tray_gets_the_first_line_of_an_error() {
        assert_eq!(brief("llama-server exited during startup (exit code: 1):\nggml_cuda_init: failed"), "llama-server exited during startup (exit code: 1)");
        assert_eq!(brief(&"x".repeat(500)).len(), 100);
    }
}
