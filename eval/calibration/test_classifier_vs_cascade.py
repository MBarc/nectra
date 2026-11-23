#!/usr/bin/env python3
"""Small assert-based tests for the helpers in classifier_vs_cascade.py (no model calls, no data files).
Run: python3 test_classifier_vs_cascade.py   (also collected by pytest)."""
import random
import classifier_vs_cascade as C


def task(runs, fam="f"):
    # runs: model -> (passed, cost, failed_turn)
    return {"family": fam, "runs": {m: [p, c, f, 0] for m, (p, c, f) in runs.items()}}


T = {
    "a": task({"luna": (True, 1, False), "haiku": (True, 2, False), "sonnet": (True, 4, False)}, "x"),   # cheapest pass = luna
    "b": task({"luna": (False, 1, False), "haiku": (True, 2, False), "sonnet": (True, 4, False)}, "x"),  # haiku
    "c": task({"luna": (False, 1, False), "haiku": (False, 2, False), "sonnet": (True, 4, False)}, "y"), # sonnet
    "d": task({"luna": (False, 1, False), "haiku": (False, 2, False), "sonnet": (False, 4, False)}, "y"),# nobody
}
IDS = sorted(T); LAD = ["luna", "haiku", "sonnet"]
CP = {i: min(((T[i]["runs"][m][1], m) for m in LAD if T[i]["runs"][m][0]), default=None) for i in IDS}
FAM = {i: T[i]["family"] for i in IDS}


def test_casc_charges_every_attempt():
    assert C.casc(T, "c", LAD) == (True, 7, 3, "sonnet")
    assert C.casc(T, "d", LAD) == (False, 7, 3, None)


def test_cost_buckets_sum_to_total_with_under_routed_spend():
    # always-luna: a passes; b, c fail (under-routed: a model passes them); d is nobody-passed
    r = {i: C.casc(T, i, ["luna"]) for i in IDS}
    b = C.cost_buckets(T, IDS, r, CP)
    total = sum(r[i][1] for i in IDS) / len(IDS)
    assert abs(sum(b.values()) - total) < 1e-12
    assert abs(b["under"] - 2 / 4) < 1e-12 and abs(b["nobody"] - 1 / 4) < 1e-12 and abs(b["base"] - 1 / 4) < 1e-12
    # a full cascade: attempts and overshoot are separate, still summing
    r = {i: C.casc(T, i, ["haiku", "sonnet"]) for i in IDS}
    b = C.cost_buckets(T, IDS, r, CP)
    assert abs(sum(b.values()) - sum(r[i][1] for i in IDS) / len(IDS)) < 1e-12
    assert abs(b["overshoot"] - (1 / 4)) < 1e-12      # a: haiku(2) vs luna(1)


def G(verdicts):
    return {"g": {f"{i}|{m}": {"verdict": v, "cost_usd": 0.5, "wall_s": 2.0} for (i, m), v in verdicts.items()}}


def test_replay_scores_final_answer_and_counts_false_alarm_loss():
    # task a: luna correct, grader falsely FAILs it, haiku (last rung) is correct too -> pass, not lost
    ok, spent, lat, lost = C.replay_cascade(T, G({("a", "luna"): "FAIL"}), "a", ["luna", "haiku"], "g")
    assert ok and not lost and spent == 1 + 0.5 + 2 and lat == 2.0
    # a correct luna answer rejected, the next rung's answer is wrong -> pass is LOST
    T2 = {"e": task({"luna": (True, 1, False), "haiku": (False, 2, False)})}
    ok, spent, lat, lost = C.replay_cascade(T2, G({("e", "luna"): "FAIL"}), "e", ["luna", "haiku"], "g")
    assert (not ok) and lost
    # a wrong answer accepted: failed pass but not a false-alarm loss
    ok, _, _, lost = C.replay_cascade(T, G({("b", "luna"): "PASS"}), "b", ["luna", "haiku"], "g")
    assert (not ok) and not lost
    # missing verdict -> task dropped
    assert C.replay_cascade(T, G({}), "a", ["luna", "haiku"], "g") is None
    # g=None: only failed turns escalate
    T3 = {"f": task({"luna": (False, 1, True), "haiku": (True, 2, False)})}
    assert C.replay_cascade(T3, {}, "f", ["luna", "haiku"], None)[:2] == (True, 3)
    assert C.replay_cascade(T, {}, "b", ["luna", "haiku"], None)[:2] == (False, 1)


def test_bootstrap_stays_inside_sparse_cohort_and_is_ordered():
    cohort = ["a", "c"]
    seen = []
    lo, hi = C.bootstrap(lambda s: (seen.append(set(s)), len(s))[1], cohort, FAM, random.Random(1), False, boot=200)
    assert all(x <= set(cohort) and x for x in seen)          # never empty, never outside the cohort
    assert lo <= hi


def test_paired_diff_identical_is_zero_and_sign_is_right():
    a = {i: (1.0, 1.0) for i in IDS}
    d = C.paired_diff(a, a, FAM, boot=200)
    assert d["dpass"] == 0 and d["dcost"] == 0 and d["pass_ci_task"] == (0, 0) and d["wins_a"] == d["wins_b"] == 0
    b = {i: (0.0, 2.0) for i in IDS}
    d = C.paired_diff(a, b, FAM, boot=200)
    assert d["dpass"] == 1 and d["dcost"] == -1 and d["wins_a"] == 4 and d["pass_ci_fam"][0] > 0 and d["cost_ci_task"][1] < 0
    d = C.paired_diff({"a": (1.0, 1.0), "b": (1.0, 1.0)}, {"b": (0.0, 0.0), "z": (0.0, 0.0)}, FAM | {"z": "z"}, boot=50)
    assert d["n"] == 1                                          # only the shared task


def test_real_pool_includes_plain_cascades_and_excludes_free_and_partial():
    ref = {("haiku-first", "real: failed turns only (d=0)"): (.78, .0105, 0, 194),
           ("haiku-first", "objective check (d=1, free)"): (.88, .0649, 0, 194),
           ("luna-first", "claude-opus-5-5 (measured)"): (.71, .09, 8, 7)}
    ref2 = {("always-sonnet", "no escalation"): (.778, .0862, 0, 194),
            ("laya tier-start", "free objective check (d=1; earlier rows)"): (.88, .08, 0, 194)}
    pool = C.real_pool(ref, ref2, n_all=194)
    assert set(pool) == {("haiku-first", "real: failed turns only (d=0)"), ("always-sonnet", "no escalation")}


if __name__ == "__main__":
    n = 0
    for k, v in sorted(globals().items()):
        if k.startswith("test_") and callable(v): v(); n += 1
    print(f"{n} tests passed")
