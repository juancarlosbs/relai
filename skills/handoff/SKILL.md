---
name: handoff
description: Write a semantic handoff of the current coding session so another agent (Claude Code or Antigravity) can resume it with `relai open`. Use when the user asks to hand off, switch agents, save progress for another agent, or when quota is running out.
---

# Handoff

Write a concise handoff of this session so a different coding agent can pick
up exactly where you stopped, then give the user the command that opens it.

## 1. Pick the paths

- **Target**: the agent named by the user. Otherwise the other harness: `agy` if
  you are Claude Code, `claude` if you are Antigravity.
- **Directory** (first match wins; create it with mode `0700`):
  1. `$RELAI_STATE_DIR/handoffs`
  2. `$XDG_STATE_HOME/relai/handoffs`
  3. macOS: `~/Library/Application Support/relai/handoffs`
  4. Linux: `~/.local/state/relai/handoffs`
- **File name**: `<YYYYMMDD-HHMMSS>-<source>-to-<target>-skill.md` in UTC,
  where `<source>` is `claude` or `agy` (you).

## 2. Write the file

Create it with mode `0600` (for example `umask 077` before writing). Use these
sections, in this order, and keep the whole file under ~300 lines:

```markdown
# Session Handoff (<source> -> <target>)

- **Working directory:** `<absolute path>`
- **Branch:** `<git branch, if any>`
- **Written:** <UTC timestamp>

## Goal
What the user wants and why, in their terms. Include acceptance criteria.

## Decisions & Constraints
Choices made and the reason for each; rules the user set; things to avoid.

## Files Changed / Relevant
`path` — what changed or why it matters. Uncommitted work: say so.

## What Was Tried / Ruled Out
Approaches that failed and why, so they are not retried.

## Test Status
Exact commands run and their result (pass/fail counts, failing test names).

## Exact Next Step
The single next action, concrete enough to start without asking.
```

Rules:

- State facts from this session only; mark guesses as guesses.
- Never include secrets, tokens, passwords or private keys. Write `[REDACTED]`.
- Prefer paths, commands and error messages over prose.

## 3. Hand it over

Reply with the path and the command, nothing else needed:

```sh
relai open '<handoff path>' --to <target> --cwd '<working directory>'
```

Add `--auto` only if the user asked the next agent to continue without
confirming first.
