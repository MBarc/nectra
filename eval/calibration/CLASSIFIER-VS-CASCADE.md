# Classifier vs cascade (offline, rh-v2, no model calls)

Script: `classifier_vs_cascade.py`; data: `rhv2-snapshot.json` (per-task pass/cost for four models, Laya's predicted kind/tier/difficulty from `nectra route`, the imported table). 194 tasks, one run per model (rep 0).

## Method and assumptions

- Escalation trigger: the recorded objective check failed -> next rung. A cascade's outcome is exact (every task has one recorded run per model, so no independence assumption); a cascade passes if any attempted rung passed.
- Cost = sum of the recorded `cost_usd` of **every attempted rung**, failed ones included. `cost_usd` is nectra's API-equivalent (usage x list prices, `eval/chat-savings/prices.json`, the registry's price table). Subscription capacity and retry latency are not in it. Mean cost per run: luna $0.0055, haiku $0.0077, sonnet $0.0862, opus $0.2169. Cascades climb in that cost order.
- **Detection is free here**: the cascade sees the objective check result. In real use `Completed` is not success, so the real escalation signal is weaker and every cascade row is optimistic by that amount (the classifier-start rows less so, since they escalate less).
- 'laya + table as on master' uses the imported table (`rh-v2-table.nectra.json`, see the provenance note below): non-inferiority certified, which at ~22 tasks per kind leaves **opus only** for every measured kind; unmeasured kinds (architecture, data_analysis, general) and the 27 prompts Laya did not classify fall back to haiku-first. The tier-start rule is a fixed, unfitted rule (no in-sample table), so it is not tuned to these runs.
- Oracle = the cheapest model whose run passed (cost = that single run); on tasks nobody passed it counts a failure at the cheapest run's cost. It is a cost lower bound only **conditional on** achieving every success that is observed to be achievable and attempting every task; a policy allowed to fail or abstain more can cost less.
- **Provenance of the table.** `rh-v2-table.nectra.json` is not in this checkout and not under version control anywhere this repository can point to: it lives in the separate calibration working directory that `--data` reads (`results/rh-v2-table.nectra.json`, next to the original run files, usage records and the nectra build that produced them; none of which are in this repository). Only its flattened ladders are kept here (`table` in `rhv2-snapshot.json`). Each entry in the original carries a basis (harness `rh-v2 objective checks v2`, task-set hash `4b1d779e63f575bf`, measured 2026-11-13), but the certification evidence, recorded prices and production escalation semantics cannot be re-derived from this checkout. The replay consumes stored per-run costs; the price file only affects the prospective verifier estimate.
- **Clustering.** The rh-v2 data carries no project identifier (tasks are standalone fixtures). The only grouping available is the task-id family (rh-code, rh-debug, ... = the authored kind, 9 clusters of 21-23). CIs below are 95% bootstrap percentile intervals, 4000 resamples, seed fixed, shown both **task-level** and **clustered by id family**. Nine clusters is few, so the clustered intervals are rough and the task-level ones are probably too tight; read the pair as a range.
- **Noise data.** `noise-repeat-20261112` holds no complete tasks (every model 0/0), so no flip-rate correction is applied. Differences between policies are judged with paired bootstrap intervals (section 'Paired policy differences'), not by a task-count rule of thumb.

## Policies

| policy | pass | pass 95% CI (task / family) | $/task | $/task 95% CI (task / family) | escalation rate |
|---|---:|---|---:|---|---:|
| laya + table as on master (certified, opus-only) | 155/194 (79.9%) | 0.742-0.856 / 0.694-0.896 | 0.1668 | 0.1469-0.1873 / 0.1150-0.2181 | 7% |
| laya tier-start (simple luna / normal haiku / demanding sonnet, predicted) | 170/194 (87.6%) | 0.830-0.918 / 0.782-0.954 | 0.0799 | 0.0632-0.0994 / 0.0466-0.1248 | 27% |
| tier-start with authored tier (a control, not an upper bound) | 172/194 (88.7%) | 0.840-0.928 / 0.796-0.959 | 0.0832 | 0.0655-0.1022 / 0.0499-0.1264 | 28% |
| haiku-first cascade | 170/194 (87.6%) | 0.830-0.918 / 0.776-0.954 | 0.0649 | 0.0472-0.0842 / 0.0310-0.1108 | 23% |
| luna-first cascade | 174/194 (89.7%) | 0.851-0.938 / 0.818-0.964 | 0.0591 | 0.0414-0.0786 / 0.0280-0.1023 | 51% |
| luna-first, capped at 2 escalations (luna>haiku>sonnet) | 169/194 (87.1%) | 0.825-0.918 / 0.778-0.949 | 0.0272 | 0.0209-0.0336 / 0.0155-0.0412 | 51% |
| sonnet-first cascade | 163/194 (84.0%) | 0.789-0.892 / 0.745-0.929 | 0.1388 | 0.1216-0.1572 / 0.1021-0.1793 | 22% |
| always-opus | 147/194 (75.8%) | 0.696-0.814 / 0.649-0.865 | 0.2169 | 0.2019-0.2333 / 0.1820-0.2598 | 0% |
| oracle (cheapest model that passed) | 174/194 (89.7%) | 0.851-0.938 / 0.812-0.964 | 0.0156 | 0.0105-0.0215 / 0.0113-0.0201 | 0% |

## Where the money and the failures go

Under-routing = tasks the policy failed although some model passed them (cost: lost quality). Nobody-passed tasks are failures no routing could fix. The $/task of every policy is split into parts that **sum to its total**: **cheapest passing run** on the tasks the policy passed (unavoidable); **failed attempts** (cascade steps before the final one, on tasks the policy passed); **overshoot** (the final passing model dearer than the cheapest passing one); **spent on under-routed failures** (all spend on tasks the policy failed although some model passes them); **spent on nobody-passed tasks** (a cascade climbs the whole ladder on them; no routing can fix those tasks, but a cap or a stop rule can stop paying for them).

