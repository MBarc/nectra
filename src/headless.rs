//! `nectra run --events jsonl`: one routed task, unattended, reported as a
//! versioned stream of JSON lines on stdout. The contract is docs/headless.md.
use crate::{
    cli::Cli,
    config::Config,
    executor::{self, CancellationToken, ProviderSession},
    models::Registry,
    redact,
    router::{self, Decision},
    usage,
};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// Bumped on any incompatible change to an event's shape.
pub const VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum Events {
    Jsonl,
}

/// `--cell`: a known task kind and tier, `KIND:TIER`.
fn parse_cell(s: &str) -> Result<String, String> {
    let (k, t) = s.split_once(':').ok_or("expected KIND:TIER")?;
    if !crate::table::KINDS.contains(&k) {
        return Err(format!(
            "unknown kind {k} (known: {})",
            crate::table::KINDS.join(", ")
        ));
    }
    if crate::jev::Tier::parse(t).is_none() {
        return Err(format!("unknown tier {t} (simple, normal, demanding)"));
    }
    Ok(s.to_string())
}

#[derive(Debug, Clone, Default, clap::Args)]
pub struct Args {
    /// Run unattended and report as JSON lines on stdout (docs/headless.md).
    #[arg(long, value_enum)]
    pub events: Option<Events>,
    /// Continue a session from an earlier result event's `session_id`.
    #[arg(long, requires = "events", conflicts_with = "no_session")]
    pub resume: Option<String>,
    /// Stop the task once its API-equivalent cost passes this many USD.
    #[arg(long, requires = "events", value_parser = positive)]
    pub max_cost_usd: Option<f64>,
    /// Stop the task after this long: seconds, or with an s, m or h suffix.
    #[arg(long, requires = "events", value_parser = duration)]
    pub deadline: Option<Duration>,
    /// Write no session record or cooldown state; the task can't be resumed.
    #[arg(long, requires = "events")]
    pub no_session: bool,
    /// Keep session records and cooldowns here instead of the user data directory.
    #[arg(long, requires = "events")]
    pub state_dir: Option<PathBuf>,
    /// Give the agent exactly these MCP servers (standard `mcpServers` JSON).
    #[arg(long, requires = "events")]
    pub mcp_config: Option<PathBuf>,
    /// Don't share MCP servers between the provider CLIs' own configs.
    #[arg(long, requires = "events")]
    pub no_mcp_share: bool,
    /// Answer many tasks in one process: one JSON request per line on stdin,
    /// `{"prompt": "..."}`, each answered with its events. Laya loads once.
    #[arg(long, requires = "events", conflicts_with = "resume")]
    pub serve: bool,
    /// Answers only: no tools, files or shell, held by each CLI's own flags.
    /// Only Claude and Ollama models can be held to that; others are refused.
    #[arg(long, requires = "events", conflicts_with_all = ["resume", "mcp_config"])]
    pub no_tools: bool,
    /// The caller's last attempt failed on this model (its tests failed, or the
    /// tool errored): start one rung above it on the task's table ladder.
    #[arg(long, requires = "events", value_name = "MODEL", conflicts_with_all = ["resume", "serve"])]
    pub escalate_from: Option<String>,
    /// Escalations this task has taken, this one included; the cap is
    /// `[routing] max_escalations`.
    #[arg(long, requires = "escalate_from", value_parser = clap::value_parser!(u32).range(1..))]
    pub escalation: Option<u32>,
    /// Models the task already tried (repeatable); never picked again. The
    /// `--escalate-from` model counts as tried.
    #[arg(long, requires = "escalate_from", value_name = "MODEL")]
    pub attempted: Vec<String>,
    /// The ladder the task's first pick came from, as `KIND:TIER`; the retry
    /// climbs that ladder even if the prompt now classifies elsewhere.
    #[arg(long, requires = "escalate_from", value_name = "KIND:TIER", value_parser = parse_cell)]
    pub cell: Option<String>,
    /// The failed attempt's decision id (from its `route` event), so the log
    /// links its outcome to this run's decision.
    #[arg(long, requires = "escalate_from", value_name = "ID")]
    pub prior_decision: Option<String>,
    /// What the caller's verifier said about the failed attempt; recorded on
    /// that decision. Never inferred: without it `verified` stays null.
    #[arg(long, requires = "prior_decision", value_name = "BOOL")]
    pub prior_verified: Option<bool>,
    /// How the failed attempt ended (default failed-tests).
    #[arg(long, requires = "prior_decision", value_enum)]
    pub prior_outcome: Option<crate::decisions::Outcome>,
}

fn positive(s: &str) -> Result<f64, String> {
    match s.parse::<f64>() {
        Ok(v) if v.is_finite() && v > 0.0 => Ok(v),
        _ => Err("expected a positive number".into()),
    }
}
fn duration(s: &str) -> Result<Duration, String> {
    let (n, unit) = match s.find(|c: char| !c.is_ascii_digit()) {
        Some(i) => s.split_at(i),
        None => (s, "s"),
    };
    let scale = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        _ => return Err("expected seconds, or a number with s, m or h".into()),
    };
    match n.parse::<u64>() {
        Ok(n) if n > 0 => Ok(Duration::from_secs(n * scale)),
        _ => Err("expected a positive whole number".into()),
    }
}

/// The task's cost passed `--max-cost-usd`.
#[derive(Debug)]
struct CostLimit(f64);
impl std::fmt::Display for CostLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "cost limit of ${} reached; the agent was stopped",
            self.0
        )
    }
}
impl std::error::Error for CostLimit {}

/// What `--resume` needs to continue a task: kept as `<state>/runs/<id>.json`.
#[derive(Debug, Serialize, Deserialize)]
struct Record {
    v: u32,
    id: String,
    model: String,
    provider: String,
    runtime: String,
    provider_session_id: String,
    cwd: PathBuf,
}
fn record_path(dir: &Path, id: &str) -> Result<PathBuf> {
    // The id comes from the caller and names a file: no path tricks.
    if id.is_empty() || id.len() > 64 || !id.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
        bail!("not a Nectra session id: {id}");
    }
    Ok(dir.join("runs").join(format!("{id}.json")))
}

/// One model call's tokens as `usage` reports them. `cache_write` includes
/// `cache_write_5m`, the part Claude wrote at its 5-minute rate, and
/// `cache_write_1h`, the part at the `cache_write` rate; a write the provider
/// gave no rate for is in neither, and has no price.
#[derive(Debug, Default, Clone, Copy, Serialize, PartialEq, Eq)]
struct Usage {
    input: u64,
    cache_read: u64,
    cache_write: u64,
    cache_write_5m: u64,
    #[serde(skip)]
    cache_write_1h: u64,
    output: u64,
}
impl Usage {
    fn fields(&mut self) -> [&mut u64; 6] {
        [
            &mut self.input,
            &mut self.cache_read,
            &mut self.cache_write,
            &mut self.cache_write_5m,
            &mut self.cache_write_1h,
            &mut self.output,
        ]
    }
    fn add(&mut self, mut o: Usage) {
        for (a, b) in self.fields().into_iter().zip(o.fields()) {
            *a += *b;
        }
    }
    /// The growth from `before` to these running totals.
    fn since(mut self, mut before: Usage) -> Usage {
        for (a, b) in self.fields().into_iter().zip(before.fields()) {
            *a = a.saturating_sub(*b);
        }
        self
    }
    /// Field by field, the larger. A provider's counters for a call only grow,
    /// so a repeated or stale snapshot never lowers what was counted.
    fn max(&mut self, mut o: Usage) {
        for (a, b) in self.fields().into_iter().zip(o.fields()) {
            *a = (*a).max(*b);
        }
    }
    /// USD at `model`'s own price; None when it has none, or when some write's
    /// rate is unknown.
    fn cost(&self, model: &str) -> Option<f64> {
        let unknown = self.cache_write > self.cache_write_5m + self.cache_write_1h;
        self.ceiling(model).filter(|_| !unknown)
    }
    /// The cost with writes of unknown rate at the dearer `cache_write` rate:
    /// what the cost guard holds against its limit.
    fn ceiling(&self, model: &str) -> Option<f64> {
        let [input, read, write_1h, output] = usage::price(model)?;
        let write_5m = usage::price_cache_write_5m(model)?;
        let n = |v: u64| v as f64;
        Some(
            (n(self.input) * input
                + n(self.cache_read) * read
                + n(self.cache_write.saturating_sub(self.cache_write_5m)) * write_1h
                + n(self.cache_write_5m) * write_5m
                + n(self.output) * output)
                / 1e6,
        )
    }
}

/// Claude's usage object. A write outside the TTL split has no known rate.
fn claude_usage(u: &Value) -> Usage {
    let n = |k: &str| u[k].as_u64().unwrap_or(0);
    let split = &u["cache_creation"];
    let (m5, h1) = (
        split["ephemeral_5m_input_tokens"].as_u64().unwrap_or(0),
        split["ephemeral_1h_input_tokens"].as_u64().unwrap_or(0),
    );
    Usage {
        input: n("input_tokens"),
        cache_read: n("cache_read_input_tokens"),
        cache_write: n("cache_creation_input_tokens").max(m5 + h1),
        cache_write_5m: m5,
        cache_write_1h: h1,
        output: n("output_tokens"),
    }
}

/// Codex's usage object, whose input includes cached input.
fn codex_usage(u: &Value) -> Usage {
    let n = |k: &str| u[k].as_u64().unwrap_or(0);
    Usage {
        input: n("input_tokens").saturating_sub(n("cached_input_tokens")),
        cache_read: n("cached_input_tokens"),
        cache_write: n("cache_write_input_tokens"),
        cache_write_5m: 0,
        // Codex has one cache-write rate, `cache_write`.
        cache_write_1h: n("cache_write_input_tokens"),
        output: n("output_tokens"),
    }
}

/// agy's usage object, and whether every field is known. Thinking tokens
/// are billed as output, so they join it. Whether `input_tokens` already holds
/// the cached part is not documented (every sample so far had none), so a
/// call with cached or thinking tokens is not claimed complete.
fn agy_usage(u: &Value) -> (Usage, bool) {
    let n = |k: &str| u[k].as_u64().unwrap_or(0);
    let usage = Usage {
        input: n("input_tokens"),
        cache_read: n("cache_read_tokens"),
        output: n("output_tokens") + n("thinking_tokens"),
        ..Usage::default()
    };
    (
        usage,
        n("cache_read_tokens") == 0 && n("thinking_tokens") == 0,
    )
}

