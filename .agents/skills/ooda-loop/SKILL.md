---
name: ooda-loop
description: >
  Run work as an Observe → Orient → Decide → Act loop instead of executing a plan fixed at the
  start — one action per pass, the next chosen against state observed after the previous one
  landed. Covers the phases, probing between competing routes, the biases that break the loop,
  effort sizing, delegation briefs, the pass log, stop conditions and anti-patterns. Use when a
  task has an unknown number of steps, gates (checks, review) sit between the steps, two hypotheses
  compete, or you catch yourself executing a route you wrote before observing anything.
when_to_use:
  - Starting a workstream, a multi-step task or an incident
  - A red check or a review finding has to re-route the work
  - Two hypotheses compete and a cheap probe could separate them
  - A pass produced no new observation (the loop has stopped looping)
---

# OODA loop

Generic on purpose. How it maps onto this repository — what to observe, who to dispatch, which
gates are human-only — belongs to the `ooda-coordinator` agent. If they diverge on the mechanics
of the loop this skill wins; on what to run here, the agent wins.

## 0. What it is

A **sequencing discipline**: it constrains *when* a decision is made, not *what* it is. It is not
a planning ceremony and not a document. A loop that produces paperwork instead of a next action has
already failed.

## 1. Why a loop, not a plan

A plan written at turn zero commits to a route before any of the information that route will
generate exists. The second step — a red check, a review finding, a missing dependency —
invalidates it, and every action after is spent defending it. That is the failure mode: pushing a
branch through failing checks, or re-running a denied command, because "the plan says so".
**Late commitment** fixes it: one action at a time, the next chosen after the last result was read.
It is also the mechanism of honesty: "I decided against the current state" is only checkable if the
state was re-read.

## 2. The phases (one pass = one action)

**Observe.** Read the state as it is *now*, from the cheapest authoritative source (the command's
output, the file on disk — not a summary, not memory). This pass's result beats last pass's belief:
if you remember green and the log says red, it is red. What is not observable is `unknown`, never an
assumption. Observation has no side effects; anything that writes, pushes or comments is Act.

**Orient.** Turn the observation into a hypothesis against what will judge the next action: the
fixed rules (ARCHITECTURE.md, ownership, tracker order) and the gates in the path. An action that
breaks a fixed rule, or cannot pass its gate, is not a candidate. State the hypothesis in one
sentence — *"red because X, so Y should turn it green"* — and say so when it contradicts the last.

**Decide.** Exactly one action, sized to one unit of review (one PR, one dispatch, one command, one
acceptance criterion). If two look right, pick the one that yields more observation; information
gain beats elegance and effort. Note why the loser lost, in a clause.

**Act.** Execute, or dispatch with a brief (§ 6). The pass ends when the output is observable —
then back to Observe, never straight to the next Decide.

### Probe before deciding

When two *routes* to the same action compete ("red because of the fixture or the query"; "the port
needs a second method or the handler calls it wrong"), do not pick by confidence:

1. State both hypotheses, each falsifiable in one sentence.
2. Run the cheapest discriminating probe of each — read-only when possible (the failing log, the
   ADR, a `SELECT` on the dev database). A probe produces an observation; it is never the fix.
3. Log the contrast: `OODA #n: observed … → two routes: A vs B → probed both → … → next: …`.

Probe only on real competition; on one visible route it is ceremony. The symptom of a missed probe
is a route reversed after a red check.

## 3. Biases that break the loop

| Bias | Symptom |
|---|---|
| Plan attachment | Repeating an action that already failed |
| Confirmation | Hunting evidence the approach works, not that it does not |
| Sunk cost | "Three passes on this branch already" as a reason to continue |
| Belief over observation | Acting on a remembered state |
| Confident unknown | Asserting operator intent or a credential's scope unread |
| Premature closure | Declaring done before the judging gate ran |
| Action inflation | Two or three "independent" dispatches so the pass feels productive |

## 4. The pass log

```
OODA #<n>: observed <state> → oriented <hypothesis> → next: <one action, owner>
```

An audit trail, not a report: a reader can see which state each decision was made against. At
closure the sequence of passes *is* the summary.

## 5. Sizing

| Task | Shape |
|---|---|
| One obvious change | Do not loop: implement once, review, done |
| Several steps, order known | A short pipeline; loop only if a step surprises you |
| A workstream, unknown order, gates in the path | Loop on every slice |
| Blocked, ambiguous, two hypotheses | The smallest discriminating action — often a read-only probe |

## 6. Stop conditions and delegation

The loop on an item ends in **Done** (the criterion met *and* the judging gate passed) or a row of
AGENTS.md § Doubt and escalation. On the generic rows: human-only gate — hand over, never simulate
the approval; circulating (two passes, no new observation) — escalate with what was tried and what
was expected; blocked outside the slice — quote the exact command and error, never retry a denied
action hoping it changes its mind.

**The human question** is one comment on the tracker item, in a fixed shape, so it survives being
copied elsewhere:

```
HUMAN: <the question, one sentence, readable alone>. Options: (a) … (b) … Recommendation: (a) because X. Blocks: <ids>.
```

**Every dispatch names four things:** the *objective* (one sentence, the specialist's vocabulary —
not "fix the tests" but "make the start-up test pass without weakening its assertion"); the *scope*
and the boundary it must not cross; *done* — the observable end state and the gate that judges it
(a brief that cannot say how done looks is a slice that is not ready); and the *context it does
not have* — a specialist sees only its brief, so anything learned in pass 3 that pass 7 needs is
written down.

## 7. Anti-patterns

- **The plan in disguise** — the full route written as "OODA passes" at turn zero.
- **Ceremonial looping** — four phases on a one-line change.
- **Observation theatre** — `git status` run for the ritual; if the output cannot change the next
  action it was not an observation.
- **Parallel actions** — two dispatches in one pass.
- **Self-review** — the author judging its own output; review is a gate, not a phase.
- **Silent escalation** — giving up without the failing command and what it printed.
