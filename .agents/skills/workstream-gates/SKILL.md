---
name: workstream-gates
description: >
  The operational playbook for delivering a slice in this service — the slice contract, which
  reviewers a change must pass, the gate report a PR carries, worktree and branch hygiene, and
  the session-start sweep for resuming a workstream. Use when picking up a task, planning an
  epic's slices, preparing a PR, or resuming work after a break.
when_to_use:
  - Picking up or claiming a task
  - Slicing an epic, or writing a slice's acceptance criteria
  - Before opening a PR (which reviewers, which evidence)
  - Starting a session on an existing workstream
---

# Workstream gates

AGENTS.md is the contract (decision table, escalation list, merge policy); this is the how.
If they disagree, AGENTS.md wins.

## 1. The tracker

**GitHub Projects** (with GitHub Issues and Sub-Issues) is the tracker of record
(`gh project item-list`, `gh issue view`, `gh project item-edit`). Every epic is opened as a
GitHub issue with the `epic` label and child tasks linked as sub-issues in GitHub Projects.
Deferred work is tracked as an issue (when warranted), never a `TODO` in source. Record
`decision | why | alt` notes on the task issue comment when taking a conservative decision.

## 2. The slice contract

No slice starts without a GitHub Project task, and no task is ready until it meets this contract.
The `product-manager` writes them (its agent file has the epic and task templates and the intake
steps); a request with no task goes there first. A slice is ready only when its task states:

- **Objective** — one sentence, one owner.
- **Acceptance criteria** — each checkable by a named test, command or CI job.
- **Scope and boundary** — the crates it touches and the rule it must not cross.
- **Reviews required** — from § 3, decided up front, not discovered at the PR.
- **Autonomy** — `auto` (the agent opens the PR, a human merges) or `STOP` (touches a row of the
  escalation list: a human decides before the first commit).
- **Budget** — how many passes or hours before the slice is parked for a human.

A slice that cannot be stated in that shape is not decomposed yet: ask `product-manager` to slice
it, or `architect` when the shape itself is the open question.

## 3. Which reviews a change owes

| The diff touches | Owes |
|---|---|
| Anything | `code-reviewer`, central CI green |
| A new abstraction, a long function, naming, a module's layout | `code-quality-auditor` |
| An adapter, a span, a metric, a log line, `/readyz`, shutdown | `observability-auditor` |
| A route, an identity, a secret, a stored field, an outbound call | `security-auditor` |
| An adapter, a timeout, a migration, a worker, anything periodic | `sre` |
| `Cargo.toml` or `Cargo.lock` | `dependency-bumper` |
| A decision with a long half-life (port, error model, contract, new driven dependency) | `architect`, and an ADR in `docs/adr/` |

Run the reviewers that apply **in parallel**, each on the same head. A verdict counts at the head
the reviewer read: after a fix, re-review or state which head each verdict covers. Pure-core changes
with no I/O skip the observability and `sre` rows; the table in AGENTS.md says when each agent is
skipped.

## 4. The flow, and the gate report

The order is fixed — task, test first, feature, `just gates`, reviews, `just pr-guard`, PR — and
is written out in AGENTS.md § The development flow. This skill's part is the evidence. After the
reviewers return, record each verdict at the head they read:

```bash
just gates                                   # fmt-check, lint, test, vuln at HEAD
just verdict code-reviewer approved          # one per reviewer that ran
just pr-guard security-auditor sre           # name the conditional reviewers the slice owes
```

A commit after any of these starts the step over. The gate report the PR carries:

Every PR body carries it, and a box is ticked only after its evidence exists:

```
## Gate report (head <sha>)
- Red observed: <the test name and the failing line, before the implementation>
- just gates (fmt-check, lint, test, vuln): pass | fail | not run
- code-reviewer: approved | approved with reservations | blocked (<head read>)
- <each conditional reviewer>: verdict, or "n/a — <why the row does not apply>"
- Not verified: <what was not run, and why>
```

"Not run" is never "green". PR size and docs drift are the hygiene gate's numbers (AGENTS.md §
Gates): split before 800 churn lines or 20 files rather than reaching for `size/override`.

## 5. Branches, worktrees, commits

- Branch from `origin/main`, named per the `branch-naming` skill (`<type>/issue-<n>-slug`);
  commits per `conventional-commits`; the PR per `pr-conventions`. Never `git switch main` in a
  worktree whose `main` is checked out elsewhere.
- The git stash stack is shared across worktrees: never a bare `git stash pop`.
- One `CARGO_TARGET_DIR` outside the repo for all worktrees; a build directory per worktree costs tens of
  gigabytes.
- After a PR merges, remove its worktree, delete its branch, and move the GitHub Project task to `Done` (when all its PRs are merged).

## 6. Resuming a workstream

At session start, one sweep, then act on the first non-empty case:

1. **In-flight slice** — a branch or PR of yours with a task `In progress` or `In review` (`git branch -vv`,
   `gh pr list --author @me`, `gh project item-list`). Observe its checks and continue it.
2. **Ready slice** — first `Ready` task in GitHub Projects whose dependencies are done.
3. **Follow-up** — a task filed from a previous delivery.
4. **Pending question** — a `HUMAN:` comment with no answer: say it is still open, work elsewhere.
5. **Waiting on a human** — only human-only gates remain: report the state and stop.

On entering a workstream, read the Lessons of its most recent delivery notes once
(`harness-reflection`), not on every pass.
