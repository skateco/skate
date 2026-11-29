---
name: conventional-commits
description: Name branches, write commit messages and PR titles in this repo using Conventional Commits. Use whenever creating a branch, committing, opening or renaming a PR, or squash-merging into main.
---

# Conventional Commits

Jab uses [Conventional Commits](https://www.conventionalcommits.org/en/v1.0.0/) for commit subjects and PR titles, and matching prefixes for branch names.

## Types

| Type | For |
|---|---|
| `feat` | New behaviour users or operators can see |
| `fix` | A bug fix |
| `docs` | README, specs and other docs only |
| `refactor` | Code change with no change in behaviour |
| `perf` | Faster or cheaper, same behaviour |
| `test` | Tests only |
| `build` | Dockerfile, go.mod, Makefile, chart packaging |
| `ci` | `.github/workflows` |
| `chore` | Anything else (lint config, tooling, generated files alone) |

A scope is optional and names the area, matching OpenSpec capability names where one fits: `feat(notifications): …`, `fix(scheduling): …`, `feat(web-ui): …`.

## Branches

`<type>/<short-kebab-name>`, e.g. `feat/add-notifications`, `fix/lost-task-lease`. For an OpenSpec change, use the change's name: `feat/<change-name>`.

## Commit messages

```
<type>[(scope)][!]: <subject>

<body: why, and what a reader of the diff could not tell>

<attribution lines, if the harness asks for them>
```

- The subject keeps the repo's plain-English voice after the prefix, says what changed for users where possible, has no trailing period, and stays under about 72 characters: `fix(web-ui): close hidden tabs' streams so the UI serves any number of tabs`.
- Working commits on a feature branch only need a type prefix; do not spend effort polishing them.
- `!` or a `BREAKING CHANGE:` footer marks a breaking API change. Jab is pre-release, so these are allowed, but still mark them.

## The commit that lands on main, and PR titles

These are what the history shows, so write them carefully:

- A PR title is a conventional subject: `feat(notifications): notify submitters and channels of Jab lifecycle changes`.
- A squash merge into main uses the PR title as its subject and a body summarising the whole change (what, why, anything deferred), not a list of the branch's commits.
- Pick the type from the change as a whole: a feature that also fixes bugs on the way is `feat`.

## Also

- Stage files by name; never `git add -A` or `git add .`.
- Commit, push, merge or open PRs only when asked.
