#!/usr/bin/env python3
"""Tests for shadow_report.py on synthetic shadow logs (no model calls).
Run: python3 test_shadow_report.py   (also collected by pytest)."""
import json, random, sys, tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import shadow_report as R

R.BOOT = 400   # fewer resamples keep the tests quick; the intervals asserted here are far from their bounds


def req(i, served, laya, cost=0.01, latency=1000, default=True, decisions=None):
    return {"schema_version": 1, "type": "request", "id": i, "ts": 1, "source": "run", "prompt_hash": "h" + i,
            "mode": "balanced", "decisions": decisions or ["d-" + i],
            "served": {"model": served, "default_route": default, "task_kind": "general"},
            "laya": {"status": "ok" if laya else "unavailable", "model": laya},
            "agree": None if laya is None else laya == served, "signals": {"failed_turns": 0},
            "outcome": "completed", "attempts": 1, "retries": 0, "cost_usd": cost, "latency_ms": latency}


def replay(i, model, cost, latency):
    return {"schema_version": 1, "type": "replay", "request": i, "model": model, "outcome": "completed",
            "cost_usd": cost, "latency_ms": latency}


def write(d, name, rows):
    Path(d, name).write_text("\n".join(json.dumps(r) for r in rows) + "\n")


def scenario(d, n_agree, n_dis, laya_pass_rate, laya_cost, laya_latency, seed=1):
    """n_agree agreements and n_dis disagreements; haiku passes 80%, Laya's replays pass laya_pass_rate."""
    rng = random.Random(seed)
    logs, reps, verdicts = [], [], []
    for k in range(n_agree + n_dis):
        i = f"s-{k}"
        dis = k >= n_agree
        logs.append(req(i, "haiku", "sonnet" if dis else "haiku"))
        h = rng.random() < 0.8
        verdicts.append({"request": i, "arm": "haiku", "pass": h})
        if dis:
            reps.append(replay(i, "sonnet", laya_cost, laya_latency))
            verdicts.append({"request": i, "arm": "laya", "pass": rng.random() < laya_pass_rate})
    write(d, R.LOG, logs)
    write(d, R.REPLAY, reps)
    return verdicts


def test_agreement_and_arms():
    with tempfile.TemporaryDirectory() as d:
        write(d, R.LOG, [req("a", "haiku", "haiku"), req("b", "haiku", "sonnet"), req("c", "haiku", None),
                         req("x", "opus", "sonnet", default=False),
                         {"type": "signal", "decision": "d-a", "signal": "verified", "verified": True},
                         {"type": "signal", "decision": "d-b", "signal": "user_again"}])
        write(d, R.REPLAY, [replay("b", "sonnet", 0.002, 400)])
        rows, stats = R.load([d], [{"request": "b", "arm": "haiku", "pass": False},
                                   {"request": "b", "arm": "laya", "pass": True}])
        assert set(rows) == {"a", "b"}, rows                 # c: no Laya model; x: not the default route
        assert rows["a"]["laya"] is rows["a"]["haiku"]       # agreement: one outcome for both arms
        assert rows["a"]["haiku"]["pass_"] is None           # a `verified` signal is counted, never used
        assert stats["signal_verified"] == 1 and stats["signal_user_again"] == 1
        assert rows["b"]["laya"]["cost"] == 0.002 and rows["b"]["replayed"]
        assert stats["laya_unavailable"] == 1 and stats["no_prediction"] == 1
        s = R.summarize(rows, stats)
        assert (s["requests"], s["agree"], s["disagreements"], s["replayed"]) == (2, 1, 1, 1)
        assert s["agreement"] == 0.5
        # Only b is checked; it is one of two requests, so its +1 counts half.
        assert s["pass"]["n"] == 1 and s["pass"]["diff"] == 0.5
        assert s["decision"] == "INSUFFICIENT"
        assert "x" in R.load([d], all_routes=True)[0]


def test_unreplayed_disagreements_do_not_dilute():
    """300 disagreements, 30 replayed, Laya 10 pp worse on them: the difference is about -3.3 pp, not -0.3."""
    with tempfile.TemporaryDirectory() as d:
        logs, reps, verdicts = [], [], []
        for k in range(900):
            i, dis = f"s-{k}", k >= 600
            logs.append(req(i, "haiku", "sonnet" if dis else "haiku"))
            verdicts.append({"request": i, "arm": "haiku", "pass": True})
            if dis and k < 630:
                reps.append(replay(i, "sonnet", 0.001, 100))
                verdicts.append({"request": i, "arm": "laya", "pass": k % 10 != 0})
        write(d, R.LOG, logs)
        write(d, R.REPLAY, reps)
        s = R.summarize(*R.load([d], verdicts))
        assert abs(s["pass"]["diff"] + 0.1 / 3) < 1e-9, s["pass"]
        assert s["pass"]["ci_task"][0] < -0.02
        assert s["decision"] == "PARK", s["why"]
        # Cost: 600 at 0.01, and 300 disagreements standing in at 0.001 each.
        assert abs(s["cost"]["laya"] - (600 * 0.01 + 300 * 0.001) / 900) < 1e-12


