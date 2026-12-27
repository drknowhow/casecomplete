//! The engine against a stand-in for llama-server: this test program started again, with the
//! server's arguments. What the stand-in does wrong is written in its "model" file.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cc_engine::{Answer, Assets, Engine, Event, Fetch, Limits, Sidecar, Status};
use tokio_util::sync::CancellationToken;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if let Some(at) = args.iter().position(|a| a == "-m") {
        let port = args.iter().position(|a| a == "--port").expect("--port") + 1;
        stand_in(Path::new(&args[at + 1]), args[port].parse().expect("port"));
        return;
    }
    let tests: &[(&str, fn())] = &[
        ("a_server_that_logs_a_lot_keeps_answering_when_nobody_runs_its_runtime", logs_a_lot),
        ("a_server_that_ends_is_started_again", server_ends),
        ("a_server_that_goes_silent_is_started_again_while_questions_are_withdrawn", server_goes_silent),
        ("a_question_to_a_silent_server_gets_an_error_in_time", question_deadline),
        ("an_event_follows_every_answer", an_event_follows_every_answer),
        ("a_server_that_never_starts_is_tried_with_longer_pauses", never_starts),
        ("a_model_that_does_not_start_leaves_the_old_one_answering", change_fails),
        ("the_last_model_that_worked_comes_back_after_two_quick_changes", two_changes_fail),
        ("choosing_the_running_model_calls_off_a_download", back_to_the_running_one),
        ("a_server_whose_replies_hold_nothing_is_started_again", empty_replies),
        ("a_failed_download_leaves_the_old_model_answering", download_fails),
        ("a_download_does_not_stop_the_old_model", download_in_background),
        ("a_server_that_ends_during_a_download_comes_back_and_the_download_goes_on", ends_during_download),
    ];
    // One at a time: engines side by side would race for a free port.
    let mut failed = 0;
    for (name, test) in tests {
        let t0 = Instant::now();
        let ok = std::panic::catch_unwind(test).is_ok();
        println!("test {name} ... {} ({:.1} s)", if ok { "ok" } else { "FAILED" }, t0.elapsed().as_secs_f32());
        failed += usize::from(!ok);
    }
    println!("\ntest result: {}. {} passed; {} failed", if failed == 0 { "ok" } else { "FAILED" }, tests.len() - failed, failed);
    std::process::exit(i32::from(failed > 0));
}

// ---- the stand-in ----

