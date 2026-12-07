#!/usr/bin/env python3
"""Tests for shadow_report.py on synthetic shadow logs (no model calls).
Run: python3 test_shadow_report.py   (also collected by pytest)."""
import json, random, sys, tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import shadow_report as R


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
        assert set(rows) == {"a", "b", "c"}, rows           # x is not a default-route request
        assert rows["a"]["laya"] == rows["a"]["haiku"]       # agreement: one outcome for both arms
        assert rows["a"]["haiku"]["pass_"] is True           # from the verified signal
        assert rows["b"]["laya"]["cost"] == 0.002 and rows["b"]["replayed"]
        assert rows["c"]["laya"] is None
        assert stats["signal_user_again"] == 1 and stats["laya_unavailable"] == 1
        s = R.summarize(rows, stats)
        assert (s["predicted"], s["agree"], s["disagreements"], s["replayed"]) == (2, 1, 1, 1)
        assert s["agreement"] == 0.5
        assert s["pass"]["n"] == 2 and s["pass"]["diff"] == 0.5
        assert s["decision"] == "INSUFFICIENT"
        rows, _ = R.load([d], all_routes=True)
        assert "x" in rows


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