| policy | under-routing fails | nobody passed | cheapest passing run $/task | failed-attempt cost $/task | overshoot $/task | spent on under-routed failures $/task | spent on nobody-passed tasks $/task | total $/task |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| laya + table as on master (certified, opus-only) | 19 | 20 | 0.0131 | 0.0016 | 0.1003 | 0.0237 | 0.0280 | 0.1668 |
| laya tier-start (simple luna / normal haiku / demanding sonnet, predicted) | 4 | 20 | 0.0147 | 0.0032 | 0.0188 | 0.0059 | 0.0374 | 0.0799 |
| tier-start with authored tier (a control, not an upper bound) | 2 | 20 | 0.0147 | 0.0044 | 0.0229 | 0.0035 | 0.0377 | 0.0832 |
| haiku-first cascade | 4 | 20 | 0.0147 | 0.0031 | 0.0034 | 0.0059 | 0.0379 | 0.0649 |
| luna-first cascade | 0 | 20 | 0.0148 | 0.0054 | 0.0001 | 0.0000 | 0.0389 | 0.0591 |
| luna-first, capped at 2 escalations (luna>haiku>sonnet) | 5 | 20 | 0.0094 | 0.0029 | 0.0001 | 0.0025 | 0.0124 | 0.0272 |
| sonnet-first cascade | 11 | 20 | 0.0144 | 0.0056 | 0.0635 | 0.0184 | 0.0369 | 0.1388 |
| always-opus | 27 | 20 | 0.0123 | 0.0000 | 0.1443 | 0.0338 | 0.0265 | 0.2169 |
| oracle (cheapest model that passed) | 0 | 20 | 0.0148 | 0.0000 | 0.0000 | 0.0000 | 0.0008 | 0.0156 |

## Per authored kind (pass / $ per task; n<20 flagged)

P1 = laya + table as on master (certified, opus-only); P2 = laya tier-start (simple luna / normal haiku / demanding sonnet, predicted); P3 = tier-start with authored tier (a control, not an upper bound); P4 = haiku-first cascade; P5 = luna-first cascade; P6 = luna-first, capped at 2 escalations (luna>haiku>sonnet); P7 = sonnet-first cascade; P8 = always-opus; P9 = oracle (cheapest model that passed)

| kind | n | P1 | P2 | P3 | P4 | P5 | P6 | P7 | P8 | P9 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| code_generation | 21 | 11/21 $0.295 | 12/21 $0.239 | 12/21 $0.238 | 12/21 $0.218 | 13/21 $0.205 | 12/21 $0.072 | 12/21 $0.254 | 11/21 $0.291 | 13/21 $0.027 |
| code_review | 22 | 21/22 $0.154 | 22/22 $0.020 | 22/22 $0.038 | 22/22 $0.010 | 22/22 $0.009 | 22/22 $0.009 | 22/22 $0.087 | 21/22 $0.185 | 22/22 $0.007 |
| debugging | 22 | 20/22 $0.096 | 22/22 $0.028 | 22/22 $0.043 | 22/22 $0.024 | 22/22 $0.023 | 21/22 $0.014 | 21/22 $0.102 | 18/22 $0.192 | 22/22 $0.019 |
| long_context | 22 | 17/22 $0.105 | 18/22 $0.063 | 19/22 $0.080 | 18/22 $0.067 | 20/22 $0.032 | 20/22 $0.019 | 15/22 $0.165 | 14/22 $0.197 | 20/22 $0.009 |
| planning | 22 | 22/22 $0.181 | 22/22 $0.044 | 22/22 $0.030 | 22/22 $0.009 | 22/22 $0.010 | 22/22 $0.010 | 22/22 $0.068 | 22/22 $0.218 | 22/22 $0.007 |
| refactoring | 22 | 13/22 $0.295 | 20/22 $0.089 | 20/22 $0.087 | 20/22 $0.066 | 20/22 $0.071 | 20/22 $0.040 | 19/22 $0.209 | 12/22 $0.348 | 20/22 $0.018 |
| research | 22 | 20/22 $0.039 | 21/22 $0.056 | 21/22 $0.036 | 21/22 $0.022 | 21/22 $0.024 | 20/22 $0.011 | 20/22 $0.076 | 19/22 $0.144 | 21/22 $0.011 |
| tool_use | 20 | 14/20 $0.157 | 15/20 $0.094 | 16/20 $0.093 | 15/20 $0.094 | 16/20 $0.083 | 15/20 $0.035 | 14/20 $0.155 | 13/20 $0.177 | 16/20 $0.019 |
| writing | 21 | 17/21 $0.184 | 18/21 $0.096 | 18/21 $0.112 | 18/21 $0.084 | 18/21 $0.086 | 17/21 $0.038 | 18/21 $0.141 | 17/21 $0.199 | 18/21 $0.023 |

## Where a classifier could beat the cascade

Skipping a cheap rung pays only on tasks that rung fails (saves that rung's cost) and loses on tasks it would have passed (pays the next rung's price). A classifier that flags 'will fail on rung R' with precision p breaks even at p* = (c_next - c_R) / c_next, using mean costs.

| rung R | passes | fails | cost of its failed attempts, $/task (the most skipping can save) | c_R | c_next | break-even precision p* | actual fail share |
|---|---:|---:|---:|---:|---:|---:|---:|
| luna | 96 | 98 | 0.0035 | 0.0055 | 0.0077 | 29% | 51% |
| haiku | 150 | 44 | 0.0021 | 0.0077 | 0.0862 | 91% | 23% |
| sonnet | 151 | 43 | 0.0218 | 0.0862 | 0.2169 | 60% | 22% |

Does Laya's signal predict where a rung fails? AUC (0.5 = no information) of the signal for 'the rung's run failed':

| signal | luna fails | haiku fails | sonnet fails | n |
|---|---:|---:|---:|---:|
| Laya predicted difficulty | 0.55 | 0.49 | 0.43 | 167 |
| authored tier (human label) | 0.57 | 0.46 | 0.47 | 194 |

Laya vs authored labels: kind 118/194, tier 84/194; 27 prompts unclassified (keyword fallback).

## Free failure detection: what nectra's real signal sees

What triggers an escalation in nectra today (`src/chat.rs`, `src/headless.rs`): a **failed turn** (the provider run errored: deadline, rate limit, tool error) steps the task up the ladder; the user can ask for a stronger model (`/model`, a demanding follow-up); and a headless caller passes `--escalate-from` (optionally with `--prior-verified`, a verifier verdict). **Nothing in nectra judges whether a completed answer is right** (`Completed` is not success). In these runs the only recorded signal of that kind is `status == failed` (`error_class`). The objective check is a grader the real system does not have.

Confusion matrix per rung: 'nectra would escalate' = the run's turn failed; truth = the objective check failed (the run did not pass).

| rung | runs | escalate & check failed | escalate & check passed | no escalate & check failed (missed) | no escalate & check passed | recall of check failures |
|---|---:|---:|---:|---:|---:|---:|
| luna | 194 | 0 | 0 | 98 | 96 | 0.0% |
| haiku | 194 | 2 | 0 | 42 | 150 | 4.5% |
| sonnet | 194 | 1 | 0 | 42 | 151 | 2.3% |
| opus | 194 | 1 | 0 | 46 | 147 | 2.1% |

