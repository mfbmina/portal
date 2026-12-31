# `.agents/` — agent definitions and skills

This folder is tool-neutral on purpose. It holds three kinds of thing, and
the distinction matters:

- **`.agents/*.md` — the agent definitions.** One file per agent, committed,
  each with YAML frontmatter (`name`, `description`, `model`, `tools`) and a
  Markdown body. These are *this service's* agents; [AGENTS.md](../AGENTS.md)
  at the repo root is the routing table that says which to invoke and when.
- **`.agents/skills/` — skills**, in the
  [Agent Skills](https://agentskills.io/specification) format: one
  subdirectory per skill, each holding a `SKILL.md`. All skills are committed
  directly here so every clone has them on disk with no external sync step.
- **`.agents/commands/` — slash commands**, thin pointers that carry no flow of their own: each
  names its task and defers to AGENTS.md and a skill.

Nothing here is specific to one assistant. Any agent that reads AGENTS.md
(Claude Code, Codex, Cursor, Gemini CLI, Roo Code, JetBrains Junie, internal
models, …) finds them on disk, locally, with no plugin or marketplace
involved — which is the whole reason the content does not live under a vendor
directory like `.claude/`.

## Projection into `.claude/`

Claude Code reads agents, skills and commands from `.claude/`, so that directory holds **only
symlinks** into this one — never content. `just link-claude` makes them:
`.claude/agents/<name>.md` for each agent definition, `.claude/skills/<name>` for each skill,
and `.claude/commands` for the commands. The links are generated and gitignored: **run it once
after cloning**. A new agent or skill needs another run; a new command under `commands/` needs
nothing, since the directory itself is linked.

## Commands

| Name | For |
| --- | --- |
| `ship` | One well-scoped task through implement, review and PR |
| `resume` | The session-start sweep of a workstream |

Logic lives only in this neutral layer; the frontmatter (`model`, `tools`) is a per-host hint and
a body must never depend on it, and must not name a host path or a slash command. Agents
coordinate through observable shared state — the tracker, git and this repository — never through
one host's private memory.

## Skills

All skills are committed under `.agents/skills/<name>/SKILL.md`:

| Skill | Trigger |
| --- | --- |
| `rust-code-style` | Writing or reviewing Rust — naming, module layout, API shape, Clippy |
| `rust-error-handling` | Defining or propagating errors; `thiserror`, panic discipline, `tracing` |
| `rust-testing` | Writing tests — unit, integration, doc tests, fakes over mocks |
| `rust-tdd` | Strict Red, Green, Refactor in Rust, and where each kind of test goes |
| `tdd-for-agents` | Any change to the core crate — tests first |
| `api-contracts` | Adding or changing an HTTP endpoint — spec-first, `openapi.yml` |
| `conventional-commits` | Before any commit |
| `branch-naming` | Before creating a branch |
| `pr-conventions` | Opening a PR, sizing it, or reviewing one |
| `ooda-loop` | The mechanics of the loop: phases, probes, biases, the pass log, stop conditions, delegation briefs |
| `workstream-gates` | The slice contract, which reviews a change owes, the gate report, worktree hygiene, resuming |
| `harness-reflection` | Recording evidence-backed lessons and writing them back into the harness |

Hexagonal architecture is deliberately **not** a separate skill. The rules
this service is held to live in [ARCHITECTURE.md](../ARCHITECTURE.md) at the repo root, which every
agent reads directly — a second copy of them would drift from the actual crate layout.
