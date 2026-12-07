#!/usr/bin/env python3
"""Paired summary of a Laya shadow evaluation (docs/routing.md, "Laya shadow mode"). No model calls.

  python3 shadow_report.py --log DIR_OR_FILE [--log ...] [--verdicts FILE] [--all] [--json]

Each --log is one user's shadow directory (laya-shadow.jsonl, its rotated copies and laya-shadow-replay.jsonl)
or one log file; each counts as one cluster for the per-user interval. Arms, per request:

  haiku  the served request as logged (its outcome, cost, latency).
  laya   identical to the served request where Laya would have started on the same model (agree); on a
         disagreement, the `nectra shadow replay` run of Laya's start model; absent until replayed.

Outcome-checked pass comes only from independent checks, never from either arm's escalation signal:
--verdicts FILE, one JSON object per line {"request": "s-...", "arm": "haiku"|"laya", "pass": true|false},
and `verified` signals in the log (a verifier's verdict on a served decision, `nectra run --prior-verified`),
which count for the haiku arm. A request is in the pass comparison only when both arms have a verdict.

The decision rule is fixed below and in docs/routing.md, before any data was collected. Do not change it
after looking at results."""
import argparse, collections, json, math, random, statistics
from pathlib import Path

# --- Predeclared decision rule (docs/routing.md, "Decision rule"); fixed 2026-12-07, before any data. ---
NONINFERIORITY_PP = 0.02   # Laya arm's pass rate at most 2 pp below haiku: lower 95% paired task CI >= -0.02
MIN_BENEFIT = 0.25         # and at least 25% lower mean $/task, or 25% lower p50 latency (point estimates)
MIN_PAIRED = 100           # precondition: at least this many requests with a verdict on both arms,
MIN_DISAGREE = 20          # of which at least this many are replayed disagreements; otherwise INSUFFICIENT
BOOT, SEED = 4000, 20261207

LOG, REPLAY = "laya-shadow.jsonl", "laya-shadow-replay.jsonl"


def read_jsonl(path):
    out = []
    for line in Path(path).read_text().splitlines():
        line = line.strip()
        if not line:
            continue
        try:
            out.append(json.loads(line))
        except json.JSONDecodeError:
            pass
    return out


def log_files(src):
    """The shadow log files of one source, oldest first, and its replay files."""
    p = Path(src)
    if p.is_file():
        return [p], []
    logs = sorted(p.glob(LOG + ".*"), key=lambda f: -int(f.suffix[1:]) if f.suffix[1:].isdigit() else 0)
    logs += [p / LOG] if (p / LOG).is_file() else []
    replays = sorted(p.glob(REPLAY + ".*"), key=lambda f: -int(f.suffix[1:]) if f.suffix[1:].isdigit() else 0)
    replays += [p / REPLAY] if (p / REPLAY).is_file() else []
    return logs, replays


def load(sources, verdict_rows=(), all_routes=False):
    """-> (requests: {id: row}, stats). A row: cluster, agree, kind, and per arm {pass, cost, latency}."""
    reqs, replays, verified, stats = {}, {}, {}, collections.Counter()
    for cluster, src in enumerate(sources):
        logs, reps = log_files(src)
        for f in logs:
            for r in read_jsonl(f):
                if r.get("type") == "request":
                    stats["logged"] += 1
                    if not all_routes and not r.get("served", {}).get("default_route"):
                        continue
                    stats["laya_" + (r.get("laya") or {}).get("status", "missing")] += 1
                    reqs[r["id"]] = dict(r, cluster=cluster)
                elif r.get("type") == "signal":
                    if r.get("signal") == "verified" and r.get("verified") is not None:
                        verified[r["decision"]] = bool(r["verified"])
                    else:
                        stats["signal_" + str(r.get("signal"))] += 1
                elif r.get("type") == "replay":
                    replays[r["request"]] = r
        for f in reps:
            for r in read_jsonl(f):
                if r.get("type") == "replay":
                    replays[r["request"]] = r   # the latest replay of a request wins
    given = collections.defaultdict(dict)
    for v in verdict_rows:
        given[v["request"]][v["arm"]] = bool(v["pass"])
    rows = {}
    for i, r in reqs.items():
        haiku = dict(cost=r.get("cost_usd"), latency=r.get("latency_ms"),
                     pass_=given[i].get("haiku", next((verified[d] for d in reversed(r.get("decisions", []))
                                                       if d in verified), None)))
        if r.get("agree") is True:
            laya = dict(haiku, pass_=given[i].get("laya", haiku["pass_"]))
        elif r.get("agree") is False and i in replays:
            rp = replays[i]
            laya = dict(cost=rp.get("cost_usd"), latency=rp.get("latency_ms"), pass_=given[i].get("laya"))
        else:
            laya = None
        rows[i] = dict(cluster=r["cluster"], agree=r.get("agree"), kind=r.get("served", {}).get("task_kind"),
                       failed_turns=(r.get("signals") or {}).get("failed_turns", 0),
                       haiku=haiku, laya=laya, replayed=r.get("agree") is False and i in replays)
    return rows, stats


