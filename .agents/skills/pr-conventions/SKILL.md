---
name: pr-conventions
description: >
  Enforces Pull Request conventions — PR titles, descriptions, size guidelines,
  review checklist, merge strategy, and Conventional Comments for code review.
  Use when creating a PR, reviewing code, writing PR descriptions, choosing merge
  strategy, or discussing code review practices. Trigger on "pull request", "PR",
  "code review", "criar PR", "abrir PR", "merge", "review", "revisar código",
  "PR template", "PR description", "PR title", "review checklist", or "stacked PR".
---

# Pull Request Conventions

Standards for creating, reviewing, and merging Pull Requests. Based on Google Engineering Practices, GitHub Docs, and industry best practices.

## When This Skill Activates

Trigger on any PR-related action: creating PRs, writing descriptions, reviewing code, choosing merge strategy, or discussing review practices. Complements `conventional-commits` (commit messages) and `branch-naming` (branch names).

## PR Title

Follow the same Conventional Commits format used for commit messages. When using squash merge, the PR title becomes the commit message on `main`.

### Format

```
<type>(<scope>): <description>
```

### Rules

- **Under 72 characters** — same as git commit subject line
- **Imperative mood** — "add", "fix", "update", not "added", "fixed", "updated"
- **Specific** — describe the actual change, not the ticket
- **Lowercase after colon** — `fix(api): prevent race condition` not `Fix(api): Prevent Race Condition`
- **No trailing period**
- **Breaking changes** — append `!` before colon: `feat(api)!: change response format`

### Examples

```
feat(auth): add OAuth2 login with Google
fix(api): prevent race condition in order processing
docs(readme): update installation instructions
refactor(db): extract query builder into separate module
chore(deps): upgrade tokio to 1.36
feat(api)!: change response format for /users endpoint
```

### Bad Titles

```
Update files                    → Too vague
Fix bug                         → Which bug?
WIP                             → Not ready for review
PR for ISSUE-1234               → Describes ticket, not change
Add feature and fix tests       → Two things — should be two PRs
```

## PR Description

Every PR needs a description that helps the reviewer understand **why** the change exists, not just **what** changed (reviewers can see the diff for that).

### Template

```markdown
## Summary
<!-- What does this PR do and why? 1-3 sentences. -->

## Changes
<!-- Key changes as bullet points. Not a line-by-line recap. -->

## Test Plan
<!-- How did you verify this works? Commands, manual steps, or link to CI. -->

## Related Issues
<!-- Closes #123, Fixes #456, or "Part of #789" for stacked PRs. -->

## Checklist
- [ ] Self-review completed
- [ ] Tests added/updated and passing
- [ ] Documentation updated (if applicable)
- [ ] No secrets or credentials committed
- [ ] No console.log / debug statements left
```

### Rules

- **Summary is mandatory** — even for small PRs. One sentence is enough.
- **Test Plan is mandatory** — "How did you test this?" Acceptable answers: automated tests, manual steps, screenshots for UI, "N/A for docs-only changes."
- **Link issues** using `Closes #123` for automatic closure on merge, or `Fixes #456` for bug fixes.
- **Before/after screenshots** for any UI change — this is expected, not optional.
- **Call out breaking changes** explicitly — don't let reviewers discover them.
- **State what's NOT included** — prevents scope creep during review.

### Good Description Example

```markdown
## Summary
Add rate limiting to the /api/users endpoint to prevent abuse.
Currently there's no throttling, and we've seen spikes of 10k+ req/s
from a single IP during peak hours.

## Changes
- Add `RateLimiter` middleware using sliding window algorithm
- Configure 100 req/min per IP (configurable via env var)
- Return `429 Too Many Requests` with `Retry-After` header when exceeded
- Add rate limit info headers to all responses (`X-RateLimit-Remaining`)

## Test Plan
- Unit tests for `RateLimiter` (window reset, counter increment, edge cases)
- Integration test hitting the endpoint 101 times and asserting 429 on the last
- `cargo test --all` passes

## Related Issues
Closes #234

## Checklist
- [x] Self-review completed
- [x] Tests added/updated and passing
- [x] Documentation updated (if applicable)
- [x] No secrets or credentials committed
- [x] No console.log / debug statements left
```

## PR Size

Small PRs get reviewed faster, have fewer defects, and are easier to revert.

### Guidelines

