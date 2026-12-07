//! Laya shadow evaluation (docs/routing.md, "Laya shadow mode").
//!
//! With `[routing] laya_shadow = true`, Laya predicts a route beside every
//! request the served router (haiku by default) routes. The prediction runs
//! on its own thread while the served request is dispatched and is written
//! after the served answer is out, so it adds no latency to it, and the
//! served route never reads it. Records hold no prompt or response text: the
//! prompt is a SHA-256 hash, as in the decision log.
//!
//! Three record types share one schema version, each one JSON object a line:
//! `request` (both predictions and what the served request did), `signal`
//! (a later user steer or verifier verdict on one of its decisions) and
//! `replay` (`nectra log shadow-replay` running Laya's start model on a logged
//! disagreement, offline and only when asked).

use crate::{
    cli::{Mode, ProviderArg},
    config::{ClassifierBackend, Config},
    jev::Classification,
    models::Registry,
    router::Decision,
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

pub const SCHEMA_VERSION: u32 = 1;
/// One log file's cap; past it the file rotates to `.1` and older copies
/// shift up, the oldest past `KEEP` deleted. At most (1 + KEEP) x 16 MiB.
const MAX_BYTES: u64 = 16 * 1024 * 1024;
const KEEP: usize = 3;
pub const LOG: &str = "laya-shadow.jsonl";
pub const REPLAY_LOG: &str = "laya-shadow-replay.jsonl";

/// Where the shadow logs live: `<data dir>/nectra/shadow`.
pub fn default_dir() -> Option<PathBuf> {
    dirs::data_local_dir().map(|d| d.join("nectra").join("shadow"))
}

/// Laya's side of a request: what it would have started on, or why it has no
/// answer. `status` is a fixed word, never an error message.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Prediction {
    /// `ok`; `unavailable` (Laya gave no answer: loading, busy, failed);
    /// `no_route` (Laya classified, but no model could take it); `not_ready`
    /// (no answer by the time the request was logged); `failed` (the
    /// prediction thread died).
    pub status: String,
    pub task_kind: Option<String>,
    pub tier: Option<String>,
    pub difficulty: Option<f64>,
    pub confidence: Option<f64>,
    pub role: Option<String>,
    /// The model Laya's route would start on.
    pub model: Option<String>,
    pub provider: Option<String>,
    /// How long the prediction took, on its own thread.
    pub ms: Option<u64>,
}

impl Prediction {
    fn status(status: &str) -> Self {
        Self {
            status: status.into(),
            ..Default::default()
        }
    }
}

/// The served request's start, as the served router chose it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Served {
    pub model: String,
    pub provider: String,
    /// The default route (`routing.default_model`, haiku) chose it.
    pub default_route: bool,
    /// The served classifier: `jev` or `keywords`.
    pub classifier: String,
    pub task_kind: String,
    pub tier: Option<String>,
    pub difficulty: Option<f64>,
}

/// The deployed escalation signals seen while the request ran. User steering
/// after it arrives later, as `signal` records.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Signals {
    /// Attempts that ended in a tool error (fallbacks and retries after one).
    pub failed_turns: u32,
    /// `nectra run --escalate-from MODEL`: the caller's previous attempt failed.
    pub escalate_from: Option<String>,
    /// `--prior-outcome` for that attempt (default `failed_tests`).
    pub prior_outcome: Option<String>,
}

