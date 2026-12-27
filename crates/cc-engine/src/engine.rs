//! Keeps one llama-server answering, on a thread of its own, so the caller never waits.
//!
//! It loads the model, starts the server again when it ends or stops answering, with a longer
//! pause after each failure, and puts a deadline on every request.

use std::future::Future;
use std::net::{Ipv4Addr, TcpListener};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio_util::sync::CancellationToken;

use crate::assets::{ensure_assets_for, model_spec, Assets};
use crate::completion::{Completion, CompletionClient};
use crate::sidecar::Sidecar;

/// Port the server gets when nothing else holds it.
const PORT: u16 = 8089;

/// The model's likeliest next tokens after a prompt, once they are in, or why there are none.
pub type Answer = Arc<Mutex<Option<Result<Vec<(String, f32)>, String>>>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// A download is running. A model that answered before still does.
    Fetching(String),
    /// The server is starting; nothing answers until `Ready`.
    Starting { model: String },
    Ready { model: String },
    /// Nothing answers. `tries` counts the failures in a row; without a `retry` the engine
    /// waits for the next [`Engine::load`].
    Down { why: String, tries: usize, retry: Option<Duration> },
    /// The change to `model` failed. The model before it is kept.
    NotChanged { model: String, why: String },
}

#[derive(Debug)]
pub enum Event {
    Status(Status),
    Token { gen: u64, text: String, logprob: Option<f32> },
    Done { gen: u64, result: Result<Completion> },
    /// An [`Answer`] has been filled in.
    Answered,
}

/// Progress line of a download.
pub type Progress = Box<dyn FnMut(String) + Send>;
type Fetching = Pin<Box<dyn Future<Output = Result<Assets>> + Send>>;
/// Finds or downloads the files of a model.
pub type Fetch = Box<dyn Fn(String, Progress) -> Fetching + Send>;

#[derive(Debug, Clone)]
pub struct Limits {
    /// A request fails once the server has sent nothing for this long.
    pub silence: Duration,
    /// With a question open for this long and no answer to any since, the server is tested.
    pub stalled: Duration,
    /// How long that test waits for one token before the server is started again.
    pub probe: Duration,
    /// Pauses before the next start after one, two, ... failures in a row; the last repeats.
    pub pauses: Vec<Duration>,
    /// A server that ran this long before it failed starts the count of failures over.
    pub stable: Duration,
    /// How often the server is looked at.
    pub tick: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            silence: Duration::from_secs(5),
            stalled: Duration::from_secs(5),
            probe: Duration::from_secs(10),
            pauses: [1, 5, 30, 120, 300].map(Duration::from_secs).to_vec(),
            stable: Duration::from_secs(300),
            tick: Duration::from_secs(1),
        }
    }
}

enum Cmd {
    Load(String),
    Complete { gen: u64, prompt: String, n_predict: u32, cancel: CancellationToken },
    NextTokens { prompt: String, n: u32, answer: Answer, cancel: CancellationToken },
}

/// Handle to the engine thread. Dropping it stops the server.
pub struct Engine {
    tx: UnboundedSender<Cmd>,
}

impl Engine {
    /// `root` holds the server and the models (see [`crate::ensure_assets_for`]). Events come
    /// from the engine's thread.
    pub fn spawn(root: PathBuf, on_event: impl Fn(Event) + Send + Sync + 'static) -> Result<Engine> {
        let fetch: Fetch = Box::new(move |model, mut progress| {
            let root = root.clone();
            Box::pin(async move {
                let mut last: Option<Instant> = None;
                ensure_assets_for(&root, &model, move |what, done, total| {
                    if last.is_none_or(|t| t.elapsed() >= Duration::from_secs(2)) {
                        last = Some(Instant::now());
                        progress(match total {
                            Some(t) => format!("{what}: {} / {} MB", done >> 20, t >> 20),
                            None => format!("{what}: {} MB", done >> 20),
                        });
                    }
                })
                .await
            })
        });
        Self::spawn_with(fetch, Limits::default(), on_event)
    }

    /// [`spawn`](Self::spawn) with its parts given, for tests.
    pub fn spawn_with(fetch: Fetch, limits: Limits, on_event: impl Fn(Event) + Send + Sync + 'static) -> Result<Engine> {
        let (tx, rx) = unbounded_channel();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().context("engine runtime")?;
        let keeper = Keeper {
            fetch,
            limits,
            emit: Arc::new(on_event),
            current: None,
            server: None,
            retry_at: None,
            before: None,
            refused: None,
            download: None,
            work: None,
            failures: 0,
            open_since: Arc::default(),
        };
        std::thread::Builder::new()
            .name("cc-engine".into())
            .spawn(move || rt.block_on(keeper.run(rx)))
            .context("engine thread")?;
        Ok(Engine { tx })
    }

    /// Makes `model` the one that answers, downloading it first if needed. A model that
    /// answers now does so until the new one is downloaded, and is brought back if the new
    /// one does not start.
    pub fn load(&self, model: &str) {
        let _ = self.tx.send(Cmd::Load(model.to_string()));
    }

