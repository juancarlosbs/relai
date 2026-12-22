# relai

Fast, offline session handoff CLI for AI coding agents (Claude Code, Antigravity, and more), written in Rust.

Hit a rate limit in Claude Code? Pick up the exact same conversation in Antigravity (`agy`) with one command — and vice versa. No MCP server, no cloud sync, and no LLM calls required from the source harness.

> **Status:** Early design / work in progress.

## Why relai?

| Pain point when switching coding agents | How `relai` solves it |
|---|---|
| Quota runs out mid-task — the source agent can't even summarize | **100% offline extraction**: reads local session transcripts directly from disk |
| Raw transcripts are huge (1 MB+ of tool dumps & metadata) | Filters tool noise, keeps Human ↔ Assistant turns, touched files, commands, artifacts, and current `git status` / `git diff --stat` within a configurable char budget |
| Copy-pasting context manually across terminals | Single command (`relai from claude` / `relai from agy`) generates a structured Markdown handoff and `exec`s the target harness in the same `cwd` |
| Fear of the new agent blindly editing files on resume | **Safe bootstrap by default**: the target agent reads the handoff, summarizes where you left off in 3–5 lines, and waits for confirmation (`--auto` to continue immediately) |
| Locked into one agent ecosystem | Pluggable `HarnessAdapter` architecture — starts with `claude` ↔ `agy`, designed to extend to `codex`, `opencode`, `gemini-cli`, and more |

## Planned Usage

### 1. Emergency handoff (quota exhausted, offline)

```bash
# In your project directory, right after Claude Code hits a limit:
relai from claude

# Or the other way around (Antigravity -> Claude Code):
relai from agy
```

### 2. Pick a session from any project (`fzf`)

```bash
relai from claude --pick
```

### 3. Planned handoff (optional executive summary or in-session skill)

```bash
# Use the target harness's fast model (which still has quota) to prepend an Executive Summary:
relai from claude --summarize

# Or open a handoff written directly by an active agent via the bundled `handoff` skill:
relai open ~/.local/state/relai/handoffs/<file>.md --to agy
```

### 4. Bundled `handoff` skill

```bash
# Installs the embedded SKILL.md into your agent skill directories:
relai install-skill
```

## How It Works

1. **Read-only local discovery**: Reads Claude Code's `projects/*/*.jsonl` and Antigravity's `conversation_summaries.db` (strictly read-only SQLite) + live `transcript.jsonl`.
2. **Compact, redacted handoff**: Extracts clean conversation turns (head + tail window if over budget), files edited/read, commands run, artifacts, and current Git state. Common secret/token patterns are redacted before writing.
3. **Private handoff file**: Atomically writes the handoff Markdown with `0600` permissions in a `0700` state directory (`~/.local/state/relai/handoffs/` on Linux, `~/Library/Application Support/relai/handoffs/` on macOS).
4. **Clean `exec` handoff**: Passes only the handoff file path (never transcript contents in `argv`) to the target harness in the session's `cwd`.

## Supported Harnesses

- **Claude Code** (`claude`) — initial release
- **Antigravity** (`agy`) — initial release
- **Extensible**: `HarnessAdapter` trait for adding `codex`, `opencode`, `gemini-cli`, etc.

## Development

Requires stable Rust (`rustup` or `mise`). Run the setup script to verify your toolchain and run the test suite:

```bash
./scripts/setup.sh
```

See [CONTRIBUTING.md](CONTRIBUTING.md) for prerequisites, daily checks (`fmt`, `clippy`, `test`), code conventions, and PR guidelines.

## License

MIT