/// Token counts as Nectra knows them (`run`'s `result` event).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Tokens {
    pub input: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub output: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Request {
    pub schema_version: u32,
    /// Always `request`.
    #[serde(rename = "type")]
    pub kind: String,
    /// `s-<16 hex>`, the request's own id.
    pub id: String,
    pub ts: u64,
    /// `run` or `chat`.
    pub source: String,
    /// Hex SHA-256 of the routed prompt; never the text.
    pub prompt_hash: String,
    pub mode: String,
    /// Decision ids of every attempt, first pick first (the decision log's ids).
    pub decisions: Vec<String>,
    pub served: Served,
    pub laya: Prediction,
    /// Laya would start on the served start model. Null without a Laya model.
    pub agree: Option<bool>,
    pub signals: Signals,
    /// The served request's last outcome: `completed`, `tool_error`, `limit`,
    /// `deadline`, or null when it never ran (a routing error, a dry run).
    pub outcome: Option<String>,
    /// The model that gave the last outcome (differs from the start after a fallback).
    pub final_model: Option<String>,
    /// `run`: the whole task (`duration_ms`); chat: from the first route to
    /// the last outcome.
    pub latency_ms: Option<u64>,
    pub attempts: u32,
    /// `attempts - 1` when it ran at all.
    pub retries: u32,
    /// Null where Nectra does not see usage (chat).
    pub usage: Option<Tokens>,
    pub usage_complete: Option<bool>,
    /// API-equivalent USD (`run`'s `cost_usd`).
    pub cost_usd: Option<f64>,
    /// The provider's own figure (Claude Code's `total_cost_usd`).
    pub provider_cost_usd: Option<f64>,
}

/// Something that happened to a logged decision after it was written.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Signal {
    pub schema_version: u32,
    /// Always `signal`.
    #[serde(rename = "type")]
    pub kind: String,
    pub ts: u64,
    /// The decision id it is about (one of a request's `decisions`).
    pub decision: String,
    /// `user_again`, `user_switch_model`, `override` (user steering) or
    /// `verified` (a verifier's verdict, `nectra run --prior-verified`).
    pub signal: String,
    pub verified: Option<bool>,
}

/// One run of Laya's start model on a logged disagreement (`nectra log shadow-replay`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Replay {
    pub schema_version: u32,
    /// Always `replay`.
    #[serde(rename = "type")]
    pub kind: String,
    pub ts: u64,
    /// The request's `id`.
    pub request: String,
    pub prompt_hash: String,
    pub model: String,
    pub outcome: Option<String>,
    pub error_class: Option<String>,
    pub latency_ms: Option<u64>,
    pub usage: Option<Tokens>,
    pub cost_usd: Option<f64>,
    pub exit_code: Option<i32>,
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn tier_name(t: Option<crate::jev::Tier>) -> Option<String> {
    t.map(|t| format!("{t:?}").to_lowercase())
}

/// Said once per process on stderr.
fn say_once(flag: &AtomicBool, what: &str) {
    if !flag.swap(true, Ordering::SeqCst) {
        eprintln!("Nectra: {what}");
    }
}

/// Laya can be loaded here: a model directory with the model in it.
fn installed(cfg: &Config) -> bool {
    crate::laya::model_dir(cfg).is_some_and(|d| d.join("model.onnx").is_file())
}

/// Whether to shadow at all. The flag off costs one comparison and nothing
/// else; on without Laya installed, or with Laya already serving, it does
/// nothing and says why once.
pub fn enabled(cfg: &Config) -> bool {
    static NOT_INSTALLED: AtomicBool = AtomicBool::new(false);
    static SERVING: AtomicBool = AtomicBool::new(false);
    if !cfg.inner.routing.laya_shadow {
        return false;
    }
    if cfg.inner.classifier.backend == ClassifierBackend::Laya {
        say_once(&SERVING, "[routing] laya_shadow is on, but Laya already routes (classifier.backend = \"laya\"), so there is nothing to shadow; no shadow log is written.");
        return false;
    }
    if !installed(cfg) {
        say_once(&NOT_INSTALLED, "[routing] laya_shadow is on, but Laya is not installed (`nectra classifier laya` downloads it); no shadow log is written.");
        return false;
    }
    true
}

/// A request being shadowed: the served side is filled in as it runs, Laya's
/// answer arrives on its own thread, and `write` logs both.
pub struct Shadow {
    pub record: Request,
    started: Instant,
    rx: mpsc::Receiver<Prediction>,
    dir: Option<PathBuf>,
}