    /// Streams a completion of `prompt` back as `Token`s and a `Done`; nothing comes back
    /// while no model answers.
    pub fn complete(&self, gen: u64, prompt: String, n_predict: u32, cancel: CancellationToken) {
        let _ = self.tx.send(Cmd::Complete { gen, prompt, n_predict, cancel });
    }

    /// Asks for the `n` likeliest tokens after `prompt`; `answer` is filled in unless
    /// `cancel` fires first, and an `Answered` follows.
    pub fn next_tokens(&self, prompt: String, n: u32, answer: Answer, cancel: CancellationToken) {
        let _ = self.tx.send(Cmd::NextTokens { prompt, n, answer, cancel });
    }
}

/// A model whose files are there.
struct Model {
    name: String,
    assets: Assets,
    /// It has answered in this run of the app.
    worked: bool,
}

struct Server {
    sidecar: Sidecar,
    complete: CompletionClient,
    ask: CompletionClient,
    since: Instant,
}

enum Work {
    Started(Result<Sidecar>),
    Probed(bool),
}

/// Something under way; dropping it abandons it.
type Pending<T> = Option<Pin<Box<dyn Future<Output = T> + Send>>>;

struct Keeper {
    fetch: Fetch,
    limits: Limits,
    emit: Arc<dyn Fn(Event) + Send + Sync>,
    /// The model that answers, starts, or waits for `retry_at` to be started again.
    current: Option<Model>,
    server: Option<Server>,
    retry_at: Option<Instant>,
    /// The last model that answered, until `current` has started once.
    before: Option<Model>,
    /// The model that did not start, and why, while the one before it is brought back.
    refused: Option<(String, String)>,
    /// Apart from `work`, so that `current` is kept running during a long download.
    download: Pending<(String, Result<Assets>)>,
    /// The start or the test of the current model's server.
    work: Pending<Work>,
    failures: usize,
    /// When the oldest question was asked that no answer has come after. A withdrawn question
    /// counts too: typing withdraws nearly all of them, also when the server is silent.
    open_since: Arc<Mutex<Option<Instant>>>,
}

enum Step {
    Cmd(Cmd),
    Fetched(String, Result<Assets>),
    Work(Work),
    Tick,
}