So on these runs the real signal fires on a handful of deadline failures and misses essentially every wrong answer. Cascades re-run with it (a failed turn always escalates; otherwise a wrong answer is accepted with probability 1-d, where d is the share of wrong answers some detector would catch; false alarms assumed zero; expected values are exact, not sampled). d=1 is the oracle check used above; 'real' is d=0 plus the failed-turn trigger.

| cascade | detection of wrong answers | pass (expected) | pass 95% CI (task / family) | $/task | $/task 95% CI (task / family) |
|---|---|---:|---|---:|---|
| luna-first | oracle check (d=1) | 174.0/194 (89.7%) | 0.851-0.938 / 0.812-0.964 | 0.0591 | 0.0419-0.0782 / 0.0265-0.1022 |
| luna-first | d=0.75 | 151.2/194 (77.9%) | 0.734-0.821 / 0.705-0.850 | 0.0327 | 0.0240-0.0425 / 0.0165-0.0536 |
| luna-first | d=0.5 | 130.9/194 (67.5%) | 0.625-0.723 / 0.593-0.754 | 0.0169 | 0.0130-0.0214 / 0.0096-0.0254 |
| luna-first | d=0.25 | 112.6/194 (58.1%) | 0.521-0.639 / 0.486-0.679 | 0.0088 | 0.0072-0.0107 / 0.0058-0.0125 |
| luna-first | **real: failed turns only** | 96.0/194 (49.5%) | 0.423-0.567 / 0.374-0.605 | 0.0055 | 0.0048-0.0061 / 0.0039-0.0074 |
| haiku-first | oracle check (d=1) | 170.0/194 (87.6%) | 0.830-0.923 / 0.784-0.954 | 0.0649 | 0.0472-0.0856 / 0.0313-0.1105 |
| haiku-first | d=0.75 | 164.3/194 (84.7%) | 0.802-0.894 / 0.744-0.932 | 0.0448 | 0.0330-0.0572 / 0.0227-0.0742 |
| haiku-first | d=0.5 | 159.2/194 (82.1%) | 0.771-0.870 / 0.713-0.912 | 0.0291 | 0.0221-0.0367 / 0.0161-0.0447 |
| haiku-first | d=0.25 | 154.8/194 (79.8%) | 0.742-0.851 / 0.694-0.891 | 0.0177 | 0.0134-0.0232 / 0.0108-0.0254 |
| haiku-first | **real: failed turns only** | 151.0/194 (77.8%) | 0.716-0.835 / 0.670-0.878 | 0.0105 | 0.0072-0.0155 / 0.0062-0.0158 |

With the real signal a cascade is essentially its first rung (a failed turn is the only trigger; luna alone 96/194, haiku alone 150/194): the cascade's whole pass-rate advantage comes from a detector the system does not have. Any real deployment needs a verifier (tests, a grader model, the user), and its recall d sets the result between the d=0 and d=1 rows.

**What is missing, and the minimal re-run.** Not recorded: any automated verdict on a completed answer (a verifier result, a test run by nectra, a user reaction). Recorded and usable: `status`, `error_class`, `answer_chars`, the answer text (`*.answer.md`) and the objective check. To measure a real verifier's recall d and false-alarm rate, no task or model needs re-running: grade the saved answers. 776 answers, about 0.84M input and 0.12M output tokens (chars/4, 400 tokens of rubric and 150 of verdict per answer). At the registry's list prices the whole set costs, by grader: haiku $0.14; sonnet $2.84; opus $5.69. Comparing each verdict with the objective check gives d and the false-alarm rate to plug into the table above.

## Stop rule: capping escalations

Oracle check as the trigger. 'Nobody-passed' = the 20 tasks no model passes; they climb the whole ladder under no cap. Pass lost = tasks the uncapped cascade passes and the capped one does not.

| cascade | cap (max escalations) | pass | pass lost vs no cap | $/task | $/task saved | spent on nobody-passed $/task | saved there |
|---|---:|---:|---:|---:|---:|---:|---:|
| luna-first | 0 | 96/194 | 78 | 0.0055 | 0.0537 | 0.0010 | 0.0379 |
| luna-first | 1 | 159/194 | 15 | 0.0100 | 0.0491 | 0.0019 | 0.0369 |
| luna-first | 2 | 169/194 | 5 | 0.0272 | 0.0319 | 0.0124 | 0.0265 |
| luna-first | 3 (= no cap) | 174/194 | 0 | 0.0591 | 0.0000 | 0.0389 | 0.0000 |
| haiku-first | 0 | 150/194 | 20 | 0.0077 | 0.0572 | 0.0010 | 0.0369 |
| haiku-first | 1 | 165/194 | 5 | 0.0291 | 0.0358 | 0.0114 | 0.0265 |
| haiku-first | 2 (= no cap) | 170/194 | 0 | 0.0649 | 0.0000 | 0.0379 | 0.0000 |

## Measured verifiers: grading the saved answers

Each grader saw only the task prompt, the task's fixture files, the human rubric text and the answer (`verifier-prompt.md`, same for every grader, run through the `claude` CLI with no tools). It never saw the objective check, `must_labels`, the model name or any nectra metadata. Model/provider names in the answer text were redacted unless the task or its files use the same word (`verifier-redactions.json` logs every redaction with context). Verdict FAIL = the grader would escalate. **d** = P(FAIL | objective check failed) (recall of wrong answers); **false alarm** = P(FAIL | objective check passed). Intervals are Wilson 95%. Grader ERROR verdicts (unparseable) are excluded from rates and treated as accept in cascades. `n<20` cells are flagged.

Blinding log: 9 of 788 graded answers needed a redaction (19 strings; mostly product or model names inside answers). Self-identification phrases are in the log, not hidden.

### Recall and false alarms per producing model (self-graded shown separately from cross-graded)