impl Shadow {
    /// After the served first pick: starts Laya's prediction on its own
    /// thread and returns at once. `available` is the registry the served
    /// route chose from, so both arms pick among the same models.
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        source: &str,
        prompt: &str,
        previous: Option<&str>,
        cfg: &Config,
        available: &Registry,
        mode: Mode,
        provider: Option<ProviderArg>,
        decision: &Decision,
        decision_id: &str,
        classification: &Classification,
        steer: &crate::table::Steer,
    ) -> Self {
        let (prompt_owned, previous, cfg_owned, registry, steer) = (
            prompt.to_string(),
            previous.map(str::to_string),
            cfg.clone(),
            available.clone(),
            steer.clone(),
        );
        Self::start_with(
            source,
            prompt,
            decision,
            decision_id,
            classification,
            default_dir(),
            move || {
                predict(
                    &prompt_owned,
                    previous.as_deref(),
                    &cfg_owned,
                    &registry,
                    mode,
                    provider,
                    &steer,
                )
            },
        )
    }

    /// `start` with the predictor and log directory given (tests).
    pub fn start_with(
        source: &str,
        prompt: &str,
        decision: &Decision,
        decision_id: &str,
        classification: &Classification,
        dir: Option<PathBuf>,
        predictor: impl FnOnce() -> Prediction + Send + 'static,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        // Counted as inside ONNX Runtime, so exiting mid-prediction is safe.
        let busy = crate::laya::busy();
        std::thread::spawn(move || {
            let _busy = busy;
            let t = Instant::now();
            let mut p = predictor();
            p.ms.get_or_insert(t.elapsed().as_millis() as u64);
            let _ = tx.send(p);
        });
        let hash = crate::decisions::prompt_hash(prompt);
        Self {
            record: Request {
                schema_version: SCHEMA_VERSION,
                kind: "request".into(),
                id: new_id(&hash),
                ts: now(),
                source: source.into(),
                prompt_hash: hash,
                mode: format!("{:?}", decision.mode).to_lowercase(),
                decisions: vec![decision_id.to_string()],
                served: Served {
                    model: decision.model.clone(),
                    provider: decision.provider.clone(),
                    default_route: crate::router::is_default_route(&decision.reason),
                    classifier: classification.classifier.into(),
                    task_kind: decision.task.clone(),
                    tier: tier_name(classification.tier),
                    difficulty: classification.difficulty,
                },
                ..Default::default()
            },
            started: Instant::now(),
            rx,
            dir,
        }
    }

    /// Another attempt of the same request (a fallback or retry).
    pub fn attempt(&mut self, decision_id: &str) {
        if self.record.decisions.last().map(String::as_str) != Some(decision_id) {
            self.record.decisions.push(decision_id.to_string());
        }
    }

    /// An attempt ended: its outcome, and the time since the first route.
    pub fn outcome(&mut self, outcome: crate::decisions::Outcome, model: &str) {
        let word = outcome_word(outcome);
        if word == "tool_error" {
            self.record.signals.failed_turns += 1;
        }
        self.record.outcome = Some(word);
        self.record.final_model = Some(model.to_string());
        self.record.latency_ms = Some(self.started.elapsed().as_millis() as u64);
    }

    /// Logs the request, waiting at most `wait` for Laya's answer (`not_ready`
    /// past it). Call it after the served answer is out. A write failure is
    /// said once and never fails the request.
    pub fn write(mut self, wait: Duration) {
        static WRITE_FAILED: AtomicBool = AtomicBool::new(false);
        let r = &mut self.record;
        r.attempts = r.decisions.len() as u32;
        r.retries = r.attempts.saturating_sub(1);
        if r.outcome.is_none() {
            r.attempts = 0;
            r.retries = 0;
        }
        r.laya = match self.rx.recv_timeout(wait) {
            Ok(p) => p,
            Err(mpsc::RecvTimeoutError::Timeout) => Prediction::status("not_ready"),
            Err(mpsc::RecvTimeoutError::Disconnected) => Prediction::status("failed"),
        };
        r.agree = r.laya.model.as_ref().map(|m| m == &r.served.model);
        let Some(dir) = &self.dir else { return };
        if let Err(e) = append(dir, LOG, &self.record) {
            say_once(
                &WRITE_FAILED,
                &format!("could not write the Laya shadow log: {e:#}"),
            );
        }
    }
}

