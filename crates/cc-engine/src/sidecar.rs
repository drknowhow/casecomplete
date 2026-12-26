//! The `llama-server` child process.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read};
use std::net::{Ipv4Addr, TcpListener};
#[cfg(windows)]
use std::os::windows::{io::AsRawHandle, process::CommandExt};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};

use crate::assets::Assets;

const HEALTH_TIMEOUT: Duration = Duration::from_secs(60);
const HEALTH_INTERVAL: Duration = Duration::from_millis(100);
const TAIL_LINES: usize = 40;
/// How long to wait for the process to end once stopped, so that its port and memory are free,
/// and for the rest of its output.
const STOP_WAIT: Duration = Duration::from_secs(2);

/// A running `llama-server` bound to 127.0.0.1. The process is killed when this is dropped
/// and, on Windows, when this process dies for any reason (job object with kill-on-close).
pub struct Sidecar {
    child: Child,
    base_url: String,
    #[cfg(windows)]
    _job: Option<std::os::windows::io::OwnedHandle>,
}

#[cfg(windows)]
mod job {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    /// A job that ends `child` when the returned handle closes.
    pub fn kill_on_close(child: HANDLE) -> anyhow::Result<OwnedHandle> {
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: plain Win32 calls with valid handles and a correctly sized struct; the new
        // job handle has no other owner.
        unsafe {
            let job = OwnedHandle::from_raw_handle(CreateJobObjectW(None, None)?.0);
            let raw = HANDLE(job.as_raw_handle());
            SetInformationJobObject(
                raw,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const _,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )?;
            AssignProcessToJobObject(raw, child)?;
            Ok(job)
        }
    }
}

/// The server exited at startup because it did not recognise one of our flags.
#[derive(Debug)]
struct ArgsRejected(String);

impl std::fmt::Display for ArgsRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "llama-server rejected its arguments:\n{}", self.0)
    }
}

impl std::error::Error for ArgsRejected {}

/// What the server has printed while starting.
#[derive(Default)]
struct Output {
    tail: Mutex<VecDeque<String>>,
    /// The server answers, so prompts reach it and may be in what it prints: that is read and
    /// thrown away.
    started: AtomicBool,
}

impl Output {
    fn add(&self, stream: &str, text: String) {
        if self.started.load(Ordering::SeqCst) {
            return;
        }
        log::debug!(target: "llama-server", "[{stream}] {text}");
        let mut tail = self.tail.lock().unwrap_or_else(|e| e.into_inner());
        if tail.len() >= TAIL_LINES {
            tail.pop_front();
        }
        tail.push_back(text);
    }

    fn tail(&self) -> String {
        let tail = self.tail.lock().unwrap_or_else(|e| e.into_inner());
        tail.iter().map(String::as_str).collect::<Vec<_>>().join("\n")
    }
}

/// What llama-server asks for on every request that can see or change what it holds. Without
/// it any web page could question it about the text typed last. New at each start of this
/// program, and handed over in the environment, since a command line can be read by others.
pub(crate) fn key() -> &'static str {
    static KEY: OnceLock<String> = OnceLock::new();
    KEY.get_or_init(|| {
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).expect("random bytes from the OS");
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    })
}

fn server_args(assets: &Assets, port: u16, full: bool) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        "-m".into(),
        assets.model.clone().into_os_string(),
        "--host".into(),
        "127.0.0.1".into(),
        "--port".into(),
        port.to_string().into(),
        "-ngl".into(),
        "99".into(),
        "-c".into(),
        "2048".into(),
    ];
    if full {
        // Nice-to-have flags that a future llama.cpp may rename or drop.
        args.extend(["-np", "1", "--cache-prompt"].map(OsString::from));
    }
    args
}

fn looks_like_bad_args(tail: &str) -> bool {
    let t = tail.to_ascii_lowercase();
    ["invalid argument", "unknown argument", "unrecognized argument", "unknown option"]
        .iter()
        .any(|needle| t.contains(needle))
}

/// Reads one of the server's output pipes for as long as the server lives. On a thread of its
/// own: a pipe nobody reads fills up, and llama-server then stops in the middle of a request.
fn pump_lines(reader: impl Read + Send + 'static, stream: &'static str, output: Arc<Output>) -> std::io::Result<JoinHandle<()>> {
    std::thread::Builder::new().name(format!("cc-llama-{stream}")).spawn(move || {
        let mut reader = BufReader::new(reader);
        let mut line = Vec::new();
        while reader.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
            output.add(stream, String::from_utf8_lossy(&line).trim_end().to_string());
            line.clear();
        }
    })
}

