#!/usr/bin/env python3
"""Paired summary of a Laya shadow evaluation (docs/routing.md, "Laya shadow mode"). No model calls.

  python3 shadow_report.py --log DIR_OR_FILE [--log ...] [--verdicts FILE] [--all] [--json]

Each --log is one user's shadow directory (laya-shadow.jsonl, its rotated copies and laya-shadow-replay.jsonl)
or one log file; each counts as one cluster for the per-user interval. Arms, per request:

  haiku  the served request as logged (its outcome, cost, latency).
  laya   identical to the served request where Laya would have started on the same model (agree); on a
         disagreement, the `nectra log shadow-replay` run of Laya's start model; absent until replayed (a replay
         that hit a limit or a harness error is not an outcome). Replayed disagreements stand for all of them,
         weighted by the disagreement rate: replay every disagreement, or a random subset.

Outcome-checked pass comes only from independent checks, never from either arm's escalation signal:
--verdicts FILE, one JSON object per line {"request": "s-...", "arm": "haiku"|"laya", "pass": true|false},
only. (`verified` signals in the log are counted, not used: `nectra run --prior-verified` exists only for attempts
the caller escalated after a failure, so they would bias the haiku arm down.) On an agreement one verdict serves
both arms; a disagreement is in the pass comparison once it is replayed and both arms have a verdict.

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


# A replay that ended this way says nothing about the model (src/shadow.rs `inconclusive`): not an outcome.
INCONCLUSIVE = {"rate_limited", "harness_error", "cancelled", "auth", "model_unavailable", "no_model", "ladder_limit",
                "no_result"}


def load(sources, verdict_rows=(), all_routes=False):
    """-> (rows: {id: row}, stats) for every request with a Laya prediction. A row: cluster, agree, replayed,
    and per arm {pass, cost, latency} (laya None on a disagreement not replayed conclusively)."""
    reqs, replays, stats = {}, {}, collections.Counter()
    for cluster, src in enumerate(sources):
        logs, reps = log_files(src)
        for f in logs + reps:
            for r in read_jsonl(f):
                if r.get("type") == "request":
                    stats["logged"] += 1
                    if not all_routes and not r.get("served", {}).get("default_route"):
                        continue
                    stats["laya_" + (r.get("laya") or {}).get("status", "missing")] += 1
                    reqs[r["id"]] = dict(r, cluster=cluster)
                elif r.get("type") == "signal":
                    stats["signal_" + str(r.get("signal"))] += 1
                elif r.get("type") == "replay":
                    if r.get("error_class") in INCONCLUSIVE:
                        stats["replay_inconclusive"] += 1
                    else:
                        replays[r["request"]] = r   # the latest conclusive replay of a request wins
    given = collections.defaultdict(dict)
    for v in verdict_rows:
        given[v["request"]][v["arm"]] = bool(v["pass"])
    rows = {}
    for i, r in reqs.items():
        if r.get("agree") is None:
            stats["no_prediction"] += 1
            continue
        haiku = dict(cost=r.get("cost_usd"), latency=r.get("latency_ms"), pass_=given[i].get("haiku"))
        if r["agree"]:
            laya = haiku   # one request, one outcome: the same model served it
        elif i in replays:
            rp = replays[i]
            laya = dict(cost=rp.get("cost_usd"), latency=rp.get("latency_ms"), pass_=given[i].get("laya"))
        else:
            laya = None
        rows[i] = dict(cluster=r["cluster"], agree=r["agree"], source=r.get("source"),
                       failed_turns=(r.get("signals") or {}).get("failed_turns", 0),
                       haiku=haiku, laya=laya, replayed=laya is not None and not r["agree"])
    return rows, stats


def wilson(k, n, z=1.96):
    if n == 0:
        return (None, None)
    p = k / n
    d = 1 + z * z / n
    c = (p + z * z / (2 * n)) / d
    h = z * math.sqrt(p * (1 - p) / n + z * z / (4 * n * n)) / d
    return (max(0.0, c - h), min(1.0, c + h))


def bootstrap(stat, ids, cluster_of, cluster, seed=SEED, boot=None):
    """95% percentile interval of stat over resamples of ids (or of whole clusters)."""
    groups = collections.defaultdict(list)
    for i in ids:
        groups[cluster_of[i] if cluster else i].append(i)
    units = list(groups.values())
    boot = boot or BOOT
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


def weighted_median(pairs):
    """pairs: (value, weight). The smallest value at or past half the total weight."""
    pairs = sorted(pairs)
    total, run = sum(w for _, w in pairs), 0.0
    for v, w in pairs:
        run += w
        if run >= total / 2:
            return v
    return None


def summarize(rows, stats=None):
    """Paired arms, weighted so that unreplayed disagreements do not dilute the difference: the Laya arm is the
    served request on agreements and, on disagreements, the replayed ones stand for all of them (each weighs
    disagreements / replayed). That assumes the replayed disagreements are all of them or a random subset."""
    cluster_of = {i: r["cluster"] for i, r in rows.items()}
    clusters = len(set(cluster_of.values()))
    ids = sorted(rows)
    agree = sum(rows[i]["agree"] for i in ids)
    dis = [i for i in ids if not rows[i]["agree"]]
    out = dict(requests=len(ids), clusters=clusters, agree=agree,
               agreement=agree / len(ids) if ids else None, agreement_ci=wilson(agree, len(ids)),
               disagreements=len(dis), replayed=sum(rows[i]["replayed"] for i in dis),
               failed_turn_requests=sum(1 for i in ids if rows[i]["failed_turns"]), stats=dict(stats or {}))

    def has(i, arm, field):
        a = rows[i][arm]
        return a is not None and a[field] is not None

    def both(i, field):
        return has(i, "haiku", field) and has(i, "laya", field)

    def pass_diff(s):
        """P(disagree) x mean paired difference on checked, replayed disagreements."""
        d = [i for i in s if not rows[i]["agree"]]
        checked = [i for i in d if both(i, "pass_")]
        if not s or not checked:
            return None if d else 0.0
        return len(d) / len(s) * sum(rows[i]["laya"]["pass_"] - rows[i]["haiku"]["pass_"] for i in checked) / len(checked)

    # Cost and latency compare the requests that have the served figure (chat has no cost), and latency only
    # `run` requests: there both arms are a whole one-shot task.
    def arm_cost(s):
        h = [i for i in s if has(i, "haiku", "cost")]
        a = [i for i in h if rows[i]["agree"]]
        d = [i for i in h if not rows[i]["agree"]]
        dr = [i for i in d if both(i, "cost")]
        if not h or (d and not dr) or not (a or dr):
            return None
        n = len(a) + len(d)
        laya = (sum(rows[i]["haiku"]["cost"] for i in a)
                + (len(d) / len(dr) * sum(rows[i]["laya"]["cost"] for i in dr) if dr else 0)) / n
        return sum(rows[i]["haiku"]["cost"] for i in h) / len(h), laya

    def arm_p50(s):
        hs = [i for i in s if rows[i]["source"] == "run" and has(i, "haiku", "latency")]
        a = [i for i in hs if rows[i]["agree"]]
        d = [i for i in hs if not rows[i]["agree"]]
        dr = [i for i in d if both(i, "latency")]
        h = [rows[i]["haiku"]["latency"] for i in hs]
        if not h or (d and not dr) or not (a or dr):
            return None
        w = len(d) / len(dr) if dr else 0
        laya = weighted_median([(rows[i]["haiku"]["latency"], 1.0) for i in a]
                               + [(rows[i]["laya"]["latency"], w) for i in dr])
        return statistics.median(h), laya

    def reduction(arms):
        def stat(s):
            v = arms(s)
            return None if v is None or not v[0] else 1 - v[1] / v[0]
        return stat

    checked = [i for i in ids if both(i, "pass_")]
    out["pass"] = dict(n=len(checked), disagreements=sum(not rows[i]["agree"] for i in checked))
    if checked:
        out["pass"].update(
            haiku=sum(rows[i]["haiku"]["pass_"] for i in checked) / len(checked),
            diff=pass_diff(ids), ci_task=bootstrap(pass_diff, ids, cluster_of, False),
            ci_user=bootstrap(pass_diff, ids, cluster_of, True) if clusters > 1 else (None, None))
        if out["pass"]["diff"] is not None:
            out["pass"]["laya"] = out["pass"]["haiku"] + out["pass"]["diff"]
    for name, arms, keys in (("cost", arm_cost, ("haiku", "laya")), ("latency", arm_p50, ("haiku_p50", "laya_p50"))):
        v = arms(ids)
        field = "cost" if name == "cost" else "latency"
        counted = [i for i in ids if has(i, "haiku", field) and (name == "cost" or rows[i]["source"] == "run")]
        out[name] = dict(n=len(counted), replayed=sum(both(i, field) for i in counted if not rows[i]["agree"]))
        if v is not None:
            out[name].update({keys[0]: v[0], keys[1]: v[1]}, reduction=reduction(arms)(ids),
                             ci_task=bootstrap(reduction(arms), ids, cluster_of, False))
    out["decision"], out["why"] = decide(out)
    return out


def decide(s):
    """The predeclared rule: PROMOTE, PARK or INSUFFICIENT, with the reason."""
    p = s["pass"]
    if p["n"] < MIN_PAIRED or p["disagreements"] < MIN_DISAGREE:
        return "INSUFFICIENT", (f"{p['n']} requests with verdicts on both arms ({p['disagreements']} replayed "
                                f"disagreements); the rule needs {MIN_PAIRED} and {MIN_DISAGREE}")
    low = p["ci_task"][0]
    if low is None:
        return "PARK", "no interval for the pass difference"
    if low < -NONINFERIORITY_PP:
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
        f"Requests with a Laya start model: {s['requests']} from {s['clusters']} user log(s) "
        f"({s['stats'].get('no_prediction', 0)} more had none).",
        f"Agreement with the served start model: {s['agree']}/{s['requests']}"
        + (f" = {a:.1%} (95% CI {s['agreement_ci'][0]:.1%}-{s['agreement_ci'][1]:.1%})" if a is not None else ""),
        f"Disagreements: {s['disagreements']}, replayed conclusively: {s['replayed']} (they stand for all of them). Requests with a failed turn: {s['failed_turn_requests']}.",
        "",
        "| Paired measure | n | haiku | Laya | Laya - haiku | 95% CI (tasks) | 95% CI (users) |",
        "| --- | --- | --- | --- | --- | --- | --- |",
    ]
    p, c, l = s["pass"], s["cost"], s["latency"]
    lines.append(f"| Outcome-checked pass | {p['n']} | {p['haiku']:.1%} | {p['laya']:.1%} | "
                 f"{p['diff']:+.3f} | {fmt_ci(p.get('ci_task'))} | {fmt_ci(p.get('ci_user'))} |"
                 if p.get("laya") is not None else f"| Outcome-checked pass | {p['n']} | | | | | |")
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