pub fn outcome_word(outcome: crate::decisions::Outcome) -> String {
    serde_json::to_value(outcome)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

/// A `signal` record: a user steer or verdict on a logged decision. Written
/// only while shadowing is enabled.
pub fn signal(cfg: &Config, decision: &str, signal: &str, verified: Option<bool>) {
    if !enabled(cfg) {
        return;
    }
    if let Some(dir) = default_dir() {
        let _ = signal_in(&dir, decision, signal, verified);
    }
}

pub fn signal_in(dir: &Path, decision: &str, signal: &str, verified: Option<bool>) -> Result<()> {
    append(
        dir,
        LOG,
        &Signal {
            schema_version: SCHEMA_VERSION,
            kind: "signal".into(),
            ts: now(),
            decision: decision.into(),
            signal: signal.into(),
            verified,
        },
    )
}

fn new_id(prompt_hash: &str) -> String {
    let d = crate::decisions::prompt_hash(&format!(
        "{prompt_hash}{:?}{}",
        std::time::SystemTime::now(),
        std::process::id()
    ));
    format!("s-{}", &d[..16])
}

/// What Laya's route would start on: Laya classifies (as `classifier.backend
/// = "laya"` would), then the router picks among the same models, under the
/// same escalation steer as the served route (one signal for both arms).
fn predict(
    prompt: &str,
    previous: Option<&str>,
    cfg: &Config,
    registry: &Registry,
    mode: Mode,
    provider: Option<ProviderArg>,
    steer: &crate::table::Steer,
) -> Prediction {
    let mut cfg = cfg.clone();
    cfg.inner.classifier.backend = ClassifierBackend::Laya;
    let roles =
        crate::policy::claimed_roles(&registry.models, registry.uses_declared_preferences());
    let c = crate::jev::classify_turn(prompt, previous, &cfg, &roles);
    if c.classifier != "laya" {
        return Prediction::status("unavailable");
    }
    let mut p = Prediction {
        status: "ok".into(),
        task_kind: Some(c.task.to_string()),
        tier: tier_name(c.tier),
        difficulty: c.difficulty,
        confidence: c.confidence,
        role: c.role.clone(),
        ..Default::default()
    };
    match crate::router::route_summarized_steered(
        c, prompt, &cfg, registry, mode, provider, None, steer,
    ) {
        Ok((d, _)) => {
            p.model = Some(d.model);
            p.provider = Some(d.provider);
        }
        Err(_) => p.status = "no_route".into(),
    }
    p
}

/// Appends one record as a line, rotating the file past `MAX_BYTES`.
pub fn append(dir: &Path, name: &str, record: &impl Serialize) -> Result<()> {
    append_capped(dir, name, record, MAX_BYTES)
}

fn append_capped(dir: &Path, name: &str, record: &impl Serialize, max: u64) -> Result<()> {
    let mut line = serde_json::to_string(record)?;
    line.push('\n');
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(dir)
        .with_context(|| format!("creating {}", dir.display()))?;
    let path = dir.join(name);
    let size = fs::metadata(&path).map_or(0, |m| m.len());
    if size > 0 && size + line.len() as u64 > max {
        rotate(dir, name);
    }
    let mut options = fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    // One write per record, so concurrent writers' lines don't interleave.
    file.write_all(line.as_bytes())?;
    Ok(())
}

fn rotated(dir: &Path, name: &str, n: usize) -> PathBuf {
    dir.join(format!("{name}.{n}"))
}

fn rotate(dir: &Path, name: &str) {
    let _ = fs::remove_file(rotated(dir, name, KEEP));
    for n in (1..KEEP).rev() {
        let _ = fs::rename(rotated(dir, name, n), rotated(dir, name, n + 1));
    }
    let _ = fs::rename(dir.join(name), rotated(dir, name, 1));
}

/// Every file of a log, oldest first: the rotated copies, then the live one.
pub fn log_files(dir: &Path, name: &str) -> Vec<PathBuf> {
    (1..=KEEP)
        .rev()
        .map(|n| rotated(dir, name, n))
        .chain([dir.join(name)])
        .filter(|p| p.is_file())
        .collect()
}

/// The `request` records in a log's text; other record types and lines that
/// don't parse are skipped.
pub fn requests(text: &str) -> Vec<Request> {
    text.lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| v["type"] == "request")
        .filter_map(|v| serde_json::from_value(v).ok())
        .collect()
}

