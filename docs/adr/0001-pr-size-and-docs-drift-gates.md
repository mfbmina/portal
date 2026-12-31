# Gate PR churn and documentation drift deterministically, and skip the comment budget

**Status: Superseded** by the `central-gate-hygiene` ruleset. PR size and documentation drift are
still gated, but no longer by scripts in this repository: the central gate runs both on every pull
request, and this template ships neither script nor a recipe for them. What follows is the
reasoning that still holds, kept short so the history is not lost.

Two kinds of growth make a service unreviewable, and neither is something a linter objects
to. The first is PR size: a change that outgrew its own decomposition arrives as one
reviewable unit and gets rubber-stamped, because nobody reviews 1500 lines twice. The
second is prose drift: a README that names a crate which was renamed, or a recipe that no
longer exists, is read as current long after the tree moved on.

This ADR made both deterministic gates instead of review habits, ratcheted against the branch
point: a warn band at 800 churn or 20 files, a failure at 1500 or 30, and a check of the root
docs against the tree (paths, recipes, relative links, ADR numbering). It also introduced
`docs/adr/` itself, whose convention is `NNNN-kebab-slug.md`.

## Considered options

- **Two deterministic gates** *(chosen, then moved)* — the number is not a matter of taste, so
  it does not get argued in review. Per-repo copies of the scripts drifted from each other, so
  the check moved to one central implementation that every repository shares.
- **A comment-budget gate, as the Go sibling template ships** *(rejected)* — its value comes
  entirely from `go/ast` knowing what a doc comment is, and a line-based scanner cannot reliably
  tell `///` and `//!` from a free-floating block. This still holds: free-floating prose is a
  judgement call for `code-quality-auditor`, with no number behind it.
- **A hard PR-size failure with no warn band** *(rejected)* — a migration or a dependency
  refresh is legitimately large; the warn band lets the author justify it in the PR.
- **Review discipline, documented but unenforced** *(rejected)* — the failure mode is silent.

## Consequences

- Deferred work is a tracker issue, not a `TODO`.
- The gate sees only what is spelled as a backticked path or recipe, so a fenced directory
  tree in a README is invisible to it. Backticking a path in order to say it is *absent* still
  reads as a citation, so phrase that without the backticks.
- A stacked PR is charged by the central gate for whatever it measures against; read that
  gate's documentation rather than a variable in this repository.

**Accepted ceiling**: the thresholds now belong to the central gate, not to this service, and
this ADR no longer records them as a decision. Upgrade path: if the central numbers stop fitting
this service, raise it with the platform team rather than reintroducing a local script.