| Size (lines changed) | Rating | Defect Detection | Review Time |
|---------------------|--------|-----------------|-------------|
| **1-200** | Ideal | 87% | ~45 min |
| **200-400** | Acceptable | 78% | ~1.5 hours |
| **400-1000** | Too large — split | 42-65% | ~3-4 hours |
| **1000+** | Never — always split | 28% | 4+ hours |

*Data: SmartBear/Cisco study of 50,000+ pull requests; Google eng-practices.*

### Rules

- **Single responsibility** — one logical change per PR. If you can describe it with "and", it should be two PRs.
- **Never mix refactoring with behavior changes** — refactor first in one PR, then add the feature in the next.
- **Exclude generated code** from the count (lock files, migrations, compiled assets).
- **Tests can be more lenient** — a 200-line PR with 150 lines of tests is fine.

### When a PR Is Too Large

Split it using one of these strategies:

1. **By layer** — data model PR → API layer PR → UI PR
2. **By feature flag** — merge incomplete work behind a toggle
3. **Stacked PRs** — sequential PRs where each targets the previous one's branch (see Stacked PRs section)
4. **Extract refactoring** — refactor in one PR, then the feature is small in the next

## Review Checklist

When reviewing a PR, evaluate these dimensions (based on Google Engineering Practices):

### Correctness

- Does the code do what the PR description says?
- Are edge cases handled?
- Are error paths handled properly?
- Could this break existing functionality?

### Design

- Is this the right level of abstraction?
- Does it follow existing patterns in the codebase?
- Is there unnecessary complexity?
- Is the code in the right place (right module, right layer)?

### Readability

- Are names clear and consistent with the codebase?
- Are comments explaining "why" not "what"?
- Could a new team member understand this?
- Is there dead code, commented-out code, or TODOs without issue references?

### Testing

- Are there adequate tests? Do they test behavior, not implementation?
- Are edge cases tested?
- Would the tests catch a regression if this code changed?

### Security

- No secrets, API keys, or credentials in code
- Input validation present where needed
- No SQL injection, XSS, or path traversal vulnerabilities
- Sensitive data properly handled (encrypted, not logged)

## Merge Strategy

### Squash Merge (Default)

All commits in the branch become one clean commit on `main`.

**When:** Most PRs. Feature branches with WIP commits. Teams wanting clean linear history.

```bash
# GitHub: "Squash and merge" button
# PR title becomes the commit message
```

**Pros:** Clean history, easy to revert a whole feature, one commit = one logical change.

### Rebase Merge

Replays branch commits on top of `main`, preserving individual commits.

**When:** The branch has clean, well-structured commits where each represents a meaningful step. Author followed `conventional-commits` discipline on every commit.

```bash
# GitHub: "Rebase and merge" button
```

**Pros:** Linear history, preserves meaningful commit granularity.

### Merge Commit (Avoid)

Creates a merge commit joining the branch into `main`.

**When:** Almost never. Only when branch topology must be preserved (rare).

**Cons:** Noisy, non-linear history.

### Decision Table

| Branch State | Strategy |
|-------------|----------|
| Multiple WIP commits, "fixup" commits | **Squash** |
| Clean atomic commits, each with Conventional Commits format | **Rebase** |
| Long-lived branch with important topology | **Merge commit** (rare) |
| Not sure | **Squash** (safe default) |

## Conventional Comments

