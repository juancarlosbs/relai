# relai

`relai` moves a coding-agent session between Claude Code (`claude`) and Antigravity (`agy`) when one of them runs out of quota. It reads the source agent's transcript from disk, writes a private Markdown handoff, and starts the other agent in the same directory with a prompt that points at that file. Nothing is sent over the network unless you pass `--summarize`.

```bash
# Claude Code hit its limit in this project. Continue in Antigravity:
relai from claude

# And back:
relai from agy
```

## Install

Prebuilt binaries for macOS (Apple Silicon, Intel) and Linux (x86_64, aarch64, statically linked with musl):

```bash
curl -fsSL https://raw.githubusercontent.com/juancarlosbs/relai/main/scripts/install.sh | sh
```

The script picks the binary for your OS and CPU, checks its SHA-256 against the release, and installs `relai` into `~/.local/bin`. It never leaves a partial binary behind. Two variables change that:

| Variable | Default | Effect |
|---|---|---|
| `RELAI_VERSION` | latest release | Install a specific release, e.g. `0.1.0` or `v0.1.0` |
| `RELAI_INSTALL_DIR` | `~/.local/bin` | Install somewhere else |

Other options:

- Download `relai-<target>.tar.gz` and its `.sha256` from [GitHub Releases](https://github.com/juancarlosbs/relai/releases).
- Build from source with stable Rust: `cargo install --git https://github.com/juancarlosbs/relai`. SQLite is compiled in (`rusqlite` with `bundled`), so no system library is needed.

## Quick start

```bash
relai adapters                 # which harnesses are installed
relai list                     # sessions for the current directory, newest first
relai from claude --dry-run    # write the handoff, print the launch plan, launch nothing
relai from claude              # write the handoff and start agy
```

`--dry-run` prints three lines, so you can check what would run:

```text
cwd: /home/you/projects/api
handoff: /home/you/.local/state/relai/handoffs/20260102-093000-claude-to-agy-1a2b3c4d.md
command: agy --prompt-interactive 'Read the relai handoff file at /home/you/.local/state/relai/handoffs/20260102-093000-claude-to-agy-1a2b3c4d.md - it holds the session another coding agent was working on. Summarize in 3-5 lines where we left off, then wait for my confirmation before editing files or running commands.'
```

## What goes into a handoff

A handoff is one Markdown file with these sections:

1. A header: session id, title, timestamps, working directory, branch and source transcript path.
2. `## Workspace & Git State`: current branch, `git status --short` (first 40 lines) and `git diff --stat`.
3. `## Files & Commands Touched`: files edited and read, and shell commands run with their last outcome.
4. `## Referenced Artifacts`: Antigravity's Markdown artifacts, when present.
5. `## Conversation Transcript`: user and assistant turns, blockquoted. When the session is longer than `--max-chars` (default 40,000), the first user turn and the latest turns are kept and the middle is replaced by a marker that names the source transcript.

## Commands

### `relai from <source> [session_id]`

Writes a handoff for a session and replaces itself with the target harness, started in the session's recorded working directory. Without an id it takes the newest session for the current directory. A unique id prefix is enough.

| Flag | Effect |
|---|---|
| `--to <harness>` | Target harness. Default: the other one (`claude` ↔ `agy`) |
| `-p`, `--pick` | Choose the session interactively from every directory |
| `--all-dirs` | Without an id, take the newest session from any directory |
| `--no-cd` | Start the target in the current directory instead of the session's |
| `--auto` | Let the target resume right away (see below) |
| `--extra-prompt <text>` | Append an instruction to the bootstrap prompt |
| `--launcher direct\|omarchy` | Start the target directly (default) or through `omarchy-agent`; also `RELAI_LAUNCHER` |
| `--summarize` | Prepend an executive summary written by the target's fast model |
| `--max-chars <n>` | Transcript budget, default 40000 |
| `--no-redact` | Keep secrets instead of masking them |
| `--dry-run` | Write the handoff, print `cwd:`, `handoff:` and `command:`, launch nothing |

If the recorded directory no longer exists, `relai` stops and suggests `--no-cd` instead of guessing.

### `relai open <handoff.md> --to <harness>`

Starts a harness on an existing handoff, for example one written by the bundled skill. Accepts `--cwd <dir>`, `--auto`, `--extra-prompt`, `--launcher` and `--dry-run`.

### `relai export --from <source> [session_id]`

Writes the handoff and prints its path; launches nothing. Accepts `--to`, `-p/--pick`, `--all-dirs`, `--max-chars`, `--no-redact`, `--summarize`, and `-o/--output <file>` to write somewhere other than the state directory.

### `relai list`

Prints sessions as a table, newest first. `--from <adapter>` limits it to one harness (default `all`), `--all-dirs` drops the current-directory filter, `--limit <n>` caps the rows (default 20).

### `relai adapters`

Shows each registered harness and whether it is available on this machine.

### `relai clean`

Deletes handoffs older than `--older-than-days` (default 30). `--dry-run` lists them instead.

### `relai install-skill`

Installs the bundled `handoff` skill (see below). `--targets all|agents|claude|agy` (default `all`), `--mode symlink|copy` (default `symlink`), `--force`, `--dry-run`.

## Safe mode and `--auto`

By default the bootstrap prompt asks the target agent to read the handoff, summarize in 3-5 lines where you left off, and wait for your confirmation before it edits files or runs commands. A fresh agent with partial context should not start changing code on its own.

`--auto` replaces that with "Resume the pending work immediately."

## Picking a session (`-p`, `--pick`)

With `fzf` on `PATH`, `--pick` opens it over every session from every directory. Without `fzf`, it shows a numbered list and reads your choice. Esc, Ctrl+C or an empty answer cancels, and nothing is written.

The picker also opens when you give no id, no session matches the current directory, and you are in a terminal. In a script or pipe `relai` never waits for input: it fails and points at `relai list --all-dirs`.

## Executive summary (`--summarize`)

`--summarize` pipes the finished handoff through stdin to the **target** harness's fast model (`agy -p --model flash` or `claude -p --model haiku`), so the agent that still has quota does the summarizing. The reply is redacted and inserted as `## Executive Summary` below the header. If the binary is missing, exits with an error, returns nothing or takes longer than 45 seconds, `relai` prints one warning and writes the handoff without the summary.

This is the only flag that sends session content off your machine.

## The bundled `handoff` skill

`relai from` works after the source agent is out of quota. When it still has some, the agent itself can write a better handoff: it knows which decisions mattered and what it already ruled out. The `handoff` skill tells it how, and the skill ships inside the binary:

```bash
relai install-skill            # ~/.agents/skills/handoff + symlinks for claude and agy
relai install-skill --dry-run  # show what would change
```

The canonical copy goes to `~/.agents/skills/handoff/SKILL.md`. `~/.claude/skills/handoff` and `~/.gemini/config/skills/handoff` become symlinks to it, or copies with `--mode copy`. Re-running is safe. If a skill file there differs from the bundled one, nothing is changed unless you pass `--force`, which renames the existing entry to `<name>.relai-backup-<timestamp>` rather than deleting it.

Ask the agent to "hand off to agy". It writes the handoff into the relai handoffs directory and replies with a `relai open <path> --to agy` command to run.

## Privacy and security

- Session data is read from disk and nothing is uploaded; only `--summarize` talks to a model.
- Antigravity's SQLite index is opened read-only, and with `immutable=1` when Antigravity is not running, so no `-wal`/`-shm` files are created next to it.
- Handoffs are written atomically with mode `0600` inside a `0700` directory.
- Common secrets are masked as `[REDACTED]` before writing: private key blocks, Anthropic, OpenAI, GitHub, Google and Slack tokens, and `Bearer` tokens. `--no-redact` turns this off. Redaction matches known patterns only; review a handoff before sharing it.
- The target harness receives the handoff path in its argv, never transcript text.
- Session titles and paths shown by `list` and the picker have control characters stripped, so a transcript cannot inject terminal escape sequences.

## Where data lives

| What | Location | Override |
|---|---|---|
| Claude Code sessions | `~/.claude/projects/*/*.jsonl` | `CLAUDE_CONFIG_DIR` |
| Antigravity sessions | `~/.gemini/antigravity-cli` (`conversation_summaries.db`, `brain/`) | `AGY_HOME` |
| Handoffs | macOS: `~/Library/Application Support/relai/handoffs`; Linux: `~/.local/state/relai/handoffs` | `RELAI_STATE_DIR` (uses `$RELAI_STATE_DIR/handoffs`), then `XDG_STATE_HOME` (uses `$XDG_STATE_HOME/relai/handoffs`) |

## Known limitations

- Two harnesses for now: Claude Code and Antigravity.
- Antigravity sessions missing from its index (no recorded directory) only appear with `--all-dirs`.
- No Windows release; the launcher replaces the process with Unix `exec`.

## Adding a new HarnessAdapter

Every harness is one type implementing `HarnessAdapter` (`src/adapters/mod.rs`). The CLI, handoff renderer, redaction and launcher only talk to that trait.

1. Create `src/adapters/<name>.rs` with a struct and implement:

   | Method | Returns |
   |---|---|
   | `name()` | Lowercase CLI id, e.g. `"codex"` |
   | `display_name()` | Label for tables and errors, e.g. `"Codex"` |
   | `default_skill_dir(home)` | Where `install-skill` puts the skill, e.g. `home/.codex/skills/handoff` |
   | `is_available()` | `true` if the binary is on `PATH` or its data directory exists |
   | `list_sessions(cwd, all_dirs)` | `SessionSummary` values, filtered to `cwd` unless `all_dirs` |
   | `extract_session(id)` | `ExtractedSession` for an exact id or a unique prefix |
   | `build_launch_command(prompt)` | Interactive argv, e.g. `["codex", "--", prompt]` |
   | `build_summarize_command(prompt)` | Non-interactive argv for `--summarize`; the handoff arrives on stdin |

2. Keep discovery offline and read-only. Open databases read-only, and never create files next to the harness's data.
3. Put only the prompt in argv. It names the handoff file and never contains transcript text.
4. Reuse `adapters::transcript` for JSONL streaming (with its 64 MiB per-line limit), id-prefix matching and turn merging.
5. Register the adapter in `AdapterRegistry::with_defaults()`. Update that function's test, and add a synthetic fixture under `tests/fixtures/`. Never commit real transcripts.

## Development

```bash
./scripts/setup.sh                          # toolchain check + cargo check + cargo test
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

Releases are built by `.github/workflows/release.yml` when a `v*` tag matching the `Cargo.toml` version is pushed. See [CONTRIBUTING.md](CONTRIBUTING.md) for code conventions and PR guidelines.

## License

MIT
