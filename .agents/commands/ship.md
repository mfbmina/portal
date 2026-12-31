---
description: Implement then review — one well-scoped task through the loop. Thin pointer; the flow lives in AGENTS.md and the workstream-gates skill.
argument-hint: <issue number, or a task description in quotes>
---

Task: $ARGUMENTS

A thin, host-independent command: it carries no flow of its own. Deliver the task above exactly as
AGENTS.md defines (decision table, escalation list, merge policy) and the `workstream-gates` skill
describes: confirm a GitHub Project task exists (none, or one that is not ready: `product-manager` writes it first and
the work starts from its issue number), assign it and move it to `In progress`, `architect` only if the task decides something, `code-implementer` test first (Red, then
Green), `just gates`, the reviewers the diff owes in parallel on the same head with `just verdict` for each,
then `just pr-guard`, and only if it passes the PR with its gate report. A human
merges. When this file and those two disagree, they win.