/// One model call (Claude), log record (Codex) or per-model total (Gemini).
/// `complete` is false when the provider never gave the call's final count.
struct Call {
    routed: String,
    provider: String,
    model: String,
    tokens: Usage,
    complete: bool,
}

/// Codex's own log of the thread. Codex reports usage on `turn.completed`
/// only, as the thread's running total, so a resumed thread would count its
/// history again and an interrupted turn would count nothing. Its log
/// (rollout) has the running total after every model call, which gives each
/// call's tokens as they happen.
#[derive(Default)]
struct Rollout {
    /// Empty until a new thread's `thread.started`; None when Codex keeps no log.
    thread: Option<String>,
    path: Option<PathBuf>,
    read: u64,
    looked: Option<Instant>,
    /// The last running total read; on a resumed thread, at first the history's.
    total: Usage,
    model: Option<String>,
    /// The running total before this attempt is known: zero on a new thread,
    /// read from the log before a resumed one starts. Without it nothing is
    /// counted from the log, which would include the thread's history.
    based: bool,
}
impl Rollout {
    /// The model this attempt's calls are charged to: the one its own
    /// `turn_context` names; without a log, the one Nectra launched Codex with.
    /// A log that hasn't named one leaves it unknown, and so unpriced.
    fn answering(&self, d: &Decision) -> String {
        match (&self.model, &self.thread) {
            (Some(model), _) => model.clone(),
            (None, None) => d.model.clone(),
            (None, Some(_)) => "unknown".into(),
        }
    }
}