impl Sidecar {
    /// Spawn `llama-server -m <model> --host 127.0.0.1 --port <port> -ngl 99 -c 2048
    /// -np 1 --cache-prompt` and wait (up to 60 s) for `GET /health` to return 200.
    ///
    /// If the build rejects `-np` / `--cache-prompt` the server is restarted once without
    /// them. What it prints until it answers goes to `log::debug!` (target `llama-server`).
    pub async fn start(assets: &Assets, port: u16) -> anyhow::Result<Sidecar> {
        // A stale server on this port would answer /health and mask our own startup failure.
        TcpListener::bind((Ipv4Addr::LOCALHOST, port))
            .with_context(|| format!("port {port} on 127.0.0.1 is not available"))?;

        match Self::launch(assets, port, true).await {
            Err(e) if e.downcast_ref::<ArgsRejected>().is_some() => {
                log::warn!("{e}\nretrying with core flags only");
                Self::launch(assets, port, false).await
            }
            other => other,
        }
    }

    async fn launch(assets: &Assets, port: u16, full: bool) -> Result<Sidecar> {
        let args = server_args(assets, port, full);
        let mut cmd = Command::new(&assets.server_exe);
        cmd.args(&args)
            .env("LLAMA_API_KEY", key())
            // Not a flag, which a build that does not know it would refuse.
            .env("LLAMA_ARG_CORS_ORIGINS", "localhost")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW

        log::debug!("spawning {} {:?}", assets.server_exe.display(), args);
        // Owned by the Sidecar from here on, so that every early return stops the process.
        let mut server = Sidecar {
            child: cmd.spawn().with_context(|| format!("spawning {}", assets.server_exe.display()))?,
            base_url: format!("http://127.0.0.1:{port}"),
            #[cfg(windows)]
            _job: None,
        };
        #[cfg(windows)]
        {
            let raw = windows::Win32::Foundation::HANDLE(server.child.as_raw_handle());
            server._job = Some(job::kill_on_close(raw).context("assigning llama-server to a job object")?);
        }

        let output: Arc<Output> = Arc::default();
        let mut pumps = Vec::new();
        if let Some(out) = server.child.stdout.take() {
            pumps.push(pump_lines(out, "stdout", output.clone()).context("reading llama-server's output")?);
        }
        if let Some(err) = server.child.stderr.take() {
            pumps.push(pump_lines(err, "stderr", output.clone()).context("reading llama-server's output")?);
        }

        let health_url = format!("{}/health", server.base_url);
        let http = reqwest::Client::builder()
            .no_proxy()
            // Windows takes 2 s to refuse a port nobody listens on, which the server's is at first.
            .connect_timeout(Duration::from_millis(200))
            .timeout(Duration::from_secs(2))
            .build()
            .context("building health-check client")?;

        let deadline = Instant::now() + HEALTH_TIMEOUT;
        loop {
            if let Some(status) = server.child.try_wait().context("polling llama-server")? {
                // The pipes end with the process; read to their ends before quoting them.
                let read_by = Instant::now() + STOP_WAIT;
                while !pumps.iter().all(JoinHandle::is_finished) && Instant::now() < read_by {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                let tail = output.tail();
                if looks_like_bad_args(&tail) {
                    return Err(ArgsRejected(tail).into());
                }
                bail!("llama-server exited during startup ({status}):\n{tail}");
            }
            if let Ok(resp) = http.get(&health_url).send().await {
                if resp.status().as_u16() == 200 {
                    break;
                }
            }
            if Instant::now() >= deadline {
                bail!(
                    "llama-server did not become healthy within {}s:\n{}",
                    HEALTH_TIMEOUT.as_secs(),
                    output.tail()
                );
            }
            tokio::time::sleep(HEALTH_INTERVAL).await;
        }
        output.started.store(true, Ordering::SeqCst);
        log::debug!("llama-server healthy at {}", server.base_url);
        Ok(server)
    }

    /// How the process ended, if it has.
    pub fn exited(&mut self) -> Option<ExitStatus> {
        self.child.try_wait().ok().flatten()
    }

    pub fn base_url(&self) -> String {
        self.base_url.clone()
    }
}

impl Drop for Sidecar {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let t0 = Instant::now();
        while matches!(self.child.try_wait(), Ok(None)) && t0.elapsed() < STOP_WAIT {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_rejected_flags() {
        assert!(looks_like_bad_args("error: invalid argument: --cache-prompt"));
        assert!(looks_like_bad_args("Unknown argument: -np"));
        assert!(!looks_like_bad_args("failed to load model"));
    }

    #[test]
    fn what_a_started_server_prints_is_not_kept() {
        let output = Output::default();
        output.add("stderr", "loading".into());
        output.started.store(true, Ordering::SeqCst);
        output.add("stderr", "prompt: hunter2".into());
        assert_eq!(output.tail(), "loading");
    }

    #[test]
    fn core_args_are_a_prefix_of_full_args() {
        let assets = Assets { server_exe: "llama-server.exe".into(), model: "m.gguf".into() };
        let core = server_args(&assets, 8089, false);
        let full = server_args(&assets, 8089, true);
        assert_eq!(&full[..core.len()], &core[..]);
        assert!(full.iter().any(|a| a == "--cache-prompt"));
        assert!(!core.iter().any(|a| a == "--cache-prompt"));
        assert!(core.iter().any(|a| a == "8089"));
    }
}
