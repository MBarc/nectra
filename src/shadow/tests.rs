use super::*;
use crate::decisions::Outcome;
use serde_json::{json, Value};

const SECRET: &str = "refactor the PAYROLL-SECRET-7731 module";

fn decision(model: &str, reason: &str) -> Decision {
    Decision {
        task: "refactoring".into(),
        provider: "anthropic".into(),
        runtime: "claude".into(),
        model: model.into(),
        effort: String::new(),
        mode: Mode::Balanced,
        score: 1.0,
        score_margin: None,
        ambiguous: false,
        overridden: false,
        reason: reason.into(),
        ladder: None,
        escalation: 0,
        candidates: vec![],
    }
}

const DEFAULT_REASON: &str =
    "keywords; default model haiku (routing.default_model; /model or --model to choose another)";

fn ok(model: &str) -> Prediction {
    Prediction {
        status: "ok".into(),
        task_kind: Some("refactoring".into()),
        tier: Some("normal".into()),
        difficulty: Some(0.5),
        confidence: Some(0.9),
        role: None,
        model: Some(model.into()),
        provider: Some("anthropic".into()),
        ms: None,
    }
}

fn shadow(dir: &Path, laya: Prediction) -> Shadow {
    let c = crate::jev::classify_local(SECRET, None);
    Shadow::start_with(
        "run",
        SECRET,
        &decision("haiku", DEFAULT_REASON),
        "d-0001",
        &c,
        Some(dir.to_path_buf()),
        move || laya,
    )
}

fn lines(path: &Path) -> Vec<Value> {
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// Every key anywhere in a record, dotted.
fn keys(v: &Value, prefix: &str, out: &mut Vec<String>) {
    if let Value::Object(m) = v {
        for (k, v) in m {
            let name = format!("{prefix}{k}");
            keys(v, &format!("{name}."), out);
            out.push(name);
        }
    }
}

/// The only fields a shadow record may have. A new field must be added here
/// on purpose, after checking it carries no prompt or response content.
const ALLOWED: &[&str] = &[
    "schema_version",
    "type",
    "id",
    "ts",
    "source",
    "prompt_hash",
    "mode",
    "decisions",
    "served",
    "served.model",
    "served.provider",
    "served.default_route",
    "served.classifier",
    "served.task_kind",
    "served.tier",
    "served.difficulty",
    "laya",
    "laya.status",
    "laya.task_kind",
    "laya.tier",
    "laya.difficulty",
    "laya.confidence",
    "laya.role",
    "laya.model",
    "laya.provider",
    "laya.ms",
    "agree",
    "signals",
    "signals.failed_turns",
    "signals.escalate_from",
    "signals.prior_outcome",
    "outcome",
    "final_model",
    "latency_ms",
    "attempts",
    "retries",
    "usage",
    "usage.input",
    "usage.cache_read",
    "usage.cache_write",
    "usage.output",
    "usage_complete",
    "cost_usd",
    "provider_cost_usd",
    // signal
    "decision",
    "signal",
    "verified",
    // replay
    "request",
    "model",
    "error_class",
    "exit_code",
];

#[test]
fn records_hold_no_content() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = shadow(dir.path(), ok("sonnet"));
    s.outcome(Outcome::ToolError, "haiku");
    s.attempt("d-0002");
    s.outcome(Outcome::Completed, "sonnet");
    s.record.usage = Some(Tokens {
        input: 1,
        cache_read: 2,
        cache_write: 3,
        output: 4,
    });
    s.write(Duration::from_secs(5));
    signal_in(dir.path(), "d-0001", "user_again", None).unwrap();
    let planned = Planned {
        request: "s-1".into(),
        prompt_hash: crate::decisions::prompt_hash(SECRET),
        served_model: "haiku".into(),
        laya_model: "sonnet".into(),
        mode: "balanced".into(),
        prompt_found: true,
    };
    let events = json!({"type":"result","is_error":false,"text":SECRET,"cost_usd":0.01,
        "usage":{"input":1,"output":2},"duration_ms":40})
    .to_string();
    append(
        dir.path(),
        REPLAY_LOG,
        &replay_record(&planned, &events, Some(0), Duration::from_millis(50)),
    )
    .unwrap();
    for name in [LOG, REPLAY_LOG] {
        let text = fs::read_to_string(dir.path().join(name)).unwrap();
        assert!(!text.contains("PAYROLL"), "content in {name}: {text}");
        for record in lines(&dir.path().join(name)) {
            let mut found = vec![];
            keys(&record, "", &mut found);
            for k in found {
                assert!(
                    ALLOWED.contains(&k.as_str()),
                    "unexpected field {k} in {record}"
                );
            }
        }
    }
    let r = &lines(&dir.path().join(LOG))[0];
    assert_eq!(r["prompt_hash"], crate::decisions::prompt_hash(SECRET));
    assert_eq!(r["decisions"], json!(["d-0001", "d-0002"]));
    assert_eq!(r["attempts"], 2);
    assert_eq!(r["retries"], 1);
    assert_eq!(r["signals"]["failed_turns"], 1);
    assert_eq!(r["final_model"], "sonnet");
    assert_eq!(r["agree"], false);
    assert_eq!(r["served"]["default_route"], true);
}