/// One disagreement to replay on Laya's start model.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Planned {
    pub request: String,
    pub prompt_hash: String,
    pub served_model: String,
    pub laya_model: String,
    pub mode: String,
    /// The prompt's text was found in `--prompts`; without it nothing can run.
    pub prompt_found: bool,
}

/// The disagreements to replay: Laya had a model and it differed from the
/// served start, on a default-route request unless `all`, not yet replayed.
pub fn plan(
    requests: &[Request],
    prompts: &HashMap<String, String>,
    replayed: &HashSet<String>,
    all: bool,
) -> Vec<Planned> {
    let mut seen = HashSet::new();
    requests
        .iter()
        .filter(|r| r.agree == Some(false) && (all || r.served.default_route))
        .filter(|r| !replayed.contains(&r.id) && seen.insert(r.id.clone()))
        .filter_map(|r| {
            Some(Planned {
                request: r.id.clone(),
                prompt_hash: r.prompt_hash.clone(),
                served_model: r.served.model.clone(),
                laya_model: r.laya.model.clone()?,
                mode: r.mode.clone(),
                prompt_found: prompts.contains_key(&r.prompt_hash),
            })
        })
        .collect()
}

/// `--prompts FILE`: the operator's own copy of the prompts, one per line as
/// a JSON string or `{"prompt": "..."}`, keyed by their hash. The shadow log
/// never holds text, so a replay needs this.
pub fn read_prompts(text: &str) -> Result<HashMap<String, String>> {
    let mut out = HashMap::new();
    for (i, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let v: serde_json::Value =
            serde_json::from_str(line).with_context(|| format!("line {}", i + 1))?;
        let text = match &v {
            serde_json::Value::String(s) => s.clone(),
            _ => v["prompt"]
                .as_str()
                .with_context(|| {
                    format!("line {}: expected a string or {{\"prompt\": ...}}", i + 1)
                })?
                .to_string(),
        };
        out.insert(crate::decisions::prompt_hash(&text), text);
    }
    Ok(out)
}

/// Requests already replayed, from the replay log.
pub fn replayed(text: &str) -> HashSet<String> {
    text.lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| v["type"] == "replay" && !inconclusive(v["error_class"].as_str()))
        .filter_map(|v| v["request"].as_str().map(str::to_string))
        .collect()
}

/// A replay that ended for a reason that says nothing about the model (a
/// limit, a missing CLI, a cancel): it is not an outcome and may run again.
pub fn inconclusive(error_class: Option<&str>) -> bool {
    matches!(
        error_class,
        Some(
            "rate_limited"
                | "harness_error"
                | "cancelled"
                | "auth"
                | "model_unavailable"
                | "no_model"
                | "ladder_limit"
                | "no_result"
        )
    )
}

/// Reads `run --events jsonl` output into a replay record.
pub fn replay_record(
    p: &Planned,
    events: &str,
    exit_code: Option<i32>,
    elapsed: Duration,
) -> Replay {
    let result = events
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .rfind(|v| v["type"] == "result");
    let mut r = Replay {
        schema_version: SCHEMA_VERSION,
        kind: "replay".into(),
        ts: now(),
        request: p.request.clone(),
        prompt_hash: p.prompt_hash.clone(),
        model: p.laya_model.clone(),
        exit_code,
        latency_ms: Some(elapsed.as_millis() as u64),
        ..Default::default()
    };
    if let Some(v) = result {
        let error = v["is_error"].as_bool().unwrap_or(true);
        r.error_class = v["error_class"].as_str().map(str::to_string);
        r.outcome = Some(
            match (error, r.error_class.as_deref()) {
                (false, _) => "completed",
                (true, Some("rate_limited" | "limit")) => "limit",
                (true, Some("deadline")) => "deadline",
                _ => "tool_error",
            }
            .into(),
        );
        r.latency_ms = v["duration_ms"].as_u64().or(r.latency_ms);
        r.cost_usd = v["cost_usd"].as_f64();
        r.usage = tokens(&v["usage"]);
    } else {
        // The run ended without a result (it crashed): not an outcome, planned again.
        r.error_class = Some("no_result".into());
        r.latency_ms = None;
    }
    r
}

