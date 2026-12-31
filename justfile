set dotenv-load := false

# Format all workspace crates
fmt:
    cargo fmt --all

# Check formatting without modifying files
fmt-check:
    cargo fmt --all --check

# Run clippy across all targets with warnings denied
lint:
    cargo clippy --workspace --all-targets -- -D warnings

# Run unit tests (no external infrastructure required)
test-unit:
    cargo test --workspace --lib --bins
    cargo test --workspace --doc

# Run all workspace tests
test: test-unit

# Run integration tests against Postgres and Valkey
integration:
    cargo test --workspace --tests --locked

# Check advisories, licenses, bans, and sources
vuln:
    cargo deny check

# Run all local quality gates
gates: fmt-check lint test-unit vuln

# Start local dev stack (Postgres, Valkey, Jaeger)
up:
    docker compose up -d

# Stop local dev stack
down:
    docker compose down

# Scaffold a new forward-only refinery SQL migration
migrate-create slug:
    #!/usr/bin/env bash
    set -euo pipefail
    dir="crates/portal-adapters/migrations"
    mkdir -p "$dir"
    last=$(ls "$dir"/V*__*.sql 2>/dev/null | sed -E 's/.*\/V([0-9]+)__.*/\1/' | sort -n | tail -1 || echo 0)
    next=$((last + 1))
    file="$dir/V${next}__{{slug}}.sql"
    printf -- "-- Migration V%s: %s (forward-only)\n" "$next" "{{slug}}" > "$file"
    echo "Created $file"

# Symlink CLAUDE.md to AGENTS.md so tool-specific entrypoints stay in sync
link-agents:
    ln -sf AGENTS.md CLAUDE.md

# Project .agents/ definitions, skills, and commands into .claude/ via symlinks
link-claude:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p .claude/agents .claude/skills
    for f in .agents/*.md; do
        base=$(basename "$f")
        [ "$base" = "README.md" ] && continue
        ln -sf "../../.agents/$base" ".claude/agents/$base"
    done
    for d in .agents/skills/*/; do
        name=$(basename "$d")
        ln -sfn "../../.agents/skills/$name" ".claude/skills/$name"
    done
    ln -sfn "../.agents/commands" .claude/commands