| grader | producing model | self/cross | wrong answers n | d (recall) | 95% CI | correct answers n | false alarm | 95% CI | errors |
|---|---|---|---:|---:|---|---:|---:|---|---:|
| claude-haiku-5-5 | luna | cross | 98 | 77.6% | 0.68-0.85 | 95 | 45.3% | 0.36-0.55 | 1 |
| claude-haiku-5-5 | haiku | SELF | 44 | 40.9% | 0.28-0.56 | 150 | 16.7% | 0.12-0.23 | 0 |
| claude-haiku-5-5 | sonnet | cross | 43 | 32.6% | 0.20-0.47 | 151 | 20.5% | 0.15-0.28 | 0 |
| claude-haiku-5-5 | opus | cross | 47 | 34.0% | 0.22-0.48 | 147 | 17.0% | 0.12-0.24 | 0 |
| claude-opus-5-5 | luna | cross | 15 ⚠ n<20 | 93.3% | 0.70-0.99 | 9 | 44.4% | 0.19-0.73 | 0 |
| claude-opus-5-5 | haiku | cross | 3 ⚠ n<20 | 33.3% | 0.06-0.79 | 22 | 13.6% | 0.05-0.33 | 0 |
| claude-opus-5-5 | sonnet | cross | 3 ⚠ n<20 | 100.0% | 0.44-1.00 | 22 | 45.5% | 0.27-0.65 | 0 |
| claude-opus-5-5 | opus | SELF | 7 ⚠ n<20 | 28.6% | 0.08-0.64 | 18 | 16.7% | 0.06-0.39 | 0 |
| claude-sonnet-5-5 | luna | cross | 98 | 76.5% | 0.67-0.84 | 96 | 44.8% | 0.35-0.55 | 0 |
| claude-sonnet-5-5 | haiku | cross | 44 | 38.6% | 0.26-0.53 | 150 | 16.7% | 0.12-0.23 | 0 |
| claude-sonnet-5-5 | sonnet | SELF | 43 | 44.2% | 0.30-0.59 | 151 | 19.9% | 0.14-0.27 | 0 |
| claude-sonnet-5-5 | opus | cross | 47 | 40.4% | 0.28-0.55 | 147 | 12.9% | 0.08-0.19 | 0 |

Pooled over all producing models, and split self vs cross:

| grader | scope | wrong n | d | correct n | false alarm |
|---|---|---:|---:|---:|---:|
| claude-haiku-5-5 | all | 232 | 53.4% (0.47-0.60) | 543 | 22.8% (0.20-0.27) |
| claude-haiku-5-5 | self only | 44 | 40.9% (0.28-0.56) | 150 | 16.7% (0.12-0.23) |
| claude-haiku-5-5 | cross only | 188 | 56.4% (0.49-0.63) | 393 | 25.2% (0.21-0.30) |
| claude-opus-5-5 | all | 28 | 71.4% (0.53-0.85) | 71 | 28.2% (0.19-0.40) |
| claude-opus-5-5 | self only | 7 | 28.6% (0.08-0.64) | 18 | 16.7% (0.06-0.39) |
| claude-opus-5-5 | cross only | 21 | 85.7% (0.65-0.95) | 53 | 32.1% (0.21-0.45) |
| claude-sonnet-5-5 | all | 232 | 56.0% (0.50-0.62) | 544 | 21.5% (0.18-0.25) |
| claude-sonnet-5-5 | self only | 43 | 44.2% (0.30-0.59) | 151 | 19.9% (0.14-0.27) |
| claude-sonnet-5-5 | cross only | 189 | 58.7% (0.52-0.66) | 393 | 22.1% (0.18-0.27) |

### Per authored kind (all producing models pooled; n = wrong answers / correct answers; n<20 flagged)

| grader | kind | wrong n | d | correct n | false alarm |
|---|---|---:|---:|---:|---:|
| claude-haiku-5-5 | code_generation | 42 | 64% | 42 | 55% |
| claude-haiku-5-5 | code_review | 8 ⚠ n<20 | 12% | 80 | 5% |
| claude-haiku-5-5 | debugging | 15 ⚠ n<20 | 60% | 72 | 35% |
| claude-haiku-5-5 | long_context | 34 | 26% | 54 | 13% |
| claude-haiku-5-5 | planning | 12 ⚠ n<20 | 92% | 76 | 17% |
| claude-haiku-5-5 | refactoring | 37 | 70% | 51 | 49% |
| claude-haiku-5-5 | research | 20 | 55% | 68 | 7% |
| claude-haiku-5-5 | tool_use | 32 | 41% | 48 | 19% |
| claude-haiku-5-5 | writing | 32 | 53% | 52 | 25% |
| claude-opus-5-5 | code_generation | 4 ⚠ n<20 | 75% | 4 ⚠ n<20 | 50% |
| claude-opus-5-5 | code_review | 1 ⚠ n<20 | 0% | 11 ⚠ n<20 | 18% |
| claude-opus-5-5 | debugging | 2 ⚠ n<20 | 100% | 13 ⚠ n<20 | 38% |
| claude-opus-5-5 | long_context | 2 ⚠ n<20 | 0% | 8 ⚠ n<20 | 25% |
| claude-opus-5-5 | planning | 2 ⚠ n<20 | 100% | 9 ⚠ n<20 | 22% |
| claude-opus-5-5 | refactoring | 5 ⚠ n<20 | 80% | 8 ⚠ n<20 | 50% |
| claude-opus-5-5 | research | 5 ⚠ n<20 | 80% | 7 ⚠ n<20 | 0% |
| claude-opus-5-5 | tool_use | 5 ⚠ n<20 | 80% | 6 ⚠ n<20 | 17% |
| claude-opus-5-5 | writing | 2 ⚠ n<20 | 50% | 5 ⚠ n<20 | 40% |
| claude-sonnet-5-5 | code_generation | 42 | 62% | 42 | 45% |
| claude-sonnet-5-5 | code_review | 8 ⚠ n<20 | 25% | 80 | 4% |
| claude-sonnet-5-5 | debugging | 15 ⚠ n<20 | 40% | 73 | 26% |
| claude-sonnet-5-5 | long_context | 34 | 32% | 54 | 13% |
| claude-sonnet-5-5 | planning | 12 ⚠ n<20 | 92% | 76 | 22% |
| claude-sonnet-5-5 | refactoring | 37 | 73% | 51 | 31% |
| claude-sonnet-5-5 | research | 20 | 55% | 68 | 4% |
| claude-sonnet-5-5 | tool_use | 32 | 31% | 48 | 17% |
| claude-sonnet-5-5 | writing | 32 | 81% | 52 | 48% |

### Grader cost, tokens and latency actually used

Cost is what the CLI reported per call (list-price equivalent; it ran on the subscription). Tokens include cache reads and writes. Latency = wall seconds per graded answer.

| grader | answers graded | total cost | $/answer | input tokens | output tokens | latency p50 / p90 / max (s) |
|---|---:|---:|---:|---:|---:|---|
| claude-haiku-5-5 | 788 | $0.70 | 0.0009 | 2,708,409 | 564,630 | 8.1 / 11.7 / 25.4 |
| claude-opus-5-5 | 100 | $3.32 | 0.0332 | 399,330 | 44,727 | 7.8 / 12.9 / 16.8 |
| claude-sonnet-5-5 | 788 | $11.11 | 0.0141 | 2,965,280 | 283,812 | 7.6 / 10.6 / 23.9 |