def wilson(k, n, z=1.96):
    if n == 0:
        return (None, None)
    p = k / n
    d = 1 + z * z / n
    c = (p + z * z / (2 * n)) / d
    h = z * math.sqrt(p * (1 - p) / n + z * z / (4 * n * n)) / d
    return (max(0.0, c - h), min(1.0, c + h))


def bootstrap(stat, ids, cluster_of, cluster, seed=SEED, boot=BOOT):
    """95% percentile interval of stat over resamples of ids (or of whole clusters)."""
    groups = collections.defaultdict(list)
    for i in ids:
        groups[cluster_of[i] if cluster else i].append(i)
    units = list(groups.values())
    rng = random.Random(seed)
    out = []
    for _ in range(boot):
        s = [i for u in (rng.choice(units) for _ in units) for i in u]
        v = stat(s)
        if v is not None:
            out.append(v)
    if not out:
        return (None, None)
    out.sort()
    return (out[int(.025 * len(out))], out[max(0, int(.975 * len(out)) - 1)])


def summarize(rows, stats=None):
    cluster_of = {i: r["cluster"] for i, r in rows.items()}
    clusters = len(set(cluster_of.values()))
    predicted = [i for i, r in rows.items() if r["agree"] is not None]
    agree = sum(rows[i]["agree"] for i in predicted)
    out = dict(requests=len(rows), clusters=clusters, predicted=len(predicted), agree=agree,
               agreement=agree / len(predicted) if predicted else None, agreement_ci=wilson(agree, len(predicted)),
               disagreements=len(predicted) - agree,
               replayed=sum(r["replayed"] for r in rows.values()),
               failed_turn_requests=sum(1 for r in rows.values() if r["failed_turns"]),
               stats=dict(stats or {}))

    def paired(field):
        return sorted(i for i, r in rows.items()
                      if r["laya"] is not None and r["haiku"][field] is not None and r["laya"][field] is not None)

    # Outcome-checked pass, paired on tasks.
    ids = paired("pass_")
    dp = lambda s: sum(rows[i]["laya"]["pass_"] - rows[i]["haiku"]["pass_"] for i in s) / len(s)
    out["pass"] = dict(n=len(ids), disagreements=sum(rows[i]["agree"] is False for i in ids))
    if ids:
        out["pass"].update(
            haiku=sum(rows[i]["haiku"]["pass_"] for i in ids) / len(ids),
            laya=sum(rows[i]["laya"]["pass_"] for i in ids) / len(ids),
            diff=dp(ids), ci_task=bootstrap(dp, ids, cluster_of, False),
            ci_user=bootstrap(dp, ids, cluster_of, True) if clusters > 1 else (None, None))

    # Cost: mean $/task, relative reduction 1 - laya/haiku.
    ids = paired("cost")

    def cost_red(s):
        h = sum(rows[i]["haiku"]["cost"] for i in s)
        return None if h <= 0 else 1 - sum(rows[i]["laya"]["cost"] for i in s) / h
    out["cost"] = dict(n=len(ids))
    if ids:
        out["cost"].update(haiku=sum(rows[i]["haiku"]["cost"] for i in ids) / len(ids),
                           laya=sum(rows[i]["laya"]["cost"] for i in ids) / len(ids),
                           reduction=cost_red(ids), ci_task=bootstrap(cost_red, ids, cluster_of, False))

    # Latency: p50, relative reduction.
    ids = paired("latency")

    def lat_red(s):
        h = statistics.median(rows[i]["haiku"]["latency"] for i in s)
        return None if h <= 0 else 1 - statistics.median(rows[i]["laya"]["latency"] for i in s) / h
    out["latency"] = dict(n=len(ids))
    if ids:
        out["latency"].update(haiku_p50=statistics.median(rows[i]["haiku"]["latency"] for i in ids),
                              laya_p50=statistics.median(rows[i]["laya"]["latency"] for i in ids),
                              reduction=lat_red(ids), ci_task=bootstrap(lat_red, ids, cluster_of, False))
    out["decision"], out["why"] = decide(out)
    return out