/// Faults, as words in the model file: `refuse` (never start), `log=N` (N bytes to stderr per
/// request), `late=N` (N ms until it answers), `end=N`, `silent=N` and `empty=N` (after N
/// requests, only in the first run).
fn stand_in(model: &Path, port: u16) {
    let faults = std::fs::read_to_string(model).expect("model file");
    let value = |key: &str| faults.split_whitespace().find_map(|f| f.strip_prefix(key)?.strip_prefix('=')?.parse::<usize>().ok());
    if faults.contains("refuse") {
        eprintln!("cannot load this model");
        std::process::exit(3);
    }
    let ran = model.with_extension("ran");
    let first = !ran.exists();
    std::fs::write(&ran, "").expect("mark the run");
    std::thread::sleep(Duration::from_millis(value("late").unwrap_or(0) as u64));
    let key = std::env::var("LLAMA_API_KEY").expect("a key");
    assert_eq!(key.len(), 64);
    let listener = TcpListener::bind(("127.0.0.1", port)).expect("bind");
    let mut asked = 0;
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        let request = read_request(&mut stream);
        if request.starts_with("GET /health") {
            reply(&mut stream, "{}");
            continue;
        }
        if let Some(n) = value("log") {
            eprintln!("{}", "x".repeat(n));
        }
        if !request.lines().any(|l| l.eq_ignore_ascii_case(&format!("authorization: Bearer {key}"))) {
            let _ = write!(stream, "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            continue;
        }
        asked += 1;
        if first && value("end").is_some_and(|n| asked > n) {
            std::process::exit(1);
        }
        if first && value("silent").is_some_and(|n| asked > n) {
            std::thread::sleep(Duration::from_secs(600));
        }
        if first && value("empty").is_some_and(|n| asked > n) {
            reply(&mut stream, "{}");
            continue;
        }
        let name = model.file_stem().unwrap_or_default().to_string_lossy();
        reply(&mut stream, &format!(r#"{{"completion_probabilities":[{{"top_logprobs":[{{"token":"{name}","logprob":-0.1}}]}}]}}"#));
    }
}

fn read_request(stream: &mut TcpStream) -> String {
    let mut got = Vec::new();
    let mut buf = [0; 4096];
    while let Ok(n) = stream.read(&mut buf) {
        got.extend_from_slice(&buf[..n]);
        let text = String::from_utf8_lossy(&got).to_string();
        let Some((head, body)) = text.split_once("\r\n\r\n") else {
            if n == 0 { return text }
            continue;
        };
        let length = head.lines().find_map(|l| l.to_lowercase().strip_prefix("content-length:")?.trim().parse().ok()).unwrap_or(0);
        if n == 0 || body.len() >= length {
            return text;
        }
    }
    String::new()
}

fn reply(stream: &mut TcpStream, body: &str) {
    let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
}

// ---- the tests ----

struct Models(PathBuf);

impl Models {
    fn new(test: &str) -> Models {
        let dir = std::env::temp_dir().join(format!("cc-engine-{}-{test}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("test dir");
        Models(dir)
    }
    fn with(self, name: &str, faults: &str) -> Models {
        std::fs::write(self.0.join(format!("{name}.gguf")), faults).expect("model file");
        self
    }
    fn assets(dir: &Path, name: &str) -> anyhow::Result<Assets> {
        let model = dir.join(format!("{name}.gguf"));
        anyhow::ensure!(model.exists(), "no such model");
        Ok(Assets { server_exe: std::env::current_exe()?, model })
    }
    /// An engine on these models; fetching one named `slow` takes a second.
    fn engine(&self) -> (Engine, Receiver<Status>) {
        let (tx, rx) = channel();
        let tx = Mutex::new(tx);
        let engine = self.engine_with(move |event| {
            if let Event::Status(status) = event {
                let _ = tx.lock().unwrap().send(status);
            }
        });
        (engine, rx)
    }

    fn engine_with(&self, on_event: impl Fn(Event) + Send + Sync + 'static) -> Engine {
        let dir = self.0.clone();
        let fetch: Fetch = Box::new(move |name, _| {
            let dir = dir.clone();
            Box::pin(async move {
                if name == "slow" {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                Models::assets(&dir, &name)
            })
        });
        let ms = Duration::from_millis;
        let limits = Limits {
            silence: ms(400),
            stalled: ms(400),
            probe: ms(400),
            pauses: vec![ms(20), ms(80), ms(200)],
            stable: Duration::from_secs(60),
            tick: ms(20),
        };
        Engine::spawn_with(fetch, limits, on_event).expect("engine")
    }
}

impl Drop for Models {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn wait_for(statuses: &Receiver<Status>, what: &str, is: impl Fn(&Status) -> bool) -> Status {
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        let left = end.saturating_duration_since(Instant::now());
        match statuses.recv_timeout(left) {
            Ok(status) if is(&status) => return status,
            Ok(_) => {}
            Err(_) => panic!("no {what} in 20 s"),
        }
    }
}

fn ready(statuses: &Receiver<Status>, name: &str) {
    wait_for(statuses, "ready", |s| *s == Status::Ready { model: name.into() });
}

/// The first token of the answer, which is the name of the model that gave it.
fn ask(engine: &Engine) -> Result<String, String> {
    let answer: Answer = Arc::new(Mutex::new(None));
    engine.next_tokens("some text".into(), 1, answer.clone(), CancellationToken::new());
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(5) {
        if let Some(top) = answer.lock().unwrap().take() {
            return top.map(|t| t[0].0.clone());
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("no answer and no error in 5 s");
}

/// 0.1.4 stopped here: the pipes were read by tasks of the runtime that started the server,
/// and nothing ran that runtime afterwards.
fn logs_a_lot() {
    let models = Models::new("logs").with("chatty", "log=2000");
    let assets = Models::assets(&models.0, "chatty").unwrap();
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let _server = rt.block_on(Sidecar::start(&assets, port)).expect("start");
    for n in 1..=300 {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        stream.write_all(b"POST /completion HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}").unwrap();
        let mut got = String::new();
        stream.read_to_string(&mut got).unwrap_or_else(|e| panic!("request {n}: {e}"));
        // Without the key, as from a web page.
        assert!(got.starts_with("HTTP/1.1 401"), "request {n}: {got}");
    }
}

fn server_ends() {
    let models = Models::new("ends").with("frail", "end=2");
    let (engine, statuses) = models.engine();
    engine.load("frail");
    ready(&statuses, "frail");
    for _ in 0..3 {
        let _ = ask(&engine);
    }
    wait_for(&statuses, "down", |s| matches!(s, Status::Down { retry: Some(_), .. }));
    ready(&statuses, "frail");
    assert_eq!(ask(&engine).as_deref(), Ok("frail"));
}

fn server_goes_silent() {
    let models = Models::new("silent").with("mute", "silent=1");
    let (engine, statuses) = models.engine();
    engine.load("mute");
    ready(&statuses, "mute");
    assert_eq!(ask(&engine).as_deref(), Ok("mute"));
    // As while typing: each question is withdrawn long before its deadline.
    let end = Instant::now() + Duration::from_secs(15);
    let down = loop {
        let cancel = CancellationToken::new();
        engine.next_tokens("some text".into(), 1, Answer::default(), cancel.clone());
        std::thread::sleep(Duration::from_millis(50));
        cancel.cancel();
        match statuses.try_recv() {
            Ok(status) => break status,
            Err(_) => assert!(Instant::now() < end, "the silence went unnoticed"),
        }
    };
    assert!(matches!(down, Status::Down { retry: Some(_), .. }), "{down:?}");
    ready(&statuses, "mute");
    assert_eq!(ask(&engine).as_deref(), Ok("mute"));
}

fn question_deadline() {
    let models = Models::new("deadline").with("mute", "silent=0");
    let (engine, statuses) = models.engine();
    engine.load("mute");
    ready(&statuses, "mute");
    let t0 = Instant::now();
    assert!(ask(&engine).is_err());
    assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
}

/// The caller waits for it, and does not look again and again.
fn an_event_follows_every_answer() {
    let models = Models::new("event").with("mute", "silent=1");
    let (tx, events) = channel();
    let tx = Mutex::new(tx);
    let engine = models.engine_with(move |event| {
        let _ = tx.lock().unwrap().send(event);
    });
    let answered = |right: bool| {
        let answer = Answer::default();
        engine.next_tokens("some text".into(), 1, answer.clone(), CancellationToken::new());
        while !matches!(events.recv_timeout(Duration::from_secs(5)).expect("an event"), Event::Answered) {}
        let is_right = answer.lock().unwrap().as_ref().expect("the answer is in first").is_ok();
        assert_eq!(is_right, right);
    };
    answered(false);
    engine.load("mute");
    while !matches!(events.recv_timeout(Duration::from_secs(20)).expect("ready"), Event::Status(Status::Ready { .. })) {}
    answered(true);
    answered(false);
}

fn never_starts() {
    let models = Models::new("never").with("broken", "refuse");
    let (engine, statuses) = models.engine();
    engine.load("broken");
    let mut seen = Vec::new();
    while seen.len() < 4 {
        let down = wait_for(&statuses, "down", |s| matches!(s, Status::Down { .. }));
        let Status::Down { why, tries, retry } = down else { unreachable!() };
        assert!(why.contains("cannot load this model"), "{why}");
        seen.push((tries, retry.expect("a retry").as_millis()));
    }
    assert_eq!(seen, [(1, 20), (2, 80), (3, 200), (4, 200)]);
}

fn change_fails() {
    let models = Models::new("change").with("good", "").with("broken", "refuse");
    let (engine, statuses) = models.engine();
    engine.load("good");
    ready(&statuses, "good");
    engine.load("broken");
    wait_for(&statuses, "start of the other model", |s| *s == Status::Starting { model: "broken".into() });
    ready(&statuses, "good");
    wait_for(&statuses, "not changed", |s| matches!(s, Status::NotChanged { model, .. } if model == "broken"));
    assert_eq!(ask(&engine).as_deref(), Ok("good"));
}

fn two_changes_fail() {
    let models = Models::new("two").with("good", "").with("late", "late=5000").with("broken", "refuse");
    let (engine, statuses) = models.engine();
    engine.load("good");
    ready(&statuses, "good");
    engine.load("late");
    wait_for(&statuses, "start of the late one", |s| *s == Status::Starting { model: "late".into() });
    engine.load("broken");
    wait_for(&statuses, "start of the broken one", |s| *s == Status::Starting { model: "broken".into() });
    ready(&statuses, "good");
    wait_for(&statuses, "not changed", |s| matches!(s, Status::NotChanged { model, .. } if model == "broken"));
    assert_eq!(ask(&engine).as_deref(), Ok("good"));
}

fn back_to_the_running_one() {
    let models = Models::new("back").with("good", "").with("slow", "");
    let (engine, statuses) = models.engine();
    engine.load("good");
    ready(&statuses, "good");
    engine.load("slow");
    engine.load("good");
    ready(&statuses, "good");
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(statuses.try_iter().next(), None, "the download went on");
    assert_eq!(ask(&engine).as_deref(), Ok("good"));
}

fn empty_replies() {
    let models = Models::new("empty").with("hollow", "empty=1");
    let (engine, statuses) = models.engine();
    engine.load("hollow");
    ready(&statuses, "hollow");
    assert_eq!(ask(&engine).as_deref(), Ok("hollow"));
    assert!(ask(&engine).is_err());
    wait_for(&statuses, "down", |s| matches!(s, Status::Down { retry: Some(_), .. }));
    ready(&statuses, "hollow");
    assert_eq!(ask(&engine).as_deref(), Ok("hollow"));
}

fn download_fails() {
    let models = Models::new("download").with("good", "");
    let (engine, statuses) = models.engine();
    engine.load("missing");
    wait_for(&statuses, "down", |s| matches!(s, Status::Down { retry: None, .. }));
    engine.load("good");
    ready(&statuses, "good");
    engine.load("missing");
    wait_for(&statuses, "not changed", |s| matches!(s, Status::NotChanged { model, .. } if model == "missing"));
    assert_eq!(ask(&engine).as_deref(), Ok("good"));
}

fn download_in_background() {
    let models = Models::new("background").with("good", "").with("slow", "");
    let (engine, statuses) = models.engine();
    engine.load("good");
    ready(&statuses, "good");
    engine.load("slow");
    let t0 = Instant::now();
    assert_eq!(ask(&engine).as_deref(), Ok("good"));
    assert!(t0.elapsed() < Duration::from_millis(900), "{:?}", t0.elapsed());
    ready(&statuses, "slow");
    assert_eq!(ask(&engine).as_deref(), Ok("slow"));
}

fn ends_during_download() {
    let models = Models::new("both").with("frail", "end=1").with("slow", "");
    let (engine, statuses) = models.engine();
    engine.load("frail");
    ready(&statuses, "frail");
    engine.load("slow");
    let _ = (ask(&engine), ask(&engine));
    wait_for(&statuses, "down", |s| matches!(s, Status::Down { retry: Some(_), .. }));
    ready(&statuses, "frail");
    assert_eq!(ask(&engine).as_deref(), Ok("frail"));
    ready(&statuses, "slow");
    assert_eq!(ask(&engine).as_deref(), Ok("slow"));
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(statuses.try_iter().next(), None, "one server, left alone");
}