### Cascades driven by the measured verdicts

Exact replay: at each rung except the last, the grader's actual verdict on that actual answer decides (FAIL, or a failed turn, escalates). **The final accepted answer is scored**, with no knowledge of which earlier answers were correct (counting 'any attempted answer passed' would smuggle in the oracle). So a false alarm costs money and **can also lose a pass**: a correct answer is rejected and the next rung's answer is wrong. The 'lost to false alarm' column counts those tasks; a missed wrong answer is accepted and counts as a failed pass. Cost = the runs + the grader's actual cost for each graded answer, added to every graded rung. Added seconds = the grader's wall time on each graded answer (the model's own run time is not counted). Graders only cover the answers they graded; tasks with a missing verdict are dropped from that row (n shown).

| cascade | signal | tasks | pass | lost to false alarm | pass 95% CI (task / family) | $/task | $/task 95% CI (task / family) | added grader s/task |
|---|---|---:|---:|---:|---|---:|---|---:|
| luna-first | real: failed turns only (d=0) | 194 | 96/194 (49.5%) | 0 | 0.423-0.567 / 0.377-0.607 | 0.0055 | 0.0048-0.0062 / 0.0039-0.0073 | 0.0 |
| luna-first | objective check (d=1, free) | 194 | 174/194 (89.7%) | 0 | 0.856-0.938 / 0.812-0.960 | 0.0591 | 0.0421-0.0784 / 0.0282-0.0998 | 0.0 |
| luna-first | claude-haiku-5-5 (measured) | 194 | 141/194 (72.7%) | 5 | 0.660-0.789 / 0.635-0.818 | 0.0494 | 0.0357-0.0654 / 0.0197-0.0873 | 15.1 |
| luna-first | claude-opus-5-5 (measured) | 7 (partial cohort, not comparable) | 5/7 (71.4%) | 0 | 0.429-1.000 / 0.333-1.000 | 0.0936 | 0.0260-0.2195 / 0.0251-0.2002 | 8.4 |
| luna-first | claude-sonnet-5-5 (measured) | 194 | 142/194 (73.2%) | 9 | 0.670-0.794 / 0.640-0.815 | 0.0851 | 0.0645-0.1070 / 0.0483-0.1275 | 13.1 |
| haiku-first | real: failed turns only (d=0) | 194 | 151/194 (77.8%) | 0 | 0.722-0.835 / 0.672-0.878 | 0.0105 | 0.0071-0.0159 / 0.0062-0.0160 | 0.0 |
| haiku-first | objective check (d=1, free) | 194 | 170/194 (87.6%) | 0 | 0.830-0.923 / 0.781-0.954 | 0.0649 | 0.0477-0.0844 / 0.0310-0.1095 | 0.0 |
| haiku-first | claude-haiku-5-5 (measured) | 194 | 152/194 (78.4%) | 3 | 0.727-0.840 / 0.679-0.878 | 0.0516 | 0.0373-0.0675 / 0.0222-0.0855 | 10.6 |
| haiku-first | claude-opus-5-5 (measured) | 23 (partial cohort, not comparable) | 20/23 (87.0%) | 0 | 0.739-1.000 / 0.684-1.000 | 0.1143 | 0.0397-0.2368 / 0.0364-0.1945 | 8.8 |
| haiku-first | claude-sonnet-5-5 (measured) | 194 | 150/194 (77.3%) | 7 | 0.711-0.830 / 0.660-0.878 | 0.0826 | 0.0615-0.1057 / 0.0494-0.1199 | 9.5 |

Reference rows (no verifier): laya + table as on master 155/194 at $0.1668; laya tier-start 170/194 at $0.0799; always-opus 147/194 at $0.2169; haiku alone 150/194 at $0.0077; luna alone 96/194 at $0.0055.


### Like for like: Laya policies and single-model references under realistic signals

The earlier Laya rows (tier-start 170/194, table on master 155/194) escalate on the **free objective check**. Here every escalating policy is replayed with the same signals and the same method as the cascades above: real (failed turns only, d=0) and each measured grader (haiku, sonnet; the opus sample covers too few answers). 'Start rung only' rows never escalate and need no signal. CIs are task-level / family-clustered; added s/task is grader wall time.

| policy | signal | tasks | pass | lost to false alarm | pass 95% CI (task / family) | $/task | $/task 95% CI (task / family) | added grader s/task |
|---|---|---:|---:|---:|---|---:|---|---:|
| laya tier-start (predicted tier) | free objective check (d=1; earlier rows) | 194 | 170/194 (87.6%) | - | 0.830-0.923 / 0.783-0.954 | 0.0799 | 0.0626-0.0989 / 0.0473-0.1248 | 0.0 |
| laya tier-start (predicted tier) | real: failed turns only (d=0) | 194 | 143/194 (73.7%) | 0 | 0.670-0.799 / 0.632-0.848 | 0.0314 | 0.0246-0.0393 / 0.0195-0.0438 | 0.0 |
| laya tier-start (predicted tier) | claude-haiku-5-5 (measured) | 194 | 149/194 (76.8%) | 4 | 0.711-0.825 / 0.658-0.863 | 0.0738 | 0.0578-0.0910 / 0.0388-0.1177 | 10.6 |
| laya tier-start (predicted tier) | claude-sonnet-5-5 (measured) | 194 | 146/194 (75.3%) | 8 | 0.691-0.814 / 0.634-0.867 | 0.1049 | 0.0839-0.1282 / 0.0657-0.1487 | 9.6 |
| laya + table on master (certified, opus-only) | free objective check (d=1; earlier rows) | 194 | 155/194 (79.9%) | - | 0.742-0.856 / 0.694-0.897 | 0.1668 | 0.1468-0.1872 / 0.1161-0.2195 | 0.0 |
| laya + table on master (certified, opus-only) | real: failed turns only (d=0) | 194 | 147/194 (75.8%) | 0 | 0.696-0.820 / 0.653-0.863 | 0.1533 | 0.1337-0.1741 / 0.0990-0.2104 | 0.0 |
| laya + table on master (certified, opus-only) | claude-haiku-5-5 (measured) | 194 | 149/194 (76.8%) | 0 | 0.706-0.830 / 0.663-0.872 | 0.1604 | 0.1404-0.1812 / 0.1075-0.2199 | 3.6 |
| laya + table on master (certified, opus-only) | claude-sonnet-5-5 (measured) | 194 | 147/194 (75.8%) | 1 | 0.696-0.814 / 0.651-0.867 | 0.1663 | 0.1470-0.1873 / 0.1163-0.2199 | 3.3 |
| tier-start with authored tier | free objective check (d=1; earlier rows) | 194 | 172/194 (88.7%) | - | 0.840-0.928 / 0.791-0.959 | 0.0832 | 0.0649-0.1023 / 0.0504-0.1281 | 0.0 |
| tier-start with authored tier | real: failed turns only (d=0) | 194 | 140/194 (72.2%) | 0 | 0.655-0.784 / 0.638-0.801 | 0.0339 | 0.0267-0.0421 / 0.0270-0.0415 | 0.0 |
| tier-start with authored tier | claude-haiku-5-5 (measured) | 194 | 149/194 (76.8%) | 5 | 0.706-0.825 / 0.672-0.856 | 0.0793 | 0.0619-0.0969 / 0.0459-0.1192 | 11.4 |
| tier-start with authored tier | claude-sonnet-5-5 (measured) | 194 | 147/194 (75.8%) | 10 | 0.696-0.820 / 0.655-0.856 | 0.1166 | 0.0951-0.1419 / 0.0741-0.1653 | 10.2 |
| laya tier-start, start rung only (no escalation) | no escalation | 194 | 142/194 (73.2%) | - | 0.670-0.794 / 0.632-0.832 | 0.0286 | 0.0228-0.0350 / 0.0163-0.0417 | 0.0 |
| laya + table on master, start rung only | no escalation | 194 | 147/194 (75.8%) | - | 0.696-0.814 / 0.656-0.862 | 0.1533 | 0.1322-0.1756 / 0.1012-0.2111 | 0.0 |
| always-luna | no escalation | 194 | 96/194 (49.5%) | - | 0.423-0.562 / 0.373-0.610 | 0.0055 | 0.0048-0.0062 / 0.0039-0.0073 | 0.0 |
| always-haiku | no escalation | 194 | 150/194 (77.3%) | - | 0.711-0.830 / 0.667-0.871 | 0.0077 | 0.0069-0.0087 / 0.0058-0.0101 | 0.0 |
| always-sonnet | no escalation | 194 | 151/194 (77.8%) | - | 0.722-0.835 / 0.679-0.878 | 0.0862 | 0.0819-0.0908 / 0.0745-0.0999 | 0.0 |
| always-opus | no escalation | 194 | 147/194 (75.8%) | - | 0.696-0.820 / 0.651-0.859 | 0.2169 | 0.2017-0.2335 / 0.1815-0.2597 | 0.0 |

### Paired policy differences (same tasks, same signal)

Difference A minus B on the same tasks, resampling tasks (or whole id-families) jointly, so shared easy/hard tasks cancel. 95% percentile intervals, same bootstrap size and seed as above. A difference whose interval excludes 0 is a measured gap on this benchmark; an interval spanning 0 is not distinguishable from 0 here. 'A-only / B-only' = tasks only A (only B) passed.

| A | B | signal | tasks | A-only / B-only | pass diff (pp) | 95% CI pp (task / family) | $/task diff | 95% CI (task / family) |
|---|---|---|---:|---:|---:|---|---:|---|
| haiku-first | laya tier-start (predicted tier) | failed turns only | 194 | 10 / 2 | +4.1 | +1.0 to +7.7 / +1.5 to +6.7 | -0.0209 | -0.0270 to -0.0155 / -0.0325 to -0.0099 |
| haiku-first | laya tier-start (predicted tier) | haiku grader | 194 | 5 / 2 | +1.5 | -1.0 to +4.1 / +0.0 to +3.1 | -0.0222 | -0.0315 to -0.0142 / -0.0347 to -0.0107 |
| haiku-first | laya tier-start (predicted tier) | sonnet grader | 194 | 5 / 1 | +2.1 | +0.0 to +4.6 / +0.5 to +3.6 | -0.0224 | -0.0331 to -0.0133 / -0.0363 to -0.0087 |
| always-haiku | laya tier-start (predicted tier) | failed turns only | 194 | 10 / 3 | +3.6 | +0.0 to +7.2 / +1.5 to +6.2 | -0.0237 | -0.0311 to -0.0172 / -0.0345 to -0.0130 |
| always-haiku | always-sonnet | none | 194 | 14 / 15 | -0.5 | -6.2 to +5.2 / -3.1 to +2.1 | -0.0785 | -0.0824 to -0.0747 / -0.0897 to -0.0680 |
| haiku-first | always-haiku | failed turns only | 194 | 1 / 0 | +0.5 | +0.0 to +1.5 / +0.0 to +1.6 | +0.0028 | +0.0000 to +0.0083 / +0.0000 to +0.0071 |
| laya tier-start (predicted tier) | tier-start with authored tier | failed turns only | 194 | 14 / 11 | +1.5 | -3.6 to +6.7 / -4.2 to +7.1 | -0.0025 | -0.0084 to +0.0033 / -0.0133 to +0.0085 |
| always-haiku | laya + table on master (certified, opus-only) | failed turns only | 194 | 13 / 10 | +1.5 | -3.1 to +6.2 / -4.1 to +9.2 | -0.1456 | -0.1661 to -0.1258 / -0.1978 to -0.0931 |

Nine id-families are weak evidence about variation across real deployments, and the intervals do not bound every source of uncertainty (one run per task and model, one grader sample per answer).


### Restated conclusion at real-world signals

- **Best at real-world signals (every task covered; the pool includes the plain luna-first and haiku-first cascades under the same signals):** the highest pass is **haiku-first / claude-haiku-5-5 (measured)** at 152/194 at $0.0516/task, +11 s. The cheapest and fastest policy within 2 tasks of it (a convenience cut-off for listing, not a significance test) is **always-haiku / no escalation**: 150/194 at $0.0077/task, no grader latency. Always-haiku: 150/194 at $0.0077/task; always-sonnet: 151/194 at $0.0862/task. Whether these gaps matter is judged by the paired intervals in the section above, not by a task-count rule. The 15 escalating policy/signal rows with a real signal (failed turns, or a haiku/sonnet grader) cover 49.5%-78.4% pass at 0.7-21.5x always-haiku's cost, plus 3.3-15.1 s of grader latency per task when a grader is used; the plain cascades among them (luna-first / real: failed turns only (d=0) 96, luna-first / claude-haiku-5-5 (measured) 141, luna-first / claude-sonnet-5-5 (measured) 142, haiku-first / real: failed turns only (d=0) 151, haiku-first / claude-haiku-5-5 (measured) 152, haiku-first / claude-sonnet-5-5 (measured) 150) are part of that range. No escalating row passes more than 2 tasks above always-haiku; every one of them costs more than always-haiku except luna-first with failed turns only, which is cheaper but passes 54 fewer.
- **Laya's tier pick, like for like.** Tier-start with the real signal (almost always just its start rung): 143/194 at $0.0314/task; with a haiku grader 149/194 at $0.0738/task, +11 s; with a sonnet grader 146/194 at $0.1049/task, +10 s; start rung only 142/194 at $0.0286/task. Compare always-haiku (150/194 at $0.0077/task) and always-sonnet (151/194 at $0.0862/task): the tier pick adds nothing over always-haiku once escalation is realistic: paired, always-haiku minus tier-start (failed turns only) is +3.6 pp (task CI +0.0 to +7.2, family CI +1.5 to +6.2). The 170/194 earlier figure came from the free check (a 27% escalation rate nobody can observe in production), not from the tier pick.
- **The table on master** (opus-only for measured kinds): 147/194 at $0.1533/task with the real signal; escalation barely matters for it (it mostly runs opus once). It is dominated by always-haiku and always-sonnet on both pass and cost.
### Break-even

Zero-false-alarm recall d that luna-first and haiku-first need (grader cost excluded) to reach the pass of: haiku alone, haiku-first with the free check, and sonnet-first with the free check:

| cascade | to match haiku alone | to match haiku-first, free check | to match sonnet-first, free check |
|---|---:|---:|---:|
| luna-first | d >= 0.74 | d >= 0.96 | d >= 0.89 |
| haiku-first | d >= 0.00 | d >= 1.00 | d >= 0.69 |

Maximum grader cost per graded answer at which each measured cascade still costs no more than Laya tier-start ($0.0799/task) and than haiku-first with the free check ($0.0649/task); graded answers per task come from the replay:

| cascade | grader | run cost $/task (grader excluded) | graded answers/task | max grader $/answer vs Laya tier-start | max grader $/answer vs haiku-first free | measured grader $/answer |
|---|---|---:|---:|---:|---:|---:|
| luna-first | claude-haiku-5-5 | 0.0481 | 1.77 | 0.0180 | 0.0095 | 0.0009 |
| luna-first | claude-sonnet-5-5 | 0.0632 | 1.79 | 0.0093 | 0.0009 | 0.0141 |
| haiku-first | claude-haiku-5-5 | 0.0506 | 1.21 | 0.0244 | 0.0119 | 0.0009 |
| haiku-first | claude-sonnet-5-5 | 0.0653 | 1.20 | 0.0122 | 0.0000 | 0.0141 |

Not shown (the comparators are 194-task means, and a partial cohort is not comparable; the old rows divided by all 194 tasks while treating missing verdicts as accepted, so they did not describe the cascades they were next to): luna-first / claude-opus-5-5: verdicts cover 7/194 tasks; haiku-first / claude-opus-5-5: verdicts cover 23/194 tasks.

### Conclusion on verifiers

- **Cheap-first plus a measured verifier is not better than always-haiku.** Always-haiku: 150/194 at $0.0077/task, no added latency. Haiku-first with a haiku grader: 152/194 at $0.0516 (+11 s/task); with a sonnet grader 150/194 at $0.0826. Luna-first with a haiku grader 141/194 at $0.0494; with a sonnet grader 142/194 at $0.0851. The 170/194 and 155/194 figures quoted earlier for Laya tier-start and the table on master used the free check and are not comparable with measured rows; like for like, see the section above (tier-start with real signals: 143-149/194; table on master: 147-149/194; plain haiku-first with a haiku grader 152/194). The pass-rate gain the free-check cascades showed (174 and 170) does not survive a real grader, for Laya's policies or for the plain cascades. Haiku-first with a haiku grader is the highest-pass covered policy (152/194, 2 tasks above always-haiku; not separately tested) but at about 6.7x always-haiku's cost.
- **Why.** The graders catch most wrong luna answers (about 77% recall) but only a third to a half of the wrong answers from haiku, sonnet and opus (33-44%), and flag 13-45% of correct answers. The failures a cascade must catch to climb past haiku are exactly the ones a haiku- or sonnet-class grader cannot see. Sonnet is not clearly better than haiku as a grader (pooled recall 56% vs 53%, false alarms 22% vs 23%) at 16x the cost; opus (a 100-answer sample, wide intervals) catches more (71% recall pooled) but also flags 28% of correct answers, at $0.033 per answer, so it does not pay either. **False alarms are not free in pass terms**: the replay scores the final accepted answer, so rejecting a correct answer and accepting a later wrong one loses a pass (counts in the 'lost to false alarm' column: see the tables above).
- **Self vs cross.** Self-graded recall is not higher than cross-graded (haiku grading haiku 41% vs haiku grading sonnet/opus 33-34%; sonnet grading sonnet 44% vs opus 40%): there is no sign of self-preference here, but intervals overlap. The apparent 'cross > self' pooled gap (56% vs 41% for haiku) is driven by luna's obviously weaker answers.
- **Break-even.** Grader cost is not the binding constraint: haiku costs $0.0009 per answer, far under the break-even (about $0.01-0.02 per answer vs haiku-first free and Laya tier-start; sonnet at $0.014 is over both the haiku-first-free and the Laya tier-start lines; the opus sample's break-even rows are suppressed, see above). **Recall is.** With zero false alarms, luna-first needs d >= 0.74 to match haiku alone and d >= 0.96 to match free-check haiku-first; haiku-first needs d >= 0.69 to match free-check sonnet-first. Measured recall on the answers that matter (haiku, sonnet, opus) is 33-44%, with 13-20% false alarms. To make cheap-first plus a verifier worth it, a verifier would need roughly 0.7+ recall on strong-model errors at low false alarms: tests or an executable check, not a same-class model reading the answer.
- **Caveats.** The graders see the prompt, fixtures and rubric but cannot run anything; the objective check is itself a noisy proxy (grader FAIL on an objective PASS may be a real defect, so false alarms are overstated if the check is lenient); one run per task/model; grader verdicts are single samples (run-to-run grader noise not measured); the opus sample is 100 answers (25 per producing model) and its cascade rows cover 7 and 23 tasks only (partial cohorts, not comparable; resampled inside the cohort) and its break-even rows are suppressed; grading cost $15.13 in all (haiku $0.70, sonnet $11.11, opus sample $3.32) against an estimate of about $3 for haiku plus sonnet: the estimate counted answer, prompt and rubric text only (0.84M input tokens), but each call also carried the task's fixture files (~0.3M tokens in all) and the `claude` CLI's own overhead (cache creation/reads on every call), and the real input totalled 2.7-3.0M tokens per grader; sonnet's list rate is ~15x haiku's, which turns that into $11 (the opus sample was outside the estimate).

## Conclusion

- **Recommendation: park Laya as the default predictor; haiku stays the default route.** The current predictor adds cost without a demonstrated benefit over haiku on this benchmark. Paired, on the same tasks and the same deployable signal (failed turns only), haiku-first minus Laya tier-start is +4.1 pp pass (task CI +1.0 to +7.7, family CI +1.5 to +6.7) at -0.0209 $/task: a measured gap against this predictor on this benchmark. The pass gap depends on the signal: failed turns +4.1 pp (task CI +1.0 to +7.7); haiku grader +1.5 pp (task CI -1.0 to +4.1); sonnet grader +2.1 pp (task CI +0.0 to +4.6), while haiku-first is cheaper under every signal (cost differences -0.0209, -0.0222, -0.0224 $/task; every cost interval is entirely below 0). This is a reversible decision about this implementation and this evidence. It is **not** evidence against predictive routing in general, and it does not justify switching to luna-first without a reliable detector.
- **Free-check cascades, for reference.** Under the free objective check luna-first (no classifier) is cheaper than every Laya row and passes at least as many: $0.0591/task, 174/194, against Laya tier-start $0.0799, 170/194 and Laya + the table as on master $0.1668, 155/194; haiku-first (170/194, $0.0649) also beats both on cost. These rows assume a detector nobody has; under the real signal luna-first collapses to its first rung (96/194) and the comparison that counts is the like-for-like one above.
- **The authored tier is not an upper bound.** The 'authored tier' policy is a control: a human difficulty label need not be the best input for choosing a model, and it does not bound what a model-specific success predictor or a better-calibrated tier-to-model mapping could do. Here it scores 172/194 with the free check against predicted-tier routing's 170/194, and 140 vs 143 with the real signal (the predictor is ahead there), so label error is not the explanation either way.
- **Laya as it stands on master is the worst of the routed policies**: the certified table is opus-only, and opus alone passes 147/194; the table costs 2.6x haiku-first and passes 15 fewer tasks. That is the cost of requiring certification at ~22 tasks per kind, not a classifier error.
- **The signal measured here is weak.** Laya's predicted difficulty has AUC 0.55 / 0.49 / 0.43 for luna / haiku / sonnet failing (0.5 = nothing); the authored tier is no better. That says this difficulty score does not predict these three models' failures. It does not rule out a model-specific success predictor trained on outcomes, or a better mapping, and an opus-only table is a property of the certification rule at ~22 tasks per kind, not of prediction. Skipping haiku needs at least 91% precision to pay (haiku is so cheap that a skip costs 11x when wrong); skipping luna needs only 29% but can save at most $0.0035/task. The most any skip rule could save over luna-first is its failed-attempt cost ($0.0054/task) plus overshoot ($0.0001).
- **The money left on the table is elsewhere**: luna-first spends $0.0389/task climbing the full ladder on the 20 tasks no model passes. Capping at two escalations costs 5 passes and $0.0319/task saved (169/194, $0.0272). That is a stop rule, not a classifier.
- **Free failure detection is the dominant caveat, and it is large.** nectra's own signal (a failed turn) catches 0-5% of wrong answers on these runs, so a cascade driven by it is essentially its first rung: luna-first 96/194 at $0.0055, haiku-first 151/194 at $0.0105 (haiku alone 150; 2 tasks escalate on a failed turn, 1 of them then passes), against 174 and 170 with the objective check. Every cascade advantage above needs a verifier with high recall; at d=0.5 luna-first drops to about 131/194 and haiku-first to about 159/194. A verifier (tests, a grader model, the user) matters more than any classifier. The saved answers allow measuring a grader's d with no new model runs (cost in the section above).
- **Where a classifier could still win**: (1) a *stop/give-up* predictor for tasks that will fail at every rung (largest unpaid cost above); (2) a *difficulty* signal with AUC well above 0.5 for luna/haiku failure (none measured here); (3) kinds or workloads where the cheap rung fails often and a mid rung is cheap relative to opus (the p* column). Caveats: one run per model and task, 194 tasks, free failure detection, no project identifier (clusters are id families), noise data empty, and costs are notional API list prices.

## Next experiment (plan, not yet run): shadow Laya beside haiku in production

The offline replay cannot settle whether a predictor adds value over haiku: one run per task and model, graders that cannot execute anything, and no latency, retry or subscription data. The cheapest decisive step is a bounded prospective shadow evaluation. Grading the saved answers has already been done (above); repeating it is not the missing experiment.

1. **Shadow, do not switch.** Haiku keeps serving requests. Laya's prediction (kind, tier, difficulty, and the model it would start with) is logged beside every request. Nectra runs per employee, so the same prompt stream can be observed per user without a second deployment.
2. **Run the alternative only on disagreements.** Where Laya would start on a different model than haiku, also run that alternative (or replay it on the same request) so both policies have an outcome on the same task; agreements need no second run.
3. **One deployable escalation signal for both arms** (the real signal in nectra: failed turn, user steering, `--escalate-from`; or a named verifier if one is deployed), applied identically, with independent outcome checks (tests, user acceptance) that neither arm's signal sees, and the full traffic as the denominator (not only escalated or flagged requests).
4. **Record** end-to-end latency, retry count, and subscription consumption per request and arm, not only API-equivalent cost; repeat a subset of requests to measure run-to-run noise (this snapshot has one run per task and model).
5. **Predeclare the decision rule before looking:** a non-inferiority margin on outcome-checked pass (for example Laya's arm no more than 2 pp below haiku, paired task CI) and the minimum cost or latency benefit (for example 25% lower $/task or p50 latency at that margin) that would justify resuming investment. Report paired differences with task and per-user cluster intervals, as in the section above. If the margin is not met, Laya stays parked; if it is, promote it behind a flag per user.

Until that evaluation shows incremental value over haiku, haiku remains the default and Laya stays opt-in.

## Reproduce

`python3 eval/calibration/classifier_vs_cascade.py` (reads `rhv2-snapshot.json`); add `--data <calibration-dir>` (the separate calibration working directory holding `results/`, `predictions.json` and the table; not part of this repository) to rebuild the snapshot from the run files. `python3 eval/calibration/test_classifier_vs_cascade.py` runs the unit tests for the script's helpers.