def decide(s):
    """The predeclared rule: PROMOTE, PARK or INSUFFICIENT, with the reason."""
    p = s["pass"]
    if p["n"] < MIN_PAIRED or p["disagreements"] < MIN_DISAGREE:
        return "INSUFFICIENT", (f"{p['n']} requests with verdicts on both arms ({p['disagreements']} replayed "
                                f"disagreements); the rule needs {MIN_PAIRED} and {MIN_DISAGREE}")
    low = p["ci_task"][0]
    if low is None or low < -NONINFERIORITY_PP:
        return "PARK", f"pass difference CI lower bound {low:+.3f} is below -{NONINFERIORITY_PP:.2f}"
    benefits = [(n, s[n].get("reduction")) for n in ("cost", "latency")]
    met = [n for n, r in benefits if r is not None and r >= MIN_BENEFIT]
    if not met:
        shown = ", ".join(f"{n} {r:+.1%}" if r is not None else f"{n} n/a" for n, r in benefits)
        return "PARK", f"non-inferior, but no benefit reaches {MIN_BENEFIT:.0%} ({shown})"
    return "PROMOTE", f"non-inferior (CI lower bound {low:+.3f}) and {' and '.join(met)} at least {MIN_BENEFIT:.0%} lower"


def fmt_ci(ci, pct=False):
    if ci is None or ci[0] is None:
        return "n/a"
    f = (lambda v: f"{v:+.1%}") if pct else (lambda v: f"{v:+.3f}")
    return f"[{f(ci[0])}, {f(ci[1])}]"


def markdown(s):
    a = s["agreement"]
    lines = [
        "# Laya shadow evaluation",
        "",
        f"Requests: {s['requests']} from {s['clusters']} user log(s); Laya predicted a start model on {s['predicted']}.",
        f"Agreement with the served start model: {s['agree']}/{s['predicted']}"
        + (f" = {a:.1%} (95% CI {s['agreement_ci'][0]:.1%}-{s['agreement_ci'][1]:.1%})" if a is not None else ""),
        f"Disagreements: {s['disagreements']}, replayed: {s['replayed']}. Requests with a failed turn: {s['failed_turn_requests']}.",
        "",
        "| Paired measure | n | haiku | Laya | Laya - haiku | 95% CI (tasks) | 95% CI (users) |",
        "| --- | --- | --- | --- | --- | --- | --- |",
    ]
    p, c, l = s["pass"], s["cost"], s["latency"]
    lines.append(f"| Outcome-checked pass | {p['n']} | {p.get('haiku', 0):.1%} | {p.get('laya', 0):.1%} | "
                 f"{p.get('diff', 0):+.3f} | {fmt_ci(p.get('ci_task'))} | {fmt_ci(p.get('ci_user'))} |"
                 if p["n"] else "| Outcome-checked pass | 0 | | | | | |")
    lines.append(f"| $/task (reduction) | {c['n']} | {c['haiku']:.4f} | {c['laya']:.4f} | "
                 f"{c['reduction']:+.1%} | {fmt_ci(c['ci_task'], True)} | |"
                 if c["n"] and c.get("reduction") is not None else f"| $/task | {c['n']} | | | | | |")
    lines.append(f"| p50 latency ms (reduction) | {l['n']} | {l['haiku_p50']:.0f} | {l['laya_p50']:.0f} | "
                 f"{l['reduction']:+.1%} | {fmt_ci(l['ci_task'], True)} | |"
                 if l["n"] and l.get("reduction") is not None else f"| p50 latency | {l['n']} | | | | | |")
    lines += ["", f"**Decision (predeclared rule): {s['decision']}.** {s['why']}.", ""]
    return "\n".join(lines)


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--log", action="append", required=True, help="a shadow directory or log file (one per user)")
    ap.add_argument("--verdicts", help="JSONL of independent outcome checks")
    ap.add_argument("--all", action="store_true", help="include requests the default route did not choose")
    ap.add_argument("--json", action="store_true")
    a = ap.parse_args(argv)
    verdicts = read_jsonl(a.verdicts) if a.verdicts else []
    rows, stats = load(a.log, verdicts, a.all)
    s = summarize(rows, stats)
    print(json.dumps(s, indent=2) if a.json else markdown(s))


if __name__ == "__main__":
    main()
