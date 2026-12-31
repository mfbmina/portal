---
name: harness-reflection
description: >
  The improvement pass for the agent harness. After a delivered slice, and at workstream close,
  record only lessons backed by a concrete incident and write the adopted ones back into the
  harness (AGENTS.md, the agent definitions, the skills, docs/adr/) through a pull request of
  their own. Use when a slice has just been delivered, a stop condition fired, a workstream
  closes, or when batching a write-back PR.
when_to_use:
  - After a slice is delivered (PR merged or handed to review)
  - When a stop condition or a BLOCK verdict fired
  - At workstream close
  - When writing the write-back PR
---

# Harness reflection

The harness is AGENTS.md, `.agents/` and `docs/adr/`. It learns in one place, once per delivered
slice: a short **Lessons** section in the delivery note, occasionally one PR. Not a retrospective —
"the slice went fine" is not a lesson. "`cargo` fails with `couldn't find remote ref` when
`gh auth` has lapsed" is.

## 1. The evidence bar

A lesson is recorded only when a concrete incident backs it:

- a red check **with its log line** (not "CI failed");
- a refusal or throttle **with status and body**;
- a workaround that was **actually needed**;
- a stop condition that fired, and what unblocked it.

Speculation, preferences and "we should always…" with no incident are not lessons. One occurrence
is a **candidate**; the same root cause in **two or more** cited occurrences (two tasks or PRs)
becomes a **write-back proposal**: the occurrences, the smallest diff that would have prevented
it, and the file where the rule will be read at the moment it matters. "0 recurring classes" is a
valid and useful outcome.

## 2. The Lessons section

Appended to the delivery note (the PR body or the issue's close comment):

```
**Lessons**:
- <what the state taught> — evidence: <incident, with command/output or file:line>
```

"No new lesson with an incident in this delivery" is valid. Writing it is how the next reader knows
the pass ran rather than was skipped. A stop or a BLOCK is written **now**, on the issue, in three
lines — what broke, why the gate did not catch it, what changed — not at delivery, by when it is a
memory.

## 3. Sources, in order

1. The slice's own gates: `gh pr checks`, red jobs and their annotations, reviewer findings and how
   they were resolved.
2. Tracker and tooling interactions: a 4xx with no obvious reason, a `gh` command that needed a
   workaround.
3. The environment: credentials, Postgres TLS in CI, anything that only failed in CI.
4. The loop: which stop fired; a route that had to be reversed (a probe would have caught it).
5. A criterion that could not be met as written — a lesson about how criteria are phrased.

## 4. The write-back — a PR of its own

Never a commit riding on a slice's branch.

1. **Batch** the adopted lessons since the last write-back.
2. **Branch** `docs/issue-<n>-harness-lessons` (or a `chore` branch) off `origin/main`.
3. **Authorization first.** Every file in the write-back is a harness file, so the human authorizes
   the edit in the session before it is made (AGENTS.md § Harness files need a human's explicit
   authorization); a lesson never authorizes itself.
4. **Edit** the smallest diff that encodes the lesson — one bullet in a skill, one row in a table,
   one line in an agent file. Never a rewrite of a section.
5. **Review** by `code-reviewer`, who asks of every new rule: *which incident?* and *does it
   generalise, or is it a one-off for a runbook?* A rule that cannot name its incident does not merge.
6. **Merge** is a guardrail change (AGENTS.md § Doubt and escalation, row G): the agent opens the
   PR, a human merges it. Then note on the issue: `harness lesson adopted: <one line> (PR #<n>)`.

A lesson that contradicts an ADR is a **new decision**, not a write-back: hand it to `architect`.
`session-learnings-curator` runs this pass at session level.

## 5. What not to do

- **No speculative rules.** The evidence bar is the whole difference between learning and decorating.
- **No absorbing a lesson into the contract's prose.** It goes where it will be read when it
  matters — a skill's caveats, an agent's checklist.
- **No private memory as the source of truth.** A lesson only in one agent's memory is invisible to
  the others, unauditable in review and unretireable. The repository is the harness.
- **No lesson without its incident named**, verbatim enough to go and check.
- **Not per commit or per pass** — per delivered slice.