Use structured labels in review comments to make intent clear. Based on the [Conventional Comments](https://conventionalcomments.org/) specification.

### Format

```
<label> [decorations]: <subject>

[discussion]
```

### Labels

| Label | Meaning | Blocking? |
|-------|---------|-----------|
| `praise:` | Highlight something well done | No |
| `suggestion:` | Propose an improvement | Depends |
| `issue:` | Highlight a problem that must be fixed | Yes |
| `todo:` | Small required change before approval | Yes |
| `question:` | Ask for clarification | No |
| `thought:` | Share an idea or insight (mentoring) | No |
| `nitpick:` | Trivial style preference | No |
| `note:` | Non-blocking observation for awareness | No |

### Decorations

Add `(blocking)` or `(non-blocking)` to make intent explicit:

```
suggestion (non-blocking): Consider extracting this into a helper function.

This pattern appears three times in the codebase. A shared helper would
reduce duplication and make future changes easier.
```

```
issue (blocking): This query is vulnerable to SQL injection.

User input is interpolated directly into the query string.
Use parameterized queries instead.
```

### Examples

```
praise: Great use of the builder pattern here — much cleaner than the old constructor.

nitpick: Extra blank line at line 42.

question: Why did you choose `HashMap` over `BTreeMap` here? Is ordering not needed?

todo: Add a test for the empty input case.

thought: In the future we might want to extract this into a shared middleware.
Not for this PR, just planting the seed.
```

## Review Etiquette

### For Reviewers

- **Respond within 1 business day** — slow reviews demoralize authors and slow the team (Google eng-practices)
- **1-2 reviewers is optimal** — more than 3 leads to diffusion of responsibility
- **Critique the code, not the author** — "this function could be simpler" not "you wrote this badly"
- **Distinguish blocking from non-blocking** — use Conventional Comments labels
- **Explain why** — don't just say "change this", explain the reasoning
- **Approve with minor comments** when trust is high — don't block on nitpicks
- **"There is no perfect code, only better code"** — approve when the PR improves overall code health, even if imperfect (Google's standard)

### For Authors

- **Self-review before requesting review** — catch the obvious things yourself
- **Keep the PR description up to date** — if scope changes during review, update the description
- **Respond to all comments** — even if just "Done" or "Acknowledged"
- **Don't take it personally** — review feedback is about the code, not about you
- **Rebase on `main` before requesting review** — avoid merge commits that clutter the diff
- **Ensure CI is green** before requesting review

## Stacked PRs

For features too large for a single PR, use stacked (dependent) PRs.

### When to Use

- Feature would produce 1000+ line PR
- Multiple developers working on different layers of the same feature
- You want to unblock yourself while waiting for review on earlier work

### Structure

Each PR targets the previous PR's branch:

```
main ← PR #1 (data model) ← PR #2 (API layer) ← PR #3 (UI)
```

### Rules

- **Each PR is independently reviewable** — has its own description, test plan, and passes CI
- **Link to parent/child PRs** in the description: "Depends on #1" / "Followed by #3"
- **Keep each PR small and focused** — the whole point is avoiding giant PRs
- **Merge bottom-up** — PR #1 first, then #2, then #3
- **Rebase downstream PRs** after upstream merges

### Naming Convention

Use a shared prefix for the stack:

```
feat/rate-limiter-1-model
feat/rate-limiter-2-api
feat/rate-limiter-3-ui
```

## Branch Lifecycle

Complements the `branch-naming` skill with lifecycle guidance.

### Duration

- **Ideal:** hours to 1-2 days
- **Acceptable:** up to 1 week
- **Too long:** more than 1 week — split the work or use feature flags

The DORA/Accelerate research correlates short-lived branches (<1 day) with elite software delivery performance.

### Cleanup

- **Delete branch immediately after merge** — enable auto-delete in GitHub repo settings
- **Prune stale remote references:** `git fetch --prune`
- **Review stale branches** (no activity for 2+ weeks) — complete or delete them
- **Never reuse** a deleted branch name for unrelated work

### Feature Flags Over Long Branches

When a feature takes weeks, merge incomplete work behind a feature flag:

```rust
if feature_flags.is_enabled("new_rate_limiter") {
    new_rate_limiter.check(request)?;
} else {
    legacy_rate_limiter.check(request)?;
}
```

This keeps the branch short-lived while the feature develops incrementally on `main`.

## Anti-Patterns

| Anti-pattern | Why it's bad | Correct approach |
|-------------|-------------|-----------------|
| PR without test plan | Reviewer can't verify correctness | Always include test plan, even "N/A for docs" |
| PR with 1000+ lines | Defect detection drops to 28% | Split into smaller PRs |
| Vague title ("Fix bug", "Update files") | No context for reviewers or git history | Conventional Commits format with specifics |
| No description | Reviewer wastes time understanding context | Use the template — Summary is mandatory |
| Mixing refactor + feature | Hard to review, risky to revert | Separate PRs: refactor first, feature second |
| Approving without reading | Rubber-stamping defeats the purpose | Use the review checklist |
| Review comments without labels | Unclear if blocking or suggestion | Use Conventional Comments |
| Long-lived branch (weeks) | Merge conflicts, integration risk | Short-lived branches + feature flags |
| Force-pushing after review | Reviewer loses context of what changed | Add new commits, squash on merge |
| Ignoring review comments | Erodes trust and review culture | Respond to every comment |