def test_requests_without_a_figure_do_not_skew_cost_or_latency():
    with tempfile.TemporaryDirectory() as d:
        logs = [req(f"r{k}", "haiku", "haiku") for k in range(100)]
        logs += [req(f"q{k}", "haiku", "sonnet") for k in range(20)]
        reps = [replay(f"q{k}", "sonnet", 0.005, 500) for k in range(20)]
        write(d, R.LOG, logs)
        write(d, R.REPLAY, reps)
        alone = R.summarize(*R.load([d]))
        chat = [dict(req(f"c{k}", "haiku", "haiku" if k < 100 else "sonnet"), source="chat", cost_usd=None)
                for k in range(200)]
        write(d, R.LOG, logs + chat)
        mixed = R.summarize(*R.load([d]))
        assert abs(alone["cost"]["reduction"] - (1 - (100 * .01 + 20 * .005) / 120 / .01)) < 1e-12
        assert mixed["cost"]["reduction"] == alone["cost"]["reduction"]
        # Chat latency is not a whole task: run requests only.
        assert mixed["latency"]["n"] == 120 and mixed["latency"]["reduction"] == alone["latency"]["reduction"]


def test_inconclusive_replays_are_not_outcomes():
    with tempfile.TemporaryDirectory() as d:
        write(d, R.LOG, [req("a", "haiku", "sonnet")])
        write(d, R.REPLAY, [dict(replay("a", "sonnet", 0.0, 50), error_class="rate_limited", outcome="limit"),
                            dict(replay("a", "sonnet", 0.0, 50), error_class="no_result", outcome=None)])
        rows, stats = R.load([d])
        assert rows["a"]["laya"] is None and stats["replay_inconclusive"] == 2
        s = R.summarize(rows, stats)
        assert "reduction" not in s["cost"] and "reduction" not in s["latency"]


def test_rotated_files_are_read():
    with tempfile.TemporaryDirectory() as d:
        write(d, R.LOG + ".2", [req("old", "haiku", "haiku")])
        write(d, R.LOG + ".1", [req("mid", "haiku", "haiku")])
        write(d, R.LOG, [req("new", "haiku", "haiku")])
        logs, _ = R.log_files(d)
        assert [p.name for p in logs] == [R.LOG + ".2", R.LOG + ".1", R.LOG]
        rows, _ = R.load([d])
        assert set(rows) == {"old", "mid", "new"}


def test_promote_when_noninferior_and_cheaper():
    with tempfile.TemporaryDirectory() as d:
        # Laya's replays pass as often as haiku would, at half the cost.
        v = scenario(d, 150, 60, 1.0, 0.005, 1000)
        s = R.summarize(*R.load([d], v))
        assert s["pass"]["ci_task"][0] >= -0.02, s["pass"]
        assert s["cost"]["reduction"] > 0.1
        # Only the disagreements differ: 60 of 210 at half cost is ~14% cheaper, below 25%.
        assert s["decision"] == "PARK", s["why"]
        v = scenario(d, 40, 160, 1.0, 0.001, 1000)
        s = R.summarize(*R.load([d], v))
        assert s["cost"]["reduction"] >= 0.25
        assert s["decision"] == "PROMOTE", s["why"]


def test_park_when_worse():
    with tempfile.TemporaryDirectory() as d:
        v = scenario(d, 40, 160, 0.5, 0.001, 100)
        s = R.summarize(*R.load([d], v))
        assert s["pass"]["diff"] < -0.1
        assert s["decision"] == "PARK" and "lower bound" in s["why"], s["why"]


def test_latency_alone_can_meet_the_benefit():
    with tempfile.TemporaryDirectory() as d:
        v = scenario(d, 20, 180, 1.0, 0.01, 300)
        s = R.summarize(*R.load([d], v))
        assert abs(s["cost"]["reduction"]) < 1e-9
        assert s["latency"]["reduction"] >= 0.25
        assert s["decision"] == "PROMOTE", s["why"]


def test_user_clusters():
    with tempfile.TemporaryDirectory() as a, tempfile.TemporaryDirectory() as b:
        va = scenario(a, 50, 60, 0.9, 0.002, 500, seed=2)
        vb = scenario(b, 50, 60, 0.9, 0.002, 500, seed=3)
        # Same ids in both logs would collide; give the second user its own.
        for name in (R.LOG, R.REPLAY):
            p = Path(b, name)
            p.write_text(p.read_text().replace('"s-', '"u-'))
        vb = [dict(x, request=x["request"].replace("s-", "u-")) for x in vb]
        s = R.summarize(*R.load([a, b], va + vb))
        assert s["clusters"] == 2 and s["pass"]["n"] == 220
        assert s["pass"]["ci_user"][0] is not None
        md = R.markdown(s)
        assert "Decision (predeclared rule)" in md and "| Outcome-checked pass | 220 |" in md


def test_rule_constants_are_the_predeclared_ones():
    # docs/routing.md states these numbers; changing them after data is not allowed.
    assert (R.NONINFERIORITY_PP, R.MIN_BENEFIT, R.MIN_PAIRED, R.MIN_DISAGREE) == (0.02, 0.25, 100, 20)
    doc = " ".join((Path(__file__).parents[2] / "docs" / "routing.md").read_text().split())
    for phrase in ("2 percentage points", "25%", "100 requests", "20 of them replayed disagreements"):
        assert phrase in doc, phrase


if __name__ == "__main__":
    for name, fn in sorted(globals().items()):
        if name.startswith("test_") and callable(fn):
            fn()
            print("ok:", name)