#[test]
fn agreement_and_missing_answers() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = shadow(dir.path(), ok("haiku"));
    s.outcome(Outcome::Completed, "haiku");
    s.write(Duration::from_secs(5));
    // No answer in time: logged as not_ready, not waited for.
    let c = crate::jev::classify_local(SECRET, None);
    let (tx, rx) = mpsc::channel::<()>();
    let slow = Shadow::start_with(
        "chat",
        SECRET,
        &decision("haiku", "other"),
        "d-2",
        &c,
        Some(dir.path().to_path_buf()),
        move || {
            let _ = rx.recv_timeout(Duration::from_secs(5));
            ok("opus")
        },
    );
    let t = Instant::now();
    slow.write(Duration::ZERO);
    assert!(t.elapsed() < Duration::from_secs(1));
    let _ = tx.send(());
    // A predictor that dies is a failure, not a hang.
    let dead = Shadow::start_with(
        "run",
        SECRET,
        &decision("haiku", DEFAULT_REASON),
        "d-3",
        &c,
        Some(dir.path().to_path_buf()),
        || panic!("predictor died"),
    );
    dead.write(Duration::from_secs(5));
    let all = lines(&dir.path().join(LOG));
    assert_eq!(all[0]["agree"], true);
    assert_eq!(all[0]["laya"]["status"], "ok");
    assert!(all[0]["laya"]["ms"].is_u64());
    assert_eq!(all[1]["laya"]["status"], "not_ready");
    assert_eq!(all[1]["agree"], Value::Null);
    assert_eq!(all[1]["served"]["default_route"], false);
    // Never ran: no attempts counted.
    assert_eq!(all[1]["attempts"], 0);
    assert_eq!(all[1]["outcome"], Value::Null);
    assert_eq!(all[2]["laya"]["status"], "failed");
}

#[test]
fn rotates_past_the_cap() {
    let dir = tempfile::tempdir().unwrap();
    let record = json!({"type": "request", "pad": "x".repeat(100)});
    for _ in 0..12 {
        append_capped(dir.path(), LOG, &record, 250).unwrap();
    }
    // Two records a file; the live one and KEEP rotated copies, no more.
    let files = log_files(dir.path(), LOG);
    assert_eq!(files.len(), 1 + KEEP, "{files:?}");
    assert_eq!(files.last().unwrap(), &dir.path().join(LOG));
    assert!(!rotated(dir.path(), LOG, KEEP + 1).exists());
    for f in files {
        assert!(fs::metadata(&f).unwrap().len() <= 250);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(dir.path().join(LOG))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o077, 0, "only the user reads the log");
    }
}

fn request(id: &str, served: &str, laya: Option<&str>, default_route: bool) -> Request {
    Request {
        id: id.into(),
        kind: "request".into(),
        prompt_hash: crate::decisions::prompt_hash(id),
        mode: "balanced".into(),
        served: Served {
            model: served.into(),
            default_route,
            ..Default::default()
        },
        laya: Prediction {
            status: if laya.is_some() { "ok" } else { "unavailable" }.into(),
            model: laya.map(str::to_string),
            ..Default::default()
        },
        agree: laya.map(|l| l == served),
        ..Default::default()
    }
}