/// Token usage as the providers report it, per call. Claude's result
/// `modelUsage` adds up the whole session on a resumed one, so Claude is
/// counted from each message's own usage instead.
#[derive(Default)]
struct Ledger {
    calls: Vec<Call>,
    /// Claude: each message id's call, and the message each stream (the main
    /// agent, or a subagent under its tool use id) is in.
    claude: HashMap<String, usize>,
    streams: HashMap<String, usize>,
    /// This attempt: the agent may have done paid work, and the provider's
    /// final word on it (Claude's result, Codex's or Gemini's count).
    worked: bool,
    reported: Option<Usage>,
    resumed: bool,
    /// The provider refused the attempt before any work (a usage limit, a
    /// sign-in or an unavailable model), so it cost nothing.
    rejected: bool,
    rollout: Rollout,
    /// agy: model calls counted from this attempt's steps.
    steps: usize,
    /// Stable agy step identities already charged in this attempt. Providers
    /// may repeat DONE updates or replay them when a conversation resumes.
    agy_steps: HashSet<String>,
    /// Claude Code's own `total_cost_usd`, for cross-checking: on a resumed
    /// session it covers the whole session.
    provider_cost: Option<f64>,
}
impl Ledger {
    /// A new attempt on `d`. `thread` is a resumed Codex thread, whose log so
    /// far is history; `logged` says whether Codex keeps a log at all.
    fn begin(&mut self, d: &Decision, thread: Option<&str>, logged: bool) {
        self.worked = false;
        self.reported = None;
        self.resumed = thread.is_some();
        self.rejected = false;
        self.rollout = Rollout::default();
        self.steps = 0;
        self.agy_steps.clear();
        self.rollout.based = thread.is_none();
        if d.runtime == "codex" && logged {
            self.rollout.thread = Some(thread.unwrap_or_default().to_string());
            if thread.is_some() {
                self.rollout.based = self.read_rollout(d, false);
            }
        }
    }
    fn call(&mut self, d: &Decision, model: &str, tokens: Usage, complete: bool) -> usize {
        self.calls.push(Call {
            routed: d.model.clone(),
            provider: d.provider.clone(),
            model: model.to_string(),
            tokens,
            complete,
        });
        self.calls.len() - 1
    }
    fn observe(&mut self, d: &Decision, event: &Value) {
        let kind = event["type"].as_str().unwrap_or("");
        match d.runtime.as_str() {
            "claude" => self.claude(d, event),
            "codex" => {
                match kind {
                    "thread.started" if self.rollout.thread.as_deref() == Some("") => {
                        self.rollout.thread = event["thread_id"].as_str().map(String::from);
                    }
                    // A started turn has called the model.
                    "turn.started" | "item.started" | "item.completed" => self.worked = true,
                    "turn.completed" => self.reported = Some(codex_usage(&event["usage"])),
                    _ => {}
                }
                self.read_rollout(d, true);
            }
            // agy's `result` usage is the conversation's running total, so a
            // resumed turn would count its history again: each step's own
            // usage is counted instead.
            "agy" => match event["event"].as_str().unwrap_or("") {
                "step_update" => {
                    let step = &event["step_update"];
                    if matches!(step["step_type"].as_str(), Some("agent_response" | "tool")) {
                        self.worked = true;
                    }
                    if step["state"] == "DONE" && step["usage"].is_object() {
                        if let Some(index) = step["step_index"].as_u64() {
                            let conversation = step["conversation_id"]
                                .as_str()
                                .or_else(|| event["conversation_id"].as_str())
                                .unwrap_or("");
                            let identity = format!("{conversation}:{index}");
                            if !self.agy_steps.insert(identity) {
                                return;
                            }
                        }
                        let (t, complete) = agy_usage(&step["usage"]);
                        self.call(d, &d.model, t, complete);
                        self.steps += 1;
                    }
                }
                "result" => {
                    let r = &event["result"];
                    if self.steps == 0 && !self.resumed && r["usage"].is_object() {
                        let (t, complete) = agy_usage(&r["usage"]);
                        if t != Usage::default() {
                            self.call(d, &d.model, t, complete);
                            self.steps += 1;
                        }
                    }
                    if self.steps > 0 {
                        self.reported = Some(Usage::default());
                    }
                }
                _ => {}
            },
            "gemini" => match kind {
                "result" => {
                    let models = event["stats"]["models"].as_object();
                    for (model, u) in models.into_iter().flatten() {
                        let n = |k: &str| u[k].as_u64().unwrap_or(0);
                        let t = Usage {
                            input: n("input"),
                            cache_read: n("cached"),
                            output: n("output_tokens"),
                            ..Usage::default()
                        };
                        // Gemini's stream stats leave out thinking tokens.
                        self.call(d, model, t, false);
                    }
                    // A result without per-model stats is no count at all.
                    match models.is_some_and(|m| !m.is_empty()) {
                        true => self.reported = Some(Usage::default()),
                        false => self.worked = true,
                    }
                }
                "init" => {}
                _ => self.worked = true,
            },
            _ => {}
        }
    }
    fn claude(&mut self, d: &Decision, event: &Value) {
        // A subagent's messages stream under its tool use id.
        let stream = event["parent_tool_use_id"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let snapshot = |ledger: &mut Ledger, m: &Value, stopped: bool| -> Option<usize> {
            let id = m["id"].as_str()?.to_string();
            let index = match ledger.claude.get(&id) {
                Some(&i) => i,
                None => {
                    let model = m["model"].as_str().unwrap_or("unknown");
                    let i = ledger.call(d, model, Usage::default(), false);
                    ledger.claude.insert(id, i);
                    i
                }
            };
            let call = &mut ledger.calls[index];
            call.tokens.max(claude_usage(&m["usage"]));
            call.complete |= stopped;
            Some(index)
        };
        match event["type"].as_str() {
            Some("stream_event") => {
                let e = &event["event"];
                match e["type"].as_str() {
                    Some("message_start") => {
                        if let Some(i) = snapshot(self, &e["message"], false) {
                            self.streams.insert(stream, i);
                        }
                    }
                    // A delta's counts are running totals for its stream's message.
                    Some(kind @ ("message_delta" | "message_stop")) => {
                        if let Some(&i) = self.streams.get(&stream) {
                            let call = &mut self.calls[i];
                            call.tokens.max(claude_usage(&e["usage"]));
                            call.complete |=
                                kind == "message_stop" || !e["delta"]["stop_reason"].is_null();
                        }
                    }
                    _ => {}
                }
            }
            Some("result") => {
                self.reported = Some(Usage::default());
                if let Some(cost) = event["total_cost_usd"].as_f64() {
                    *self.provider_cost.get_or_insert(0.0) += cost;
                }
            }
            // Once the session has started, a request may be in flight.
            Some("system") => self.worked = true,
            // Whole messages, which also cover calls whose raw stream isn't
            // forwarded (a subagent's); final once they carry a stop reason.
            Some("assistant") => {
                let m = &event["message"];
                snapshot(self, m, !m["stop_reason"].is_null());
            }
            _ => {}
        }
    }
    /// Counts the calls Codex has logged since the last read. With `count`
    /// false, only takes the running total so far as the baseline. Whether
    /// the log was read.
    fn read_rollout(&mut self, d: &Decision, count: bool) -> bool {
        use std::io::{Read, Seek};
        let r = &mut self.rollout;
        let Some(thread) = r.thread.as_deref().filter(|t| !t.is_empty()) else {
            return false;
        };
        if count && !r.based {
            return false;
        }
        if r.path.is_none() {
            // Codex writes the log as the thread starts; look at most every 2 s.
            if r.looked
                .is_some_and(|t| t.elapsed() < Duration::from_secs(2))
            {
                return false;
            }
            r.looked = Some(Instant::now());
            r.path = usage::codex_rollout(thread);
        }
        let Some(path) = &r.path else { return false };
        let mut text = vec![];
        let read = std::fs::File::open(path).and_then(|mut f| {
            f.seek(std::io::SeekFrom::Start(r.read))?;
            f.read_to_end(&mut text)
        });
        // Only whole lines; a line still being written is read next time.
        let end = match (read, text.iter().rposition(|&b| b == b'\n')) {
            (Err(_), _) => return false,
            // A baseline is the whole history so far: a record cut short means it isn't.
            (Ok(_), end) if !count && end.map_or(0, |e| e + 1) != text.len() => return false,
            (Ok(_), Some(end)) => end,
            (Ok(_), None) => return true,
        };
        r.read += end as u64 + 1;
        let mut found = vec![];
        for line in text[..end].split(|&b| b == b'\n') {
            let Ok(entry) = serde_json::from_slice::<Value>(line) else {
                // Nor is a baseline with a record that can't be read.
                if !count && !line.trim_ascii().is_empty() {
                    return false;
                }
                continue;
            };
            let p = &entry["payload"];
            // The model history ran on says nothing of what answers now.
            if count && entry["type"] == "turn_context" {
                r.model = p["model"].as_str().map(String::from).or(r.model.take());
            }
            let total = &p["info"]["total_token_usage"];
            if p["type"] != "token_count" || total.is_null() {
                continue;
            }
            let total = codex_usage(total);
            let call = total.since(r.total);
            r.total = total;
            if count && call != Usage::default() {
                found.push((r.answering(d), call));
            }
        }
        self.worked |= !found.is_empty();
        for (model, call) in found {
            self.call(d, &model, call, true);
        }
        true
    }
    /// The attempt on `d` ended: reads what Codex logged last, and marks paid
    /// work whose count never arrived.
    fn finish(&mut self, d: &Decision) {
        match d.runtime.as_str() {
            "codex" => {
                self.rollout.looked = None;
                self.read_rollout(d, true);
                // `turn.completed` has the thread's running total. From a known
                // baseline, what the log hasn't shown of it (its tail, or all of
                // it without a log) is the rest of this turn.
                if let Some(u) = self.reported.filter(|_| self.rollout.based) {
                    let rest = u.since(self.rollout.total);
                    if rest != Usage::default() {
                        let model = self.rollout.answering(d);
                        self.call(d, &model, rest, true);
                    }
                    return;
                }
            }
            // Claude's result, and Gemini's stats, are the provider's final word.
            _ => {
                if self.reported.is_some() {
                    return;
                }
            }
        }
        if (self.worked || self.reported.is_some()) && !self.rejected {
            let model = self.rollout.answering(d);
            self.call(d, &model, Usage::default(), false);
        }
    }
    /// Per (routed model, reporting model), in first-seen order: tokens, and
    /// whether every call's final count arrived.
    fn models(&self) -> Vec<(&Call, Usage, bool)> {
        let mut out: Vec<(&Call, Usage, bool)> = vec![];
        for c in &self.calls {
            match out
                .iter_mut()
                .find(|(o, ..)| o.routed == c.routed && o.model == c.model)
            {
                Some((_, t, complete)) => {
                    t.add(c.tokens);
                    *complete &= c.complete;
                }
                None => out.push((c, c.tokens, c.complete)),
            }
        }
        out
    }
    /// The priced part of the cost (writes of unknown rate at the dearer one),
    /// and whether it is exact: every model with tokens has its own price and
    /// every write its rate.
    fn cost(&self) -> (f64, bool) {
        self.models()
            .iter()
            .fold((0.0, true), |(sum, all), (c, t, _)| {
                match t.ceiling(&c.model) {
                    Some(cost) => (sum + cost, all && t.cost(&c.model).is_some()),
                    None => (sum, all && *t == Usage::default()),
                }
            })
    }
}

/// Writes one event, every string in it with credentials masked.
fn emit(kind: &str, mut fields: Value) -> Result<()> {
    fn mask(v: &mut Value) {
        match v {
            Value::String(s) => *s = redact::redact(s),
            Value::Array(items) => items.iter_mut().for_each(mask),
            Value::Object(map) => map.values_mut().for_each(mask),
            _ => {}
        }
    }
    mask(&mut fields);
    fields["v"] = json!(VERSION);
    fields["type"] = json!(kind);
    let mut out = std::io::stdout().lock();
    writeln!(out, "{fields}")?;
    out.flush()?;
    Ok(())
}

/// The tool start/end events a provider event carries, as (phase, name, id).
fn tools(runtime: &str, event: &Value, names: &mut HashMap<String, String>) -> Vec<Value> {
    let s = |v: &Value| v.as_str().unwrap_or_default().to_string();
    let mut found = vec![];
    match (runtime, event["type"].as_str().unwrap_or("")) {
        ("claude", kind @ ("assistant" | "user")) => {
            for block in event["message"]["content"].as_array().into_iter().flatten() {
                match (kind, block["type"].as_str()) {
                    ("assistant", Some("tool_use")) => {
                        names.insert(s(&block["id"]), s(&block["name"]));
                        found.push(json!({"phase":"start","name":block["name"],"id":block["id"]}));
                    }
                    ("user", Some("tool_result")) => {
                        let id = s(&block["tool_use_id"]);
                        found.push(json!({"phase":"end","name":names.get(&id),"id":id,
                            "is_error":block["is_error"].as_bool().unwrap_or(false)}));
                    }
                    _ => {}
                }
            }
        }
        ("codex", kind @ ("item.started" | "item.completed")) => {
            let item = &event["item"];
            if !matches!(
                item["type"].as_str(),
                Some("agent_message" | "reasoning") | None
            ) {
                let phase = if kind == "item.started" {
                    "start"
                } else {
                    "end"
                };
                found.push(json!({"phase":phase,"name":item["type"],"id":item["id"]}));
            }
        }
        ("agy", _) => {
            let step = &event["step_update"];
            if event["event"] == "step_update" && step["step_type"] == "tool" {
                // Steps have an index, not a tool id.
                let id = step["step_index"].to_string();
                match step["state"].as_str() {
                    Some("ACTIVE") => {
                        names.insert(id.clone(), s(&step["tool_name"]));
                        found.push(json!({"phase":"start","name":step["tool_name"],"id":id}));
                    }
                    Some("DONE") => found.push(
                        json!({"phase":"end","name":names.get(&id),"id":id,"is_error":false}),
                    ),
                    _ => {}
                }
            }
        }
        ("gemini", "tool_use") => {
            names.insert(s(&event["tool_id"]), s(&event["tool_name"]));
            found.push(json!({"phase":"start","name":event["tool_name"],"id":event["tool_id"]}));
        }
        ("gemini", "tool_result") => {
            let id = s(&event["tool_id"]);
            found.push(json!({"phase":"end","name":names.get(&id),"id":id,
                "is_error":event["status"] == "error"}));
        }
        _ => {}
    }
    found
}

/// The error class of a failed attempt, and whether another model may take it.
fn classify(error: &anyhow::Error, cancel: &CancellationToken) -> (&'static str, bool) {
    if cancel.is_cancelled() {
        return ("cancelled", false);
    }
    if error.is::<CostLimit>() {
        return ("cost_limit", false);
    }
    if error.is::<executor::DeadlineExceeded>() {
        return ("deadline", false);
    }
    if let Some(e) = error.downcast_ref::<crate::access::ModelUnavailable>() {
        return ("model_unavailable", e.safe_to_retry);
    }
    if let Some(e) = error.downcast_ref::<executor::AuthenticationRequired>() {
        return ("auth", e.safe_to_retry);
    }
    if let Some(e) = error.downcast_ref::<crate::limits::RateLimited>() {
        return ("rate_limited", e.safe_to_retry);
    }
    if let Some(e) = error.downcast_ref::<crate::ollama::Unavailable>() {
        return ("model_unavailable", e.safe_to_retry);
    }
    ("agent_error", false)
}
/// Nectra's own failures exit 1, like any other Nectra error; the agent's 3.
fn exit_code(class: Option<&str>) -> i32 {
    match class {
        None => 0,
        Some("harness_error" | "no_model" | "ladder_limit") => 1,
        Some("cost_limit" | "deadline") => 4,
        Some("cancelled") => 130,
        Some(_) => 3,
    }
}

#[cfg(unix)]
static TERM: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// The turn SIGTERM cancels; none between `--serve` tasks.
#[cfg(unix)]
static TURN: std::sync::Mutex<Option<CancellationToken>> = std::sync::Mutex::new(None);

/// On Unix, SIGTERM (systemd stopping the unit) cancels the turn like Ctrl+C,
/// which stops the provider's whole process group. Between tasks it exits.
#[cfg(unix)]
fn cancel_on_sigterm(token: &CancellationToken) {
    use std::sync::atomic::Ordering;
    *TURN.lock().unwrap_or_else(|e| e.into_inner()) = Some(token.clone());
    static WATCH: std::sync::Once = std::sync::Once::new();
    WATCH.call_once(|| {
        extern "C" fn handle(_: libc::c_int) {
            TERM.store(true, Ordering::SeqCst);
        }
        // SAFETY: the handler only stores to an atomic, which is async-signal-safe.
        unsafe {
            libc::signal(libc::SIGTERM, handle as *const () as libc::sighandler_t);
        }
        std::thread::spawn(|| loop {
            if TERM.load(Ordering::SeqCst) {
                match TURN.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    Some(token) => token.cancel(),
                    None => crate::laya::exit(143),
                }
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        });
    });
}

fn terminated() -> bool {
    #[cfg(unix)]
    return TERM.load(std::sync::atomic::Ordering::SeqCst);
    #[cfg(not(unix))]
    false
}

/// The longest request line `--serve` reads, newline included.
const MAX_REQUEST: u64 = 1 << 20;

#[derive(Deserialize)]
struct Request {
    prompt: String,
}

/// One task, or with `--serve` one per request line until stdin closes.
/// A failed `setup` (a refused knowledge index) is one `harness_error` result,
/// before `ready`. A server keeps the index it started with.
pub fn run(
    cli: &Cli,
    cfg: &Config,
    registry: &Registry,
    words: &[String],
    args: &Args,
    setup: Result<()>,
) -> Result<i32> {
    if let Err(e) = setup {
        return task(cli, cfg, registry, &[], args, Some(Err(e)));
    }
    if !args.serve {
        return task(cli, cfg, registry, words, args, None);
    }
    if cli.stdin || !words.is_empty() {
        bail!("--serve reads its prompts from stdin, one JSON request per line");
    }
    crate::laya::preload(cfg);
    emit("ready", json!({}))?;
    let mut stdin = std::io::stdin().lock();
    let mut line = vec![];
    let mut read = |line: &mut Vec<u8>| {
        line.clear();
        std::io::BufRead::read_until(
            &mut std::io::Read::take(&mut stdin, MAX_REQUEST + 1),
            b'\n',
            line,
        )
        .context("reading a request")
    };
    while read(&mut line)? > 0 {
        let prompt = if line.len() as u64 > MAX_REQUEST {
            // Skipped to its end, never held whole.
            while !line.ends_with(b"\n") && read(&mut line)? > 0 {}
            Err(anyhow::anyhow!(
                "a request line is at most {MAX_REQUEST} bytes"
            ))
        } else if let Ok(text) = std::str::from_utf8(&line) {
            let text = text.trim_start_matches('\u{feff}').trim();
            if text.is_empty() {
                continue;
            }
            serde_json::from_str::<Request>(text)
                .map(|r| r.prompt)
                .context(r#"a request is one JSON object on one line: {"prompt": "..."}"#)
        } else {
            Err(anyhow::anyhow!("a request is UTF-8 text"))
        };
        let code = task(cli, cfg, registry, &[], args, Some(prompt))?;
        if terminated() {
            // A SIGTERM that lands just after a task's result is out finds no
            // turn to cancel: it is a stop between tasks, so 143 like the watcher's.
            return Ok(if code == 0 { 143 } else { code });
        }
    }
    Ok(0)
}

/// Discards what it's given, and fails once its token is cancelled.
struct Stoppable<'a>(&'a CancellationToken);
impl std::io::Write for Stoppable<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self.0.is_cancelled() {
            true => Err(std::io::Error::other("cancelled")),
            false => Ok(buf.len()),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The session id to report: the resumed one, or a new record for this task,
/// written privately and whole.
fn remember(
    state: Option<&Path>,
    resumed: Option<&Record>,
    d: &Decision,
    session: &Option<ProviderSession>,
) -> Result<Option<String>> {
    if let Some(r) = resumed {
        return Ok(Some(r.id.clone()));
    }
    let (Some(state), Some(provider_session_id)) =
        (state, session.as_ref().and_then(|s| s.id.clone()))
    else {
        return Ok(None);
    };
    let record = Record {
        v: VERSION,
        id: executor::new_session_id(),
        model: d.model.clone(),
        provider: d.provider.clone(),
        runtime: d.runtime.clone(),
        provider_session_id,
        cwd: std::env::current_dir()?,
    };
    let path = record_path(state, &record.id)?;
    let dir = path.parent().context("no runs directory")?;
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(dir)
        .with_context(|| format!("creating {}", dir.display()))?;
    // A temporary file is private (0600 on Unix) and renamed into place whole.
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(&serde_json::to_vec_pretty(&record)?)?;
    file.persist(&path)
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(Some(record.id))
}

/// Runs `work` on its own thread and waits for it until the deadline or a
/// cancel, so neither a stdin that never closes nor a slow router outlasts them.
/// Then `work`'s token is cancelled and it gets up to `grace` to clean up (kill
/// what it started) before the caller goes on to exit.
fn bounded<T: Send + 'static>(
    until: Option<Instant>,
    cancel: &CancellationToken,
    grace: Duration,
    work: impl FnOnce(&CancellationToken) -> Result<T> + Send + 'static,
) -> Result<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    let stop = CancellationToken::default();
    let worker = {
        let stop = stop.clone();
        std::thread::spawn(move || tx.send(work(&stop)))
    };
    let error = loop {
        if cancel.is_cancelled() {
            break anyhow::anyhow!("cancelled");
        }
        if until.is_some_and(|u| Instant::now() >= u) {
            break executor::DeadlineExceeded.into();
        }
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(result) => return result,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => bail!("worker thread failed"),
        }
    };
    stop.cancel();
    let end = Instant::now() + grace;
    while !worker.is_finished() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
    Err(error)
}