impl Keeper {
    async fn run(mut self, mut rx: UnboundedReceiver<Cmd>) {
        let mut tick = tokio::time::interval(self.limits.tick);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let step = tokio::select! {
                cmd = rx.recv() => match cmd {
                    Some(cmd) => Step::Cmd(cmd),
                    None => return,
                },
                (model, assets) = next(&mut self.download) => Step::Fetched(model, assets),
                done = next(&mut self.work) => Step::Work(done),
                _ = tick.tick() => Step::Tick,
            };
            match step {
                Step::Cmd(cmd) => self.on_cmd(cmd),
                Step::Fetched(model, assets) => {
                    self.download = None;
                    self.on_fetched(model, assets);
                }
                Step::Work(done) => {
                    self.work = None;
                    self.on_work(done);
                }
                Step::Tick => self.on_tick(),
            }
        }
    }

    fn status(&self, status: Status) {
        (self.emit)(Event::Status(status));
    }

    fn on_cmd(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Load(model) => {
                self.download = None;
                if self.server.is_some() && self.current.as_ref().is_some_and(|c| c.name == model) {
                    self.status(Status::Ready { model });
                    return;
                }
                let emit = self.emit.clone();
                let progress: Progress = Box::new(move |line| emit(Event::Status(Status::Fetching(line))));
                let assets = (self.fetch)(model.clone(), progress);
                self.download = Some(Box::pin(async move { (model, assets.await) }));
            }
            Cmd::Complete { gen, prompt, n_predict, cancel } => {
                let Some(client) = self.server.as_ref().map(|s| s.complete.clone()) else { return };
                let (emit, open) = (self.emit.clone(), self.asked());
                tokio::spawn(async move {
                    let tokens = emit.clone();
                    // Only a token counts as an answer. A completion may rightly have none; then
                    // the test after `stalled` tells.
                    let result = client
                        .complete_with_probs(&prompt, n_predict, cancel, move |text, logprob| {
                            answered(&open);
                            tokens(Event::Token { gen, text: text.to_string(), logprob });
                        })
                        .await;
                    emit(Event::Done { gen, result });
                });
            }
            Cmd::NextTokens { prompt, n, answer, cancel } => {
                let Some(client) = self.server.as_ref().map(|s| s.ask.clone()) else {
                    put(&answer, Err("no model is running".into()));
                    return (self.emit)(Event::Answered);
                };
                let (emit, open) = (self.emit.clone(), self.asked());
                tokio::spawn(async move {
                    // Dropping a withdrawn question closes its connection.
                    let top = tokio::select! {
                        _ = cancel.cancelled() => return,
                        top = client.next_tokens(&prompt, n) => top,
                    };
                    if top.is_ok() {
                        answered(&open);
                    }
                    put(&answer, top.map_err(|e| format!("{e:#}")));
                    emit(Event::Answered);
                });
            }
        }
    }

    fn asked(&self) -> Arc<Mutex<Option<Instant>>> {
        self.open_since.lock().unwrap_or_else(|p| p.into_inner()).get_or_insert_with(Instant::now);
        self.open_since.clone()
    }

    fn on_fetched(&mut self, name: String, assets: Result<Assets>) {
        match assets {
            Ok(assets) => {
                // A model that never answered is no better to go back to than the one before it.
                let old = self.current.take().filter(|old| old.worked).or(self.before.take());
                self.before = old.filter(|old| old.name != name);
                self.current = Some(Model { name, assets, worked: false });
                self.server = None;
                self.refused = None;
                self.failures = 0;
                self.start();
            }
            Err(e) => {
                let why = format!("{e:#}");
                log::warn!("{name}: files not available: {why}");
                if self.current.is_some() {
                    self.status(Status::NotChanged { model: name, why });
                } else {
                    self.failures += 1;
                    self.status(Status::Down { why, tries: self.failures, retry: None });
                }
            }
        }
    }

    fn on_work(&mut self, done: Work) {
        match done {
            Work::Started(Ok(sidecar)) => {
                let Some(current) = &mut self.current else { return };
                current.worked = true;
                let model = current.name.clone();
                let url = sidecar.base_url();
                log::info!("engine ready: {model} at {url}");
                answered(&self.open_since);
                self.before = None;
                self.server = Some(Server {
                    complete: CompletionClient::with_deadline(&url, self.limits.silence),
                    ask: CompletionClient::unpooled(&url, self.limits.silence),
                    sidecar,
                    since: Instant::now(),
                });
                self.status(Status::Ready { model });
                if let Some((model, why)) = self.refused.take() {
                    self.status(Status::NotChanged { model, why });
                }
            }
            Work::Started(Err(e)) => {
                let why = format!("{e:#}");
                let Some(before) = self.before.take() else { return self.failed(why) };
                log::warn!("back to {}: {why}", before.name);
                self.refused = self.current.replace(before).map(|c| (c.name, why));
                self.start();
            }
            Work::Probed(true) => answered(&self.open_since),
            Work::Probed(false) => self.lost("the model server stopped answering".into()),
        }
    }

    fn on_tick(&mut self) {
        if self.retry_at.is_some_and(|at| Instant::now() >= at) {
            self.start();
        }
        let Some(server) = self.server.as_mut() else { return };
        if let Some(status) = server.sidecar.exited() {
            return self.lost(format!("the model server ended ({status})"));
        }
        let open = *self.open_since.lock().unwrap_or_else(|p| p.into_inner());
        if self.work.is_none() && open.is_some_and(|t| t.elapsed() >= self.limits.stalled) {
            let client = CompletionClient::unpooled(&server.sidecar.base_url(), self.limits.probe);
            let wait = self.limits.probe;
            self.work = Some(Box::pin(async move {
                Work::Probed(tokio::time::timeout(wait, client.works()).await.unwrap_or(false))
            }));
        }
    }

    /// Starts the current model's server, in place of any start or test under way.
    fn start(&mut self) {
        self.retry_at = None;
        let Some(current) = &self.current else { return };
        let assets = current.assets.clone();
        self.status(Status::Starting { model: current.name.clone() });
        self.work = Some(Box::pin(async move {
            Work::Started(Sidecar::start(&assets, free_port()).await.context("start llama-server"))
        }));
    }

    /// The server that was answering no longer does.
    fn lost(&mut self, why: String) {
        let Some(server) = self.server.take() else { return };
        self.work = None;
        if server.since.elapsed() >= self.limits.stable {
            self.failures = 0;
        }
        drop(server);
        self.failed(why);
    }

    fn failed(&mut self, why: String) {
        let pauses = &self.limits.pauses;
        let pause = pauses.get(self.failures).or(pauses.last()).copied().unwrap_or_default();
        self.failures += 1;
        log::warn!("{why}; next start in {pause:?}");
        self.retry_at = Some(Instant::now() + pause);
        self.status(Status::Down { why, tries: self.failures, retry: Some(pause) });
    }
}

async fn next<T>(pending: &mut Pending<T>) -> T {
    match pending {
        Some(pending) => pending.await,
        None => std::future::pending().await,
    }
}

fn answered(open_since: &Mutex<Option<Instant>>) {
    *open_since.lock().unwrap_or_else(|p| p.into_inner()) = None;
}

fn put(answer: &Answer, top: Result<Vec<(String, f32)>, String>) {
    *answer.lock().unwrap_or_else(|p| p.into_inner()) = Some(top);
}

fn free_port() -> u16 {
    let port_of = |port| Some(TcpListener::bind((Ipv4Addr::LOCALHOST, port)).ok()?.local_addr().ok()?.port());
    port_of(PORT).or_else(|| port_of(0)).unwrap_or(PORT)
}

/// Name of `model` for people.
pub fn model_label(model: &str) -> &str {
    model_spec(model).map_or(model, |m| m.label)
}
