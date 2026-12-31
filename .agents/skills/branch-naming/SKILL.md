---
name: branch-naming
description: >
  Enforces Conventional Branch naming for this repository.
  Use this skill whenever creating a git branch, starting feature work, or when the user
  mentions branches, branch names, or branch naming conventions. This skill should trigger
  on ANY branch creation — do not skip it even for simple branches.
---

# Branch Naming

Name branches following the [Conventional Branch](https://conventional-branch.github.io/) specification.

## Format

```
<type>/<description>
```

With optional scope:

```
<type>/<scope>-<description>
```

### Type

A prefix indicating the purpose of the branch. Required.

| Type       | When to use                                           |
|------------|-------------------------------------------------------|
| `feat`     | New feature or capability                             |
| `fix`      | Bug fix                                               |
| `hotfix`   | Urgent fix for production                             |
| `chore`    | Maintenance (deps, tooling, CI)                       |
| `refactor` | Code restructure without behaviour change             |
| `docs`     | Documentation changes                                 |
| `test`     | Adding or updating tests                              |
| `release`  | Release preparation                                   |

### Scope

An optional identifier for the area of the codebase affected. Placed after the type slash, before the description, separated by a hyphen.

**Scopes are repository-specific.** Check the repository's `AGENTS.md` for valid scopes. If no scopes are defined, omit the scope or use the directory/module name.

### Description

- Lowercase letters, numbers, and hyphens only
- No underscores, spaces, or special characters
- No consecutive, leading, or trailing hyphens
- Concise but descriptive — convey the branch's purpose
- Dots are permitted in release branches for version numbers

### Ticket References

When applicable, include the ticket identifier in the description:

```
feat/issue-123-add-user-auth
fix/issue-456-fix-login-timeout
```

## Examples

```
feat/add-health-check-endpoint
feat/api-add-health-check-endpoint       # with scope
fix/storage-prevent-concurrent-write-loss
hotfix/security-patch-jwt-validation
chore/update-pre-commit-hooks
refactor/extract-validation-middleware
docs/update-api-reference
release/v1.2.0
```

## Protected Branches

- `main` is protected — never commit directly
- All changes enter via branch + merge/PR
- Delete branches after merge

## Best Practices

### One branch, one concern

A branch should map to a single feature, fix, or task. If the work spans multiple unrelated changes, use separate branches.

### Keep branches short-lived

Merge frequently. Long-lived branches accumulate conflicts and drift from main. Aim for branches that live hours to days, not weeks.

### Align type with commit type

The branch type should match the primary commit type used within it. A `feat/` branch should contain mostly `feat` commits. If you find yourself making `fix` commits on a `feat/` branch, the scope may be too broad.