type Outcome = std::result::Result<String, (&'static str, String)>;

/// Whatever fails once the arguments are parsed, the caller still gets its
/// one result: a failed `setup`, an error or a panic in `run` is Nectra's own
/// failure. `setup` stays the caller's, to outlive the result it emits.
fn settle<T>(setup: &Result<T>, run: impl FnOnce(&T) -> Result<Outcome>) -> Outcome {
    let error = |e: &anyhow::Error| Err(("harness_error", redact::redact(&format!("{e:#}"))));
    let setup = match setup {
        Ok(setup) => setup,
        Err(e) => return error(e),
    };
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(setup))) {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(e)) => error(&e),
        Err(_) => Err(("harness_error", "Nectra panicked; this is a bug".into())),
    }
}

/// `given` is a `--serve` request's prompt, or None to read it from `words`
/// or stdin.
fn task(
    cli: &Cli,
    cfg: &Config,
    registry: &Registry,
    words: &[String],
    args: &Args,
    given: Option<Result<String>>,
) -> Result<i32> {
    let started = Instant::now();
    let until = args.deadline.map(|d| started + d);
    let mut cfg = cfg.clone();
    cfg.no_tools = args.no_tools;
    if args.no_mcp_share {
        cfg.mcp_home = None;
    }
    let turn = executor::TurnCancellation::install();
    let cancel = &turn.as_ref().map(|t| t.token().clone()).unwrap_or_default();
    #[cfg(unix)]
    cancel_on_sigterm(cancel);
    let mut ledger = Ledger::default();
    let mut attempts: Vec<Value> = vec![];
    // What became of each routing decision, for the result event.
    let mut outcomes: Vec<Value> = vec![];
    let mut warnings: Vec<String> = vec![];
    let mut session_id = None;
    let mut last: Option<Decision> = None;
    // `[routing] laya_shadow`: Laya's prediction beside this request (src/shadow.rs).
    let shadowing = crate::shadow::enabled(&cfg);
    let mut shadow: Option<crate::shadow::Shadow> = None;
    let error = |e: &anyhow::Error| redact::redact(&format!("{e:#}"));
    // Before the run starts, anything but a guard is Nectra's own failure.
    let early = |e: &anyhow::Error| match classify(e, cancel).0 {
        class @ ("cancelled" | "deadline") => class,
        _ => "harness_error",
    };
    let mut given = given;
    let mut run = || -> Result<Outcome> {
        let fail = |class, e: anyhow::Error| Ok(Err((class, error(&e))));
        let prompt = match (given.take(), cli.stdin, words.is_empty()) {
            (Some(Ok(prompt)), _, _) => prompt,
            (Some(Err(e)), _, _) => return fail("harness_error", e),
            (None, true, false) => {
                let e = anyhow::anyhow!("use either --stdin or positional prompt text");
                return fail("harness_error", e);
            }
            (None, true, true) => {
                // A blocked read can't be stopped and owns nothing: no grace.
                let read = bounded(until, cancel, Duration::ZERO, |_| {
                    let mut text = String::new();
                    std::io::Read::read_to_string(&mut std::io::stdin(), &mut text)
                        .context("reading prompt from stdin")?;
                    Ok(text)
                });
                match read {
                    Ok(text) => text,
                    Err(e) => return fail(early(&e), e),
                }
            }
            (None, false, _) => words.join(" "),
        };
        if prompt.trim().is_empty() {
            return fail("harness_error", anyhow::anyhow!("prompt cannot be empty"));
        }
        if let Some(path) = &args.mcp_config {
            let codex = registry
                .models
                .iter()
                .any(|m| m.runtime.as_str() == "codex")
                .then_some((
                    cfg.inner.codex.command.as_str(),
                    cfg.inner.codex.extra_args.as_slice(),
                ));
            let explicit = {
                let (path, codex) = (
                    path.clone(),
                    codex.map(|(c, e)| (c.to_string(), e.to_vec())),
                );
                // The probes are bounded themselves; this also covers reading FILE,
                // and waits for a stopped probe to be killed (in up to 2 s).
                bounded(until, cancel, Duration::from_secs(3), move |stop| {
                    let codex = codex.as_ref().map(|(c, e)| (c.as_str(), e.as_slice()));
                    crate::mcp::Explicit::load(&path, codex, until, stop)
                })
            };
            match explicit {
                Ok(explicit) => {
                    if let (Some(_), Some(why)) = (codex, explicit.codex_excluded()) {
                        eprintln!(
                            "nectra: --mcp-config: Codex models skipped: {}",
                            redact::redact(why)
                        );
                    }
                    cfg.mcp_config = Some(explicit);
                }
                Err(e) => return fail(early(&e), e),
            }
        }
        let state = match (&args.state_dir, args.no_session) {
            (_, true) => None,
            (Some(dir), _) => Some(dir.clone()),
            (None, _) => Some(
                dirs::data_local_dir()
                    .context("no data directory")?
                    .join("nectra"),
            ),
        };
        let resumed: Option<Record> = match &args.resume {
            None => None,
            Some(id) => {
                let read = (|| -> Result<Record> {
                    let path = record_path(state.as_deref().context("no state directory")?, id)?;
                    let text = std::fs::read_to_string(&path)
                        .with_context(|| format!("no Nectra session {id} in {}", path.display()))?;
                    let record: Record = serde_json::from_str(&text)?;
                    if record.cwd != std::env::current_dir()? {
                        bail!(
                            "session {id} ran in {}; resume it from there",
                            record.cwd.display()
                        );
                    }
                    Ok(record)
                })();
                match read {
                    Ok(r) => Some(r),
                    Err(e) => return fail("harness_error", e),
                }
            }
        };
        let cooldown_path = state.as_ref().map(|d| d.join("cooldowns.json"));
        let mut cooldowns = cooldown_path
            .as_deref()
            .map(crate::limits::Cooldowns::load)
            .unwrap_or_default();
        let mut tried: Vec<String> = vec![];
        // The decision that just failed, so the fallback is linked to it.
        let mut failed_decision: Option<(String, crate::decisions::Outcome)> = None;
        // A caller whose attempt failed asks for the next rung up the task's
        // table ladder (`--escalate-from`); a retry inside this run is a
        // fallback to another model, not an escalation.
        let steer = crate::table::Steer {
            above: args.escalate_from.clone(),
            escalations: args
                .escalate_from
                .as_ref()
                .map_or(0, |_| args.escalation.unwrap_or(1)),
            cell: args
                .cell
                .as_deref()
                .and_then(|c| c.split_once(':'))
                .map(|(k, t)| (k.to_string(), t.to_string())),
            attempted: args
                .attempted
                .iter()
                .chain(args.escalate_from.iter())
                .cloned()
                .collect(),
            ..Default::default()
        };
        if let Some(from) = &args.escalate_from {
            if !registry.models.iter().any(|m| &m.id == from) {
                return fail(
                    "no_model",
                    anyhow::anyhow!("--escalate-from: {from} is not in the model registry"),
                );
            }
        }
        if let (Some(_), Some(prior)) = (&args.escalate_from, &args.prior_decision) {
            let why = args
                .prior_outcome
                .unwrap_or(crate::decisions::Outcome::FailedTests);
            let mut o = json!({"decision": prior, "outcome": why, "follow_up": null});
            if let Some(v) = args.prior_verified {
                o["verified"] = json!(v);
            }
            outcomes.push(o);
            failed_decision = Some((prior.clone(), why));
            if let Some(v) = args.prior_verified {
                crate::shadow::signal(&cfg, prior, "verified", Some(v));
            }
        }
        let mut names = HashMap::new();
        if let Some(m) = registry
            .models
            .iter()
            .find(|m| args.no_tools && cli.model.as_ref() == Some(&m.id))
            .filter(|m| !executor::answers_only(m.runtime.as_str()))
        {
            let e = anyhow::anyhow!(
                "--no-tools: {} runs on {}, which can't be launched without tools",
                m.id,
                m.runtime.as_str()
            );
            return fail("no_model", e);
        }
        loop {
            let available = Registry {
                models: registry
                    .models
                    .iter()
                    .filter(|m| {
                        let runtime = m.runtime.as_str();
                        // Ollama runs no tools and reports no usage: it answers
                        // a front end, but takes no agent's task.
                        (runtime != "ollama" || args.serve || args.no_tools)
                            && (!args.no_tools || executor::answers_only(runtime))
                            && !tried.contains(&m.id)
                            && args.escalate_from.as_ref() != Some(&m.id)
                            && cooldowns.remaining(&m.id, m.provider.as_str()).is_none()
                            && cfg.mcp_config.as_ref().is_none_or(|e| e.supports(runtime))
                            && (args.max_cost_usd.is_none() || usage::price(&m.id).is_some())
                    })
                    .cloned()
                    .collect(),
                table: registry.table.clone(),
            };
            let pinned = resumed
                .as_ref()
                .map(|r| r.model.clone())
                .or(cli.model.clone());
            // Laya picks among the same models as the first served route.
            let shadow_registry =
                (shadowing && shadow.is_none() && tried.is_empty() && pinned.is_none())
                    .then(|| available.clone());
            let route = {
                let (prompt, cfg, pinned, steer) =
                    (prompt.clone(), cfg.clone(), pinned.clone(), steer.clone());
                let mode = cli.mode.unwrap_or(cfg.inner.routing.default_mode);
                let provider = if resumed.is_some() {
                    None
                } else {
                    cli.provider
                };
                bounded(until, cancel, Duration::ZERO, move |_| {
                    router::route_traced_steered(
                        &prompt, &cfg, &available, mode, provider, pinned, &steer,
                    )
                })
            };
            let (decision, classification) = match route {
                Ok(d) => d,
                Err(e) => {
                    let class = match early(&e) {
                        _ if e.downcast_ref::<crate::table::LadderLimit>().is_some() => {
                            "ladder_limit"
                        }
                        "harness_error" => "no_model",
                        class => class,
                    };
                    let e = match tried.last() {
                        Some(_) => e.context(format!("after trying {}", tried.join(", "))),
                        None => e,
                    };
                    return fail(class, e);
                }
            };
            tried.push(decision.model.clone());
            let resumable = ProviderSession::supported(&decision.runtime)
                && executor::can_resume(&decision.runtime, &cfg);
            let mut provider_session = match &resumed {
                Some(r) => Some(ProviderSession::resume(&r.provider_session_id)),
                // Launched in a throwaway directory: nothing to resume there.
                None if state.is_some() && resumable && !args.no_tools => {
                    Some(ProviderSession::start(&decision.runtime))
                }
                None => None,
            };
            let record = crate::decisions::DecisionRecord::new(
                "run",
                &prompt,
                cfg.inner.routing.log_prompt_text,
                &classification,
                &decision,
            );
            if let Some((previous, _)) = failed_decision.take() {
                if let Some(o) = outcomes.iter_mut().find(|o| o["decision"] == previous) {
                    o["follow_up"] = json!(record.id);
                }
            }
            let decision_id = record.id.clone();
            match (&mut shadow, shadow_registry) {
                (Some(s), _) => s.attempt(&decision_id),
                (None, Some(available)) => {
                    shadow = Some(crate::shadow::Shadow::start(
                        "run",
                        &prompt,
                        None,
                        &cfg,
                        &available,
                        cli.mode.unwrap_or(cfg.inner.routing.default_mode),
                        cli.provider,
                        &decision,
                        &decision_id,
                        &classification,
                        &steer,
                    ))
                }
                (None, None) => {}
            }
            let shadow_model = decision.model.clone();
            let mut shadow_outcome = |o: crate::decisions::Outcome| {
                if let Some(s) = shadow.as_mut() {
                    s.outcome(o, &shadow_model);
                }
            };
            emit(
                "route",
                json!({
                    "decision": record,
                    "attempt": tried.len(),
                    "model": decision.model,
                    "provider": decision.provider,
                    "runtime": decision.runtime,
                    "task": decision.task,
                    "mode": decision.mode,
                    "score": decision.score,
                    "reason": decision.reason,
                    "resumed": resumed.is_some(),
                }),
            )?;
            let remaining = match until.map(|u| u.checked_duration_since(Instant::now())) {
                Some(None) => {
                    outcomes.push(json!({"decision": decision_id, "outcome": crate::decisions::Outcome::Deadline, "follow_up": null}));
                    shadow_outcome(crate::decisions::Outcome::Deadline);
                    last = Some(decision);
                    return fail("deadline", executor::DeadlineExceeded.into());
                }
                Some(Some(left)) => Some(left),
                None => None,
            };
            let command = match decision.runtime.as_str() {
                "claude" => &cfg.inner.claude.command,
                "codex" => &cfg.inner.codex.command,
                "agy" => &cfg.inner.agy.command,
                _ => &cfg.inner.gemini.command,
            };
            // A missing CLI is Nectra's environment, not the agent: try another.
            // Ollama is reached over HTTP, not launched.
            if let Err(e) = (decision.runtime != "ollama")
                .then(|| executor::launch(command))
                .transpose()
            {
                attempts.push(json!({"model": decision.model, "error_class": "harness_error", "error": error(&e)}));
                outcomes.push(json!({"decision": decision_id, "outcome": crate::decisions::Outcome::ToolError, "follow_up": null}));
                shadow_outcome(crate::decisions::Outcome::ToolError);
                failed_decision = Some((decision_id.clone(), crate::decisions::Outcome::ToolError));
                last = Some(decision);
                if pinned.is_none() {
                    continue;
                }
                return fail("harness_error", e);
            }
            ledger.begin(
                &decision,
                resumed.as_ref().map(|r| r.provider_session_id.as_str()),
                provider_session.is_some(),
            );
            // A reply's pieces are masked as one text: a credential can span two.
            let mut reply = redact::Stream::default();
            let show = |text: String| match text.is_empty() {
                true => Ok(()),
                false => emit("text", json!({"model": decision.model, "text": text})),
            };
            let result = if decision.runtime == "ollama" {
                let (model, prompt, cfg) = (
                    decision.model.clone(),
                    crate::executor::native::one_shot_context(&prompt),
                    cfg.clone(),
                );
                // A stopped request ends at its next piece, or at Ollama's own
                // timeout, before the next request starts.
                let grace =
                    Duration::from_secs(cfg.inner.ollama.as_ref().map_or(0, |o| o.timeout_seconds));
                // ponytail: the answer arrives as one text event; stream it if a front end needs it.
                bounded(until, cancel, grace, move |stop| {
                    crate::ollama::conversation(&model, &prompt, &cfg, &mut Stoppable(stop))
                })
                .and_then(|text| {
                    show(reply.push(&text))?;
                    Ok(text)
                })
            } else {
                executor::conversation_observed(
                    &decision,
                    &prompt,
                    &cfg,
                    &mut std::io::sink(),
                    cancel,
                    provider_session.as_mut(),
                    remaining,
                    &mut |event, text| {
                        ledger.observe(&decision, event);
                        if let Some(text) = text {
                            show(reply.push(text))?;
                        }
                        // Not flushed for a tool event: that would cut a credential
                        // the reply is in the middle of (a subagent's tools interleave).
                        for mut tool in tools(&decision.runtime, event, &mut names) {
                            tool["model"] = json!(decision.model);
                            emit("tool", tool)?;
                        }
                        match args.max_cost_usd {
                            Some(max) if ledger.cost().0 > max => Err(CostLimit(max).into()),
                            _ => Ok(()),
                        }
                    },
                )
            };
            show(reply.flush())?;
            ledger.rejected = result.as_ref().is_err_and(|e| classify(e, cancel).1);
            ledger.finish(&decision);
            // Usage first known as the turn ends (Codex without a log, Gemini)
            // meets the guard here: the turn is over, but it went past the limit.
            let result = match (result, args.max_cost_usd) {
                (Ok(_), Some(max)) if ledger.cost().0 > max => Err(CostLimit(max).into()),
                (result, _) => result,
            };
            // A task that ran keeps its session, even when it failed (a cost
            // stop can be continued); failing to save it only loses --resume.
            let mut keep = || match remember(
                state.as_deref(),
                resumed.as_ref(),
                &decision,
                &provider_session,
            ) {
                Ok(id) => session_id = id,
                Err(e) => warnings.push(format!(
                    "session not saved, so it can't be resumed: {}",
                    error(&e)
                )),
            };
            let e = match result {
                Ok(reply) => {
                    keep();
                    outcomes.push(
                        json!({"decision": decision_id, "outcome": crate::decisions::Outcome::Completed, "follow_up": null}),
                    );
                    shadow_outcome(crate::decisions::Outcome::Completed);
                    attempts.push(json!({"model": decision.model, "error_class": null}));
                    last = Some(decision);
                    return Ok(Ok(reply));
                }
                Err(e) => e,
            };
            let (class, retry) = classify(&e, cancel);
            let outcome = if e.downcast_ref::<crate::limits::RateLimited>().is_some() {
                crate::decisions::Outcome::Limit
            } else if class == "deadline" {
                crate::decisions::Outcome::Deadline
            } else {
                crate::decisions::Outcome::ToolError
            };
            outcomes.push(json!({"decision": decision_id, "outcome": outcome, "follow_up": null}));
            shadow_outcome(outcome);
            failed_decision = Some((decision_id.clone(), outcome));
            attempts
                .push(json!({"model": decision.model, "error_class": class, "error": error(&e)}));
            if let Some(limit) = e.downcast_ref::<crate::limits::RateLimited>() {
                cooldowns.record(&decision.model, &decision.provider, limit);
                if let Some(path) = &cooldown_path {
                    let _ = cooldowns.persist(path);
                }
            }
            // A resumed or pinned task stays on its model.
            if retry && pinned.is_none() {
                last = Some(decision);
                continue;
            }
            keep();
            last = Some(decision);
            return fail(class, e);
        }
    };
    let outcome = settle(&turn, |_| run());
    let (class, text, error) = match outcome {
        Ok(text) => (None, Some(text), None),
        Err((class, error)) => (Some(class), None, Some(error)),
    };
    let (cost, priced) = ledger.cost();
    let mut total = Usage::default();
    let mut complete = true;
    let models: Vec<Value> = ledger
        .models()
        .into_iter()
        .map(|(c, t, done)| {
            total.add(t);
            complete &= done;
            json!({
                "model": c.model,
                "routed_as": c.routed,
                "provider": c.provider,
                "usage": t,
                "usage_complete": done,
                "cost_usd": t.cost(&c.model),
            })
        })
        .collect();
    let code = exit_code(class);
    let duration_ms = started.elapsed().as_millis() as u64;
    emit(
        "result",
        json!({
            "is_error": class.is_some(),
            "error_class": class,
            "error": error,
            "text": text,
            "session_id": session_id,
            "model": last.as_ref().map(|d| &d.model),
            "provider": last.as_ref().map(|d| &d.provider),
            "usage": total,
            "usage_complete": complete,
            "cost_usd": priced.then_some(cost),
            "provider_cost_usd": ledger.provider_cost,
            "models": models,
            "attempts": attempts,
            "decision_outcomes": outcomes,
            "route": last,
            "warnings": warnings,
            "duration_ms": duration_ms,
            "exit_code": code,
        }),
    )?;
    // After the result is out, so the served answer never waits for it.
    if let Some(mut s) = shadow {
        let r = &mut s.record;
        r.usage = crate::shadow::tokens(&json!(total));
        r.usage_complete = Some(complete);
        r.cost_usd = priced.then_some(cost);
        r.provider_cost_usd = ledger.provider_cost;
        // The whole task, as `duration_ms` (and a replay's) measures it.
        r.latency_ms = r.latency_ms.map(|_| duration_ms);
        r.signals.escalate_from = args.escalate_from.clone();
        r.signals.prior_outcome = args.escalate_from.as_ref().map(|_| {
            crate::shadow::outcome_word(
                args.prior_outcome
                    .unwrap_or(crate::decisions::Outcome::FailedTests),
            )
        });
        // Never waits: the next request (--serve) or the exit must not.
        s.write(Duration::ZERO);
    }
    // Until the result is out, a Ctrl+C or SIGTERM cancels rather than exits.
    #[cfg(unix)]
    TURN.lock().unwrap_or_else(|e| e.into_inner()).take();
    drop(turn);
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decision(runtime: &str, model: &str) -> Decision {
        Decision {
            task: "general".into(),
            provider: "anthropic".into(),
            runtime: runtime.into(),
            model: model.into(),
            effort: String::new(),
            mode: crate::cli::Mode::Fast,
            score: 1.0,
            score_margin: None,
            ambiguous: false,
            overridden: false,
            reason: String::new(),
            ladder: None,
            escalation: 0,
            candidates: vec![],
        }
    }

    fn start(id: &str, parent: Option<&str>, usage: Value) -> Value {
        json!({"type":"stream_event","parent_tool_use_id":parent,"event":{"type":"message_start",
            "message":{"id":id,"model":"claude-haiku-5-5","usage":usage}}})
    }
    fn delta(parent: Option<&str>, output: u64, stop: bool) -> Value {
        json!({"type":"stream_event","parent_tool_use_id":parent,"event":{"type":"message_delta",
            "delta":{"stop_reason": if stop { json!("end_turn") } else { Value::Null }},
            "usage":{"output_tokens":output}}})
    }
    /// As Claude Code 2.1.304 streams it: writes at the 1-hour TTL, split out.
    fn usage(input: u64, read: u64, write: u64, output: u64) -> Value {
        json!({"input_tokens":input,"cache_read_input_tokens":read,
            "cache_creation_input_tokens":write,"output_tokens":output,
            "cache_creation":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":write}})
    }
    fn total(l: &Ledger) -> (Usage, bool) {
        l.models()
            .iter()
            .fold((Usage::default(), true), |(mut t, c), m| {
                t.add(m.1);
                (t, c && m.2)
            })
    }

    #[test]
    fn claude_usage_sums_each_message_once() {
        let d = decision("claude", "haiku");
        let mut l = Ledger::default();
        // Live shape from Claude Code 2.1.304: two messages; the final delta
        // carries the message's output.
        for e in [
            start("m1", None, usage(2, 16670, 21673, 5)),
            delta(None, 167, true),
            start("m2", None, usage(2, 38343, 1720, 2)),
            delta(None, 14, true),
            // A cumulative modelUsage in the result must not be added on top.
            json!({"type":"result","modelUsage":{"claude-haiku-5-5":{"inputTokens":999}}}),
        ] {
            l.observe(&d, &e);
        }
        l.finish(&d);
        let models = l.models();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].0.model, "claude-haiku-5-5");
        assert_eq!(
            models[0].1,
            Usage {
                input: 4,
                cache_read: 55013,
                cache_write: 23393,
                cache_write_5m: 0,
                cache_write_1h: 23393,
                output: 181
            }
        );
        assert!(models[0].2, "every call stopped");
        // Claude Code itself reported $0.00531963 for this run (1-hour writes).
        let (cost, priced) = l.cost();
        assert!(priced && (cost - 0.00531963).abs() < 1e-9, "{cost}");
    }

    #[test]
    fn claude_cache_writes_are_priced_by_their_ttl() {
        let d = decision("claude", "haiku");
        let mut l = Ledger::default();
        let mut u = usage(0, 0, 3_000_000, 0);
        u["cache_creation"] =
            json!({"ephemeral_5m_input_tokens":2_000_000,"ephemeral_1h_input_tokens":1_000_000});
        l.observe(&d, &start("m1", None, u));
        l.observe(&d, &delta(None, 0, true));
        let (t, complete) = total(&l);
        assert_eq!(
            (t.cache_write, t.cache_write_5m, complete),
            (3_000_000, 2_000_000, true)
        );
        // haiku: 2M at the 5-minute $0.125, 1M at the 1-hour $0.20.
        assert!((l.cost().0 - 0.45).abs() < 1e-9, "{}", l.cost().0);
    }

    #[test]
    fn a_claude_cache_write_without_its_ttl_has_no_price() {
        let d = decision("claude", "haiku");
        let mut l = Ledger::default();
        // A later snapshot without the split doesn't undo the start's.
        l.observe(&d, &start("m1", None, usage(1, 0, 1000, 1)));
        let mut late = delta(None, 5, true);
        late["event"]["usage"]["cache_creation_input_tokens"] = json!(1000);
        l.observe(&d, &late);
        assert!(l.cost().1, "split at the start: priced");
        // Without it, a write could be at either rate: the cost is unknown.
        let mut bare = usage(1, 0, 1000, 1);
        bare.as_object_mut().unwrap().remove("cache_creation");
        l.observe(&d, &start("m2", None, bare));
        let (t, _) = total(&l);
        assert_eq!(t.cache_write, 2000, "the tokens still count");
        assert!(!l.cost().1);
        assert_eq!(l.models()[0].1.cost("haiku"), None);
        // The cost guard still holds them at the dearer, 1-hour rate.
        assert!((l.cost().0 - (2.0 * 0.10 + 2000.0 * 0.20 + 6.0 * 0.50) / 1e6).abs() < 1e-12);
    }

    #[test]
    fn replayed_and_interleaved_claude_messages_count_once_each() {
        let d = decision("claude", "haiku");
        let mut l = Ledger::default();
        for e in [
            start("m1", None, usage(1, 10, 0, 1)),
            delta(None, 100, false),
            // A subagent's message streams while the main one is open.
            start("s1", Some("toolu_1"), usage(5, 0, 0, 1)),
            delta(Some("toolu_1"), 40, true),
            // A replayed start must not lower m1's output back to 1.
            start("m1", None, usage(1, 10, 0, 1)),
            delta(None, 120, true),
            // The whole-message snapshot of a call already counted adds nothing.
            json!({"type":"assistant","message":{"id":"m1","model":"claude-haiku-5-5",
                "stop_reason":"end_turn","usage":usage(1, 10, 0, 120)}}),
        ] {
            l.observe(&d, &e);
        }
        let (t, complete) = total(&l);
        assert_eq!(
            (t.input, t.cache_read, t.output, complete),
            (6, 10, 160, true)
        );
        assert_eq!(l.calls.len(), 2);
    }

    #[test]
    fn interrupted_claude_call_counts_its_spend_and_is_flagged() {
        let d = decision("claude", "haiku");
        let mut l = Ledger::default();
        l.observe(&d, &start("m1", None, usage(3, 0, 50_000, 1)));
        l.finish(&d);
        let (t, complete) = total(&l);
        assert_eq!(t.cache_write, 50_000, "the call's input is real spend");
        assert!(!complete, "its output never arrived");
        assert!(l.cost().0 > 0.0);
    }

    #[test]
    fn a_model_without_a_price_is_never_given_another_ones() {
        let d = decision("claude", "haiku");
        let mut l = Ledger::default();
        l.observe(&d, &start("m1", None, usage(1, 0, 0, 1)));
        let mut other = start("m2", None, usage(1000, 0, 0, 1));
        other["event"]["message"]["model"] = json!("claude-fable-5-1");
        l.observe(&d, &other);
        assert!(
            !l.cost().1,
            "fable has no price: the cost is unknown, not haiku's"
        );
        let models = l.models();
        assert_eq!(models[1].0.model, "claude-fable-5-1");
        assert_eq!(models[1].1.cost(&models[1].0.model), None);
    }

    fn rollout(lines: &[Value]) -> String {
        lines.iter().map(|l| format!("{l}\n")).collect()
    }
    fn counted(total_input: u64, cached: u64, output: u64) -> Value {
        json!({"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":
            {"input_tokens":total_input,"cached_input_tokens":cached,"output_tokens":output}}}})
    }

    #[test]
    fn resumed_codex_thread_counts_only_its_own_calls() {
        let d = decision("codex", "gpt-5.6-luna");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout-x-thread-1.jsonl");
        // As Codex 0.162.1 writes it: the kind is the entry's, not the payload's.
        // The answering model differs from the routed one, which must not be used.
        let context =
            json!({"type":"turn_context","payload":{"turn_id":"t","model":"gpt-5.6-sol"}});
        // Turn 1 as Codex 0.162.1 logged it: running totals after each call.
        std::fs::write(
            &path,
            rollout(&[
                context.clone(),
                counted(15188, 11392, 216),
                counted(30697, 26368, 288),
            ]),
        )
        .unwrap();
        let mut l = Ledger::default();
        l.begin(&d, Some("thread-1"), true);
        l.rollout.path = Some(path.clone());
        l.rollout.read = 0;
        l.rollout.based = l.read_rollout(&d, false);
        // Turn 2 appends two calls; turn.completed repeats the thread's total.
        let more = rollout(&[
            context,
            counted(46314, 41728, 513),
            counted(63403, 57216, 657),
        ]);
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(more.as_bytes())
            .unwrap();
        l.observe(
            &d,
            &json!({"type":"item.completed","item":{"type":"agent_message"}}),
        );
        l.observe(&d, &json!({"type":"turn.completed","usage":{"input_tokens":63403,"cached_input_tokens":57216,"output_tokens":657}}));
        l.finish(&d);
        let (t, complete) = total(&l);
        // (63403 - 30697) input, of which (57216 - 26368) cached; 657 - 288 output.
        assert_eq!(
            (t.input + t.cache_read, t.cache_read, t.output),
            (32706, 30848, 369)
        );
        assert!(complete);
        assert_eq!(l.calls.len(), 2, "one entry per model call");
        assert_eq!(
            l.models()[0].0.model,
            "gpt-5.6-sol",
            "the model that answered"
        );
    }

    #[test]
    fn a_resumed_codex_thread_without_its_baseline_never_counts_history() {
        let d = decision("codex", "gpt-5.6-luna");
        let dir = tempfile::tempdir().unwrap();
        let mut l = Ledger::default();
        // The log can't be found as the attempt starts...
        l.begin(&d, Some("019a0000-0000-7000-8000-00000000dead"), true);
        // ...and turns up later, history and this turn's call together.
        let path = dir
            .path()
            .join("rollout-x-019a0000-0000-7000-8000-00000000dead.jsonl");
        std::fs::write(
            &path,
            rollout(&[counted(30697, 26368, 288), counted(46314, 41728, 513)]),
        )
        .unwrap();
        l.rollout.path = Some(path);
        l.observe(
            &d,
            &json!({"type":"item.completed","item":{"type":"agent_message"}}),
        );
        l.observe(&d, &json!({"type":"turn.completed","usage":{"input_tokens":46314,"cached_input_tokens":41728,"output_tokens":513}}));
        l.finish(&d);
        let (t, complete) = total(&l);
        assert_eq!(t, Usage::default(), "history is never counted as this turn");
        assert!(!complete, "this turn's usage is unknown");
    }

    #[test]
    fn the_active_rollout_of_a_thread_is_found_by_its_id() {
        let dir = tempfile::tempdir().unwrap();
        let id = "019a0000-0000-7000-8000-0000000000aa";
        let meta = |id: &str| format!("{}\n", json!({"type":"session_meta","payload":{"id":id}}));
        let day = dir.path().join("2026/10/20");
        std::fs::create_dir_all(&day).unwrap();
        let first = day.join(format!("rollout-2026-10-20T08-00-00-{id}.jsonl"));
        std::fs::write(&first, meta(id)).unwrap();
        assert_eq!(usage::codex_rollout_in(dir.path(), id), Some(first));
        // `thread/revert` writes a new file for the same thread, with a suffix.
        std::thread::sleep(Duration::from_millis(20));
        let reverted = day.join(format!("rollout-2026-10-20T09-00-00-{id}_r2.jsonl"));
        std::fs::write(&reverted, meta(id)).unwrap();
        assert_eq!(usage::codex_rollout_in(dir.path(), id), Some(reverted));
        // A file whose name matches but which logs another thread is not it.
        let other = "019a0000-0000-7000-8000-0000000000bb";
        std::fs::write(
            day.join(format!("rollout-2026-10-20T10-00-00-{other}.jsonl")),
            meta(id),
        )
        .unwrap();
        assert_eq!(usage::codex_rollout_in(dir.path(), other), None);
    }

    #[test]
    fn a_codex_log_missing_its_tail_is_completed_from_the_turns_total() {
        let d = decision("codex", "gpt-5.6-luna");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout-x-thread-4.jsonl");
        // Only the first of the turn's two calls made it into the log.
        std::fs::write(&path, rollout(&[counted(1000, 800, 50)])).unwrap();
        let mut l = Ledger::default();
        l.begin(&d, None, true);
        l.observe(&d, &json!({"type":"thread.started","thread_id":"thread-4"}));
        l.rollout.path = Some(path);
        l.observe(&d, &json!({"type":"turn.started"}));
        l.observe(&d, &json!({"type":"turn.completed","usage":{"input_tokens":2500,"cached_input_tokens":1800,"output_tokens":90}}));
        l.finish(&d);
        let (t, complete) = total(&l);
        assert_eq!((t.input, t.cache_read, t.output), (700, 1800, 90));
        assert!(complete, "the turn's own total accounts for every call");
    }

    #[test]
    fn a_cut_short_or_garbled_codex_log_is_no_baseline() {
        let d = decision("codex", "gpt-5.6-luna");
        let whole = rollout(&[counted(1000, 0, 0)]);
        for history in [
            // The last record was cut off mid-write: the history went on to 1500.
            format!("{whole}{}", counted(1500, 0, 0)),
            format!("{whole}{{\"type\":\"event_msg\",\"pay\n"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("rollout-x-thread-5.jsonl");
            std::fs::write(&path, history).unwrap();
            let mut l = Ledger::default();
            l.begin(&d, Some("thread-5"), true);
            l.rollout.path = Some(path);
            l.rollout.read = 0;
            l.rollout.based = l.read_rollout(&d, false);
            assert!(!l.rollout.based, "an unreadable history is no baseline");
            l.observe(&d, &json!({"type":"turn.started"}));
            // This turn used 200: from 1500 to 1700.
            l.observe(&d, &json!({"type":"turn.completed","usage":{"input_tokens":1700,"cached_input_tokens":0,"output_tokens":0}}));
            l.finish(&d);
            let (t, complete) = total(&l);
            assert_eq!(t, Usage::default(), "700 would count history");
            assert!(!complete);
        }
    }

    #[test]
    fn recovered_codex_usage_is_never_charged_to_historys_model() {
        let d = decision("codex", "gpt-5.6-luna");
        let a = json!({"type":"turn_context","payload":{"turn_id":"t1","model":"gpt-5.6-luna"}});
        let b = json!({"type":"turn_context","payload":{"turn_id":"t2","model":"gpt-5.6-sol"}});
        for this_turn in [vec![], vec![b]] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("rollout-x-thread-6.jsonl");
            std::fs::write(&path, rollout(&[a.clone(), counted(1000, 0, 0)])).unwrap();
            let mut l = Ledger::default();
            l.begin(&d, Some("thread-6"), true);
            l.rollout.path = Some(path.clone());
            l.rollout.read = 0;
            l.rollout.based = l.read_rollout(&d, false);
            // This turn logged its context (or nothing), never its count.
            std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap()
                .write_all(rollout(&this_turn).as_bytes())
                .unwrap();
            l.observe(&d, &json!({"type":"turn.started"}));
            l.observe(&d, &json!({"type":"turn.completed","usage":{"input_tokens":1700,"cached_input_tokens":0,"output_tokens":0}}));
            l.finish(&d);
            let (t, complete) = total(&l);
            assert_eq!(t.input, 700);
            assert!(complete);
            let models = l.models();
            match this_turn.is_empty() {
                // Only history named a model: what answered this turn is unknown.
                true => {
                    assert_eq!(models[0].0.model, "unknown");
                    assert!(!l.cost().1, "no price for an unknown model");
                }
                false => assert_eq!(models[0].0.model, "gpt-5.6-sol"),
            }
        }
    }

    #[test]
    fn a_run_cut_off_before_any_count_is_never_called_free() {
        // Codex: the turn started (the model was called), then the process died.
        let d = decision("codex", "gpt-5.6-luna");
        let mut l = Ledger::default();
        l.begin(&d, None, true);
        for e in [
            json!({"type":"thread.started","thread_id":"019a0000-0000-7000-8000-00000000beef"}),
            json!({"type":"turn.started"}),
        ] {
            l.observe(&d, &e);
        }
        l.finish(&d);
        assert!(!total(&l).1, "Codex");
        // A turn the provider refused before any work (a usage limit) is free.
        let mut l = Ledger::default();
        l.begin(&d, None, true);
        l.observe(&d, &json!({"type":"turn.started"}));
        l.rejected = true;
        l.finish(&d);
        assert_eq!(total(&l), (Usage::default(), true));
        // Claude: the session started, then nothing more arrived.
        let d = decision("claude", "haiku");
        let mut l = Ledger::default();
        l.begin(&d, None, true);
        l.observe(&d, &json!({"type":"system","subtype":"init"}));
        l.finish(&d);
        assert!(!total(&l).1, "Claude");
        // Claude's final result is its word that nothing else ran.
        let mut l = Ledger::default();
        l.begin(&d, None, true);
        l.observe(&d, &json!({"type":"system","subtype":"init"}));
        l.observe(&d, &json!({"type":"result","is_error":true}));
        l.finish(&d);
        assert_eq!(total(&l), (Usage::default(), true));
    }

    #[test]
    fn interrupted_codex_turn_keeps_logged_calls_and_is_flagged() {
        let d = decision("codex", "gpt-5.6-luna");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout-x-thread-2.jsonl");
        std::fs::write(&path, rollout(&[counted(1000, 800, 50)])).unwrap();
        let mut l = Ledger::default();
        l.begin(&d, None, true);
        l.observe(&d, &json!({"type":"thread.started","thread_id":"thread-2"}));
        l.rollout.path = Some(path);
        l.observe(
            &d,
            &json!({"type":"item.started","item":{"type":"command_execution"}}),
        );
        // The process is killed: no turn.completed.
        l.finish(&d);
        let (t, complete) = total(&l);
        assert_eq!((t.input, t.cache_read, t.output), (200, 800, 50));
        assert!(!complete, "the call in flight was never counted");

        // Without a log at all, a turn that worked is flagged, never free.
        let mut l = Ledger::default();
        l.begin(&d, None, false);
        l.observe(
            &d,
            &json!({"type":"item.started","item":{"type":"command_execution"}}),
        );
        l.finish(&d);
        assert!(!total(&l).1);
        // A turn rejected before any work costs nothing and is complete.
        let mut l = Ledger::default();
        l.begin(&d, None, false);
        l.observe(
            &d,
            &json!({"type":"turn.failed","error":{"message":"usage limit"}}),
        );
        l.finish(&d);
        assert_eq!(total(&l), (Usage::default(), true));
    }

    #[test]
    fn codex_cached_input_is_not_counted_twice_and_models_stay_apart() {
        let mut l = Ledger::default();
        let codex = decision("codex", "gpt-5.6-luna");
        l.begin(&codex, None, false);
        l.observe(
            &codex,
            &json!({"type":"turn.completed","usage":{"input_tokens":29493,"cached_input_tokens":25856,"cache_write_input_tokens":0,"output_tokens":139}}),
        );
        l.finish(&codex);
        let gemini = decision("gemini", "gemini-x");
        l.begin(&gemini, None, false);
        l.observe(
            &gemini,
            &json!({"type":"result","status":"success","stats":{"models":{"gemini-x":{"input":7,"cached":3,"output_tokens":2}}}}),
        );
        l.finish(&gemini);
        let models = l.models();
        assert_eq!(models[0].1.input, 3637);
        assert_eq!(models[0].1.cache_read, 25856);
        assert!(models[0].2);
        assert_eq!(
            models[1].1,
            Usage {
                input: 7,
                cache_read: 3,
                output: 2,
                ..Usage::default()
            }
        );
        assert!(!models[1].2, "Gemini leaves out thinking tokens");
        // Gemini has no price: the total is not claimed as complete.
        assert!(!l.cost().1);
    }

    #[test]
    fn agy_counts_each_step_once_so_a_resumed_turn_skips_its_history() {
        let d = decision("agy", "gemini-3.8-flash-low");
        let mut l = Ledger::default();
        l.begin(&d, Some("conv"), false);
        let step = json!({"event":"step_update","step_update":{"state":"DONE","step_type":"agent_response","usage":{"input_tokens":7000,"output_tokens":3,"thinking_tokens":0,"cache_read_tokens":0}}});
        l.observe(&d, &step);
        // The result's total covers the whole conversation, history too.
        l.observe(&d, &json!({"event":"result","result":{"status":"SUCCESS","usage":{"input_tokens":20701,"output_tokens":47}}}));
        l.finish(&d);
        let (usage, done) = (l.models()[0].1, l.models()[0].2);
        assert_eq!((usage.input, usage.output), (7000, 3));
        assert!(done);
        assert!(l.cost().1, "priced and complete");
        // Cached or thinking tokens: counted, not claimed complete.
        let (_, exact) = agy_usage(&json!({"input_tokens":1,"thinking_tokens":5}));
        assert!(!exact);
    }

    #[test]
    fn agy_repeated_done_updates_are_charged_once_by_conversation_and_step() {
        let d = decision("agy", "gemini-3.8-flash-low");
        let mut l = Ledger::default();
        l.begin(&d, None, false);
        let step = json!({"event":"step_update","conversation_id":"c1","step_update":{"conversation_id":"c1","step_index":4,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":7,"output_tokens":2}}});
        l.observe(&d, &step);
        l.observe(&d, &step);
        assert_eq!(l.calls.len(), 1);
        assert_eq!(l.steps, 1);
    }

    #[test]
    fn an_agy_tool_step_is_a_start_then_an_end() {
        let mut names = HashMap::new();
        let step = |state: &str| json!({"event":"step_update","step_update":{"step_index":2,"state":state,"step_type":"tool","tool_name":"write_file"}});
        assert_eq!(
            tools("agy", &step("ACTIVE"), &mut names)[0]["phase"],
            "start"
        );
        let end = tools("agy", &step("DONE"), &mut names);
        assert_eq!(
            (end[0]["phase"].as_str(), end[0]["name"].as_str()),
            (Some("end"), Some("write_file"))
        );
    }

    #[test]
    fn a_gemini_result_without_stats_is_not_complete() {
        let d = decision("gemini", "gemini-x");
        let mut l = Ledger::default();
        l.begin(&d, None, false);
        l.observe(&d, &json!({"type":"result","status":"success","stats":{}}));
        l.finish(&d);
        assert!(!total(&l).1);
    }

    #[test]
    fn tool_events_pair_start_and_end() {
        let mut names = HashMap::new();
        let start = tools(
            "claude",
            &json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Bash"}]}}),
            &mut names,
        );
        assert_eq!(
            start,
            vec![json!({"phase":"start","name":"Bash","id":"t1"})]
        );
        let end = tools(
            "claude",
            &json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1"}]}}),
            &mut names,
        );
        assert_eq!(end[0]["name"], "Bash");
        assert_eq!(end[0]["phase"], "end");
        let codex = tools(
            "codex",
            &json!({"type":"item.started","item":{"id":"item_0","type":"command_execution"}}),
            &mut names,
        );
        assert_eq!(codex[0]["name"], "command_execution");
        assert!(tools(
            "codex",
            &json!({"type":"item.completed","item":{"type":"agent_message"}}),
            &mut names
        )
        .is_empty());
    }

    #[test]
    fn setup_failures_errors_and_panics_all_become_one_outcome() {
        let failed: Result<()> = Err(anyhow::anyhow!("installing interrupt handler: denied"));
        let outcome = settle(&failed, |_| unreachable!("the run never starts"));
        assert_eq!(
            outcome,
            Err((
                "harness_error",
                "installing interrupt handler: denied".into()
            ))
        );
        assert_eq!(
            settle(&Ok(()), |_| Err(anyhow::anyhow!("disk full"))),
            Err(("harness_error", "disk full".into()))
        );
        assert_eq!(
            settle(&Ok(()), |_| -> Result<Outcome> { panic!("bug") })
                .unwrap_err()
                .0,
            "harness_error"
        );
        assert_eq!(
            settle(&Ok(()), |_| Ok(Ok("done".into()))),
            Ok("done".into())
        );
    }

    #[test]
    fn the_cancellation_owner_outlives_the_run() {
        // Dropping it would let a Ctrl+C exit before the result is written.
        struct Owner<'a>(&'a std::cell::Cell<bool>);
        impl Drop for Owner<'_> {
            fn drop(&mut self) {
                self.0.set(true);
            }
        }
        let dropped = std::cell::Cell::new(false);
        let owner = Ok(Owner(&dropped));
        assert_eq!(settle(&owner, |_| Ok(Ok("done".into()))), Ok("done".into()));
        assert!(
            !dropped.get(),
            "still installed while the result is emitted"
        );
        drop(owner);
        assert!(dropped.get());
    }

    #[test]
    fn errors_map_to_classes_and_exit_codes() {
        let cancel = CancellationToken::default();
        let class = |e: anyhow::Error| classify(&e, &cancel);
        assert_eq!(class(CostLimit(1.0).into()), ("cost_limit", false));
        assert_eq!(
            class(executor::DeadlineExceeded.into()),
            ("deadline", false)
        );
        assert_eq!(
            class(
                crate::access::ModelUnavailable {
                    safe_to_retry: true
                }
                .into()
            ),
            ("model_unavailable", true)
        );
        assert_eq!(class(anyhow::anyhow!("boom")), ("agent_error", false));
        cancel.cancel();
        assert_eq!(classify(&anyhow::anyhow!("x"), &cancel).0, "cancelled");
        assert_eq!(exit_code(None), 0);
        assert_eq!(exit_code(Some("no_model")), 1);
        assert_eq!(exit_code(Some("auth")), 3);
        assert_eq!(exit_code(Some("deadline")), 4);
    }

    #[test]
    fn flags_parse_and_session_ids_cannot_escape() {
        assert_eq!(duration("90").unwrap(), Duration::from_secs(90));
        assert_eq!(duration("10m").unwrap(), Duration::from_secs(600));
        assert!(duration("0").is_err() && duration("5d").is_err());
        assert!(positive("0").is_err() && positive("nan").is_err());
        let dir = Path::new("state");
        assert!(record_path(dir, "../../etc/passwd").is_err());
        assert!(record_path(dir, "").is_err());
        assert!(record_path(dir, &executor::new_session_id()).is_ok());
    }
    #[test]
    fn cell_must_be_a_known_kind_and_tier() {
        assert!(super::parse_cell("debugging:normal").is_ok());
        assert!(super::parse_cell("debugging").is_err());
        assert!(super::parse_cell("debuging:normal").is_err());
        assert!(super::parse_cell("debugging:hard").is_err());
    }
}
