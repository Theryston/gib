## Agent skills

### Branch and PR base

The current base branch for new work and pull requests is `0.1.0`.

Fetch the base from `origin` before starting work. Create new branches from the updated remote ref with `git switch --no-track -c <branch> origin/<base>`. Use the same start point for worktrees.

Pass the configured base explicitly when opening a pull request with `gh pr create --base <base>`.

### Issue tracker

Issues and specs live in GitHub Issues for `Theryston/gib`. See `docs/agents/issue-tracker.md`.

### Triage labels

Triage uses the five default state labels. See `docs/agents/triage-labels.md`.

### Domain docs

This repo uses a single-context layout with a root `GLOSSARY.md` and ADRs in `docs/adr/`. See `docs/agents/domain.md`.