/// `nectra log shadow-replay`.
#[derive(Debug, Clone, Default)]
pub struct ReplayOptions {
    pub execute: bool,
    pub prompts: Option<PathBuf>,
    pub dir: Option<PathBuf>,
    pub all: bool,
    pub limit: Option<usize>,
    /// `--config`, passed on to each `nectra run`.
    pub config: Option<PathBuf>,
}

fn read_all(dir: &Path, name: &str) -> Result<String> {
    let mut text = String::new();
    for f in log_files(dir, name) {
        let bytes = fs::read(&f).with_context(|| format!("reading {}", f.display()))?;
        text.push_str(&String::from_utf8_lossy(&bytes));
        text.push('\n');
    }
    Ok(text)
}

/// Prints the replay plan as JSON lines (no prompt text), and with `execute`
/// runs it, one `nectra run` per disagreement, appending each to the replay log.
pub fn replay_command(o: &ReplayOptions) -> Result<i32> {
    let dir = o
        .dir
        .clone()
        .or_else(default_dir)
        .context("no data directory for the shadow log")?;
    let requests = requests(&read_all(&dir, LOG)?);
    let done = replayed(&read_all(&dir, REPLAY_LOG)?);
    let prompts = match &o.prompts {
        Some(path) => read_prompts(
            &fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?,
        )?,
        None if o.execute => {
            anyhow::bail!("--execute needs --prompts FILE: the shadow log holds only prompt hashes")
        }
        None => HashMap::new(),
    };
    let mut planned = plan(&requests, &prompts, &done, o.all);
    if let Some(limit) = o.limit {
        // The limit counts runnable requests: those with a prompt come first.
        planned.sort_by_key(|p| !p.prompt_found);
        planned.truncate(limit);
    }
    let runnable = planned.iter().filter(|p| p.prompt_found).count();
    eprintln!(
        "{} requests logged, {} disagreements to replay ({} already replayed), {} with a prompt{}",
        requests.len(),
        planned.len(),
        done.len(),
        runnable,
        if o.execute {
            ""
        } else {
            "; dry run: nothing runs without --execute"
        }
    );
    let exe = std::env::current_exe()?;
    for p in &planned {
        if !o.execute || !p.prompt_found {
            println!("{}", serde_json::to_string(p)?);
            continue;
        }
        let mut cmd = std::process::Command::new(&exe);
        if let Some(config) = &o.config {
            cmd.arg("--config").arg(config);
        }
        cmd.args(["run", "--events", "jsonl", "--no-session", "--stdin"])
            .args(["--model", &p.laya_model, "--mode", &p.mode])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped());
        let t = Instant::now();
        let mut child = cmd.spawn().context("starting nectra run")?;
        let prompt = prompts[&p.prompt_hash].clone();
        let mut stdin = child.stdin.take().context("no stdin")?;
        let writer = std::thread::spawn(move || stdin.write_all(prompt.as_bytes()));
        let out = child.wait_with_output()?;
        let _ = writer.join();
        let record = replay_record(
            p,
            &String::from_utf8_lossy(&out.stdout),
            out.status.code(),
            t.elapsed(),
        );
        append(&dir, REPLAY_LOG, &record)?;
        println!("{}", serde_json::to_string(&record)?);
    }
    Ok(0)
}

/// Token counts from a `result` event's `usage`.
pub fn tokens(usage: &serde_json::Value) -> Option<Tokens> {
    usage.is_object().then(|| Tokens {
        input: usage["input"].as_u64().unwrap_or(0),
        cache_read: usage["cache_read"].as_u64().unwrap_or(0),
        cache_write: usage["cache_write"].as_u64().unwrap_or(0),
        output: usage["output"].as_u64().unwrap_or(0),
    })
}

#[cfg(test)]
mod tests;
