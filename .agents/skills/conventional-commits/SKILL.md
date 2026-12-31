---
name: conventional-commits
description: >
  Enforces Conventional Commits format and commit best practices for this repository.
  Use this skill whenever making a git commit, preparing commit messages, or when the user
  mentions commits, commit messages, commit format, or conventional commits. This skill
  should trigger on ANY commit action — do not skip it even for simple commits.
---

# Conventional Commits

Format commit messages following the [Conventional Commits v1.0.0](https://www.conventionalcommits.org/en/v1.0.0/) specification.

## Commit Message Format

```
<type>(<scope>): <description>

[optional body]

[optional footer(s)]
```

### Type

A noun describing the category of change. Required.

| Type       | When to use                                    |
|------------|------------------------------------------------|
| `feat`     | New feature or capability                      |
| `fix`      | Bug fix or correction                          |
| `refactor` | Code restructure without behaviour change      |
| `docs`     | Documentation only (README, AGENTS.md, guides) |
| `test`     | Adding or updating tests                       |
| `chore`    | Maintenance (CI, hooks, tooling, deps)         |
| `style`    | Formatting, whitespace, encoding               |
| `perf`     | Performance improvement                        |
| `build`    | Build system or external dependencies          |
| `ci`       | CI/CD configuration                            |

### Scope

A noun in parentheses identifying what area of the codebase is affected. Optional but encouraged.

**Scopes are repository-specific.** Check the repository's `AGENTS.md` for valid scopes. If no scopes are defined, omit the scope or use the directory/module name.

### Description

- Immediately follows the colon and space
- English, imperative mood ("add", not "added" or "adding")
- Lowercase first letter
- No trailing period
- Max 72 characters for the entire first line

### Body

- Separated from description by a blank line
- Explains **why**, not what (the diff shows what)
- Wrap at 72 characters per line

### Footer

- Separated from body by a blank line
- Uses git trailer format: `Token: value` or `Token #value`
- Multi-word tokens use hyphens: `Reviewed-By`, `Co-Authored-By`
- `BREAKING CHANGE: <description>` for breaking changes (must be uppercase)
- Alternatively, append `!` after type/scope: `feat!: remove deprecated endpoint`

## Examples

```
feat(auth): add JWT token refresh endpoint
```

```
fix(storage): prevent data loss on concurrent writes

The previous implementation used optimistic locking without retry,
which could silently drop writes under contention.

Fixes #142
```

```
refactor(api): extract validation into middleware

No behaviour change. Moves request validation from individual
handlers into a shared middleware chain.
```

```
chore: update pre-commit hooks
```

```
feat(billing)!: change metering granularity to per-second

BREAKING CHANGE: metering data now uses second-level granularity
instead of hourly. Existing dashboards need reconfiguration.
```

## Best Practices

### Atomic commits

Each commit should represent one logical change. If you can describe the commit with "and" in the message, it should probably be two commits.

**Good:**
```
feat(api): add user creation endpoint
test(api): add user creation endpoint tests
```

**Bad:**
```
feat(api): add user creation endpoint and fix authentication bug
```

### Commit frequency

Commit often. A good rhythm:
- After making a test pass
- After completing a self-contained refactor
- After adding a new function or method
- Before switching to a different concern

### What NOT to commit together

- Unrelated formatting changes mixed with functional changes
- Generated files alongside the code that generates them (commit generator first)
- Multiple bug fixes in one commit

### Co-Authored-By

When working with AI tools, include attribution in the footer:

```
feat(api): add health check endpoint

Co-Authored-By: Claude <noreply@anthropic.com>
```