#[test]
fn replay_plans_only_new_disagreements() {
    let log: String = [
        serde_json::to_string(&request("a", "haiku", Some("sonnet"), true)).unwrap(),
        serde_json::to_string(&request("b", "haiku", Some("haiku"), true)).unwrap(),
        serde_json::to_string(&request("c", "haiku", None, true)).unwrap(),
        serde_json::to_string(&request("d", "opus", Some("sonnet"), false)).unwrap(),
        serde_json::to_string(&request("e", "haiku", Some("opus"), true)).unwrap(),
        r#"{"type":"signal","decision":"d-1","signal":"user_again"}"#.into(),
        "not json".into(),
    ]
    .join("\n");
    let reqs = requests(&log);
    assert_eq!(reqs.len(), 5);
    let prompts = read_prompts("\"a\"\n{\"prompt\": \"d\"}\n\n").unwrap();
    let done = replayed(r#"{"type":"replay","request":"e"}"#);
    let p = plan(&reqs, &prompts, &done, false);
    assert_eq!(p.len(), 1);
    assert_eq!(p[0].request, "a");
    assert_eq!(p[0].laya_model, "sonnet");
    assert!(p[0].prompt_found);
    let all = plan(&reqs, &HashMap::new(), &HashSet::new(), true);
    let ids: Vec<_> = all.iter().map(|p| p.request.as_str()).collect();
    assert_eq!(ids, ["a", "d", "e"]);
    assert!(all.iter().all(|p| !p.prompt_found));
    assert!(read_prompts("{\"text\": 1}").is_err());
}

#[test]
fn replay_reads_the_result_event() {
    let p = Planned {
        request: "s-1".into(),
        prompt_hash: "h".into(),
        served_model: "haiku".into(),
        laya_model: "sonnet".into(),
        mode: "balanced".into(),
        prompt_found: true,
    };
    let ok = [
        json!({"type":"route","model":"sonnet"}).to_string(),
        json!({"type":"result","is_error":false,"error_class":null,"cost_usd":0.02,
            "usage":{"input":10,"cache_read":0,"cache_write":0,"output":5},"duration_ms":900})
        .to_string(),
    ]
    .join("\n");
    let r = replay_record(&p, &ok, Some(0), Duration::from_secs(2));
    assert_eq!(r.outcome.as_deref(), Some("completed"));
    assert_eq!(r.latency_ms, Some(900));
    assert_eq!(r.cost_usd, Some(0.02));
    assert_eq!(r.usage.unwrap().output, 5);
    let limited = json!({"type":"result","is_error":true,"error_class":"rate_limited"}).to_string();
    let r = replay_record(&p, &limited, Some(3), Duration::from_secs(2));
    assert_eq!(r.outcome.as_deref(), Some("limit"));
    let none = replay_record(&p, "", None, Duration::from_millis(7));
    assert_eq!(none.outcome, None);
    assert_eq!(none.latency_ms, None);
    assert_eq!(none.error_class.as_deref(), Some("no_result"));
    assert!(inconclusive(none.error_class.as_deref()));
}

#[test]
fn flag_off_is_off_and_absent_from_the_config() {
    let mut cfg = Config::from_defaults().unwrap();
    assert!(!cfg.inner.routing.laya_shadow);
    assert!(!enabled(&cfg));
    let printed = toml::to_string(&cfg.inner).unwrap();
    assert!(!printed.contains("laya_shadow"), "{printed}");
    // On, but Laya is serving already, or is not installed: still off.
    cfg.inner.routing.laya_shadow = true;
    let empty = tempfile::tempdir().unwrap();
    cfg.inner.classifier.model_dir = Some(empty.path().to_path_buf());
    assert!(!enabled(&cfg));
    fs::write(empty.path().join("model.onnx"), "x").unwrap();
    assert!(enabled(&cfg));
    cfg.inner.classifier.backend = ClassifierBackend::Laya;
    assert!(!enabled(&cfg));
    let parsed: crate::config::RoutingConfig = toml::from_str("laya_shadow = true").unwrap();
    assert!(parsed.laya_shadow);
}
