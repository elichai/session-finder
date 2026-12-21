# session-finder

Search local Claude Code, Codex, GitHub Copilot CLI, OpenCode, VS Code Chat, and Cursor sessions by working directory, session ID, or conversation text. VS Code support covers Copilot and other extensions using the native Chat view.

Sessions appear most-recent first. By default, search matches the typed phrase; pass `--fuzzy` for looser subsequence matching.

## Install

### Requirements

- **fzf 0.71.0 or later** (required for field-based selection tracking across refreshes).
- **SQLite** is bundled into the binary; no system SQLite library is needed.
- **Provider CLIs** (Claude, Codex, Copilot, OpenCode) are needed only to run terminal resume commands. Reading session history does not require them. OpenCode terminal resume targets OpenCode v2.

**macOS (Homebrew):**

```sh
brew install fzf
```

**Linux (Debian / Ubuntu):**

```sh
sudo apt-get update
sudo apt-get install fzf
fzf --version
```

Distribution packages may be older than 0.71.0. If yours is, install a newer binary from the [official fzf releases](https://github.com/junegunn/fzf/releases) and place it earlier in `PATH`.

> **Linux platform notes:** Set `SESSION_FINDER_CURSOR_DB` to Cursor's database path. Clipboard copying still requires macOS `pbcopy`. On Linux, Enter prints the command even when copying is unavailable.

### Prebuilt binaries

Download the archive for your platform and `SHA256SUMS` from [GitHub Releases](https://github.com/elichai/session-finder/releases):

| System | Archive |
| --- | --- |
| macOS Intel (11+) | `session-finder-x86_64-apple-darwin.tar.gz` |
| macOS Apple Silicon (11+) | `session-finder-aarch64-apple-darwin.tar.gz` |
| Linux x86_64 | `session-finder-x86_64-unknown-linux-musl.tar.gz` |
| Linux ARM64 | `session-finder-aarch64-unknown-linux-musl.tar.gz` |

Linux archives are static musl binaries with bundled SQLite and no shared-library dependencies. macOS binaries link only system libraries (deployment target 11.0; built on macOS 15; not signed or notarized).

Example on Apple Silicon:

```sh
shasum -a 256 --ignore-missing -c SHA256SUMS
tar -xzf session-finder-aarch64-apple-darwin.tar.gz
mkdir -p ~/.local/bin
install -m 755 session-finder ~/.local/bin/session-finder
~/.local/bin/session-finder --help
```

On Linux, use `sha256sum --ignore-missing -c SHA256SUMS` and add `~/.local/bin` to `PATH` if needed.

### Build from source

Requires a current stable [Rust toolchain](https://rust-lang.org/tools/install/) and a C compiler for bundled SQLite (`xcode-select --install` on macOS, `sudo apt-get install build-essential` on Debian/Ubuntu).

```sh
cargo install --path .
session-finder
```

## Usage

### Interactive picker

Run `session-finder` (or `session-finder --fuzzy`) to open the picker.

| Key | Action |
| --- | --- |
| **Enter** | Copy (macOS) and print the resume command. Still prints if clipboard copying is unavailable. |
| **Ctrl-O** | Open the selected session in its desktop app (where supported). |
| **Ctrl-A** | Toggle searching assistant answers (`assistant ON`/`OFF` in header; starts `OFF`). |
| **Ctrl-R** | Refresh history in place without closing the panel. Keeps the query and assistant-search state, and tracks selection by provider and session ID. |
| **Esc / Ctrl-C** | Close normally. Picker failures return a non-zero exit status. |

**Search behavior:**

- `FZF_DEFAULT_OPTS` is still read for appearance and custom key bindings, while search mode is set explicitly.
- Both phrase and `--fuzzy` modes use literal characters and smart case (lowercase queries ignore case; any uppercase letter makes the query case-sensitive). Accents are distinct, and fzf extended-search operators are disabled.
- Search always covers user messages, session IDs, and full working directories, plus titles (Cursor, OpenCode, VS Code) and workspace targets / participant IDs (VS Code).
- Assistant answers are always indexed, so toggling **Ctrl-A** does not reread history. Tool output and reasoning blocks are excluded.
- A `*` after the provider name marks an archived session.
- The preview pane shows the full directory, session ID, and a highlighted matching passage (or the opening user message when the query is empty). Fuzzy highlighting shows a valid subsequence, which can differ from fzf's preferred alignment.

### CLI commands

```sh
session-finder                           # interactive picker (phrase match)
session-finder --fuzzy                   # interactive picker (subsequence match)
session-finder --list                    # recent-first tab-separated list
session-finder --print SESSION_ID        # print one resume command
session-finder --open SESSION_ID         # open that session in its app
session-finder --rebuild                 # force a full reparse of cached files
```

Prefix an ID with its provider (for example `VSCode:ID` or `Claude:ID`) to disambiguate IDs shared across providers.

## Providers

| Provider | History source | Enter (copy/print) | Ctrl-O / `--open` |
| --- | --- | --- | --- |
| **Claude** | `~/.claude/projects` | `cd` + `claude --resume` | `claude --desktop --resume` |
| **Codex** | `~/.codex/sessions`, `~/.codex/archived_sessions` | `codex resume` (restores archived) | `codex://threads/<id>` |
| **Copilot CLI** | `~/.copilot/session-state` or `$COPILOT_HOME/session-state` | `cd` + `copilot --resume` | Terminal only |
| **OpenCode** | SQLite (`opencode.db`, read live) | `cd` + `OPENCODE_DB=... opencode --standalone --session` | `opencode://session/<id>` (Desktop 2.4.4+) |
| **VS Code** | `workspaceStorage` + `emptyWindowChatSessions` | `session-finder --open 'VSCode:ID'` (or workspace command) | Exact native chat in workspace (local & Remote-SSH) |
| **Cursor** | SQLite (`state.vscdb`, read live) | `open 'cursor://...'` (macOS) or `xdg-open 'cursor://...'` (Linux) | `cursor://...` via helper |

For Codex, Cursor, and OpenCode, **Ctrl-O** and `--open` use the [`open` crate](https://docs.rs/open/) to ask the operating system to open a desktop link. The corresponding app must be installed and registered for its URL scheme. On Linux, the crate can try other desktop launchers if `xdg-open` fails.

### Claude Code

- Scans projects recursively. When `<uuid>.jsonl` has a sibling `<uuid>/` directory, Session Finder skips that directory of tool results and subagent logs. An explicitly configured scan root is always visited.
- `Ctrl-O` runs `claude --desktop --resume ID` in the recorded working directory.
- Requires Claude Code 2.1.285 or later, Claude Desktop, and a Claude subscription. Claude rejects a session that is still running in another terminal.

### Codex

- Reads active (`~/.codex/sessions`) and archived (`~/.codex/archived_sessions`) rollouts. Internal review and subagent runs are excluded.
- `Ctrl-O` opens the Codex desktop link. Terminal resume restores an archived chat to active history.

### GitHub Copilot CLI

- Reads `<session-state>/<id>/events.jsonl` (custom session IDs supported; legacy `history-session-state` format is not supported).
- Uses the latest recorded working directory and event timestamp, excludes subagent messages, tool output, and reasoning, and skips sessions without an absolute directory or user message.
- Enter copies `cd -- 'PWD' && copilot --resume='ID'`. Desktop opening is unavailable (`Ctrl-O` and `--open` report an error). When resuming from a non-default Copilot home, keep `COPILOT_HOME` set in that terminal.
- VS Code Copilot Chat is listed separately as `VSCode`.

### OpenCode

- Reads the SQLite database live on every launch and `Ctrl-R` refresh (read-only snapshot including committed WAL rows, without writing or migrating).
- Supports v2 (`session_v2`/`session_message`/`session_part` and earlier inline v2 answers) and v1 (`session`/`message`/`part`). When v2 tables exist, they are authoritative even after deletions; older retained v1 copies are not revived.
- Excludes child sessions, synthetic prompts, tool output, reasoning, and compaction summaries. Skips sessions without human text or a valid absolute directory. Current v2 staged reverts hide the reverted tail; ambiguous or legacy partial reverts are omitted conservatively. Legacy JSON-directory storage and remote servers are not scanned.
- **Enter** copies `cd -- 'PWD' && OPENCODE_DB='DATABASE' opencode --standalone --session 'ses_ID'`. Using `--standalone` ensures a shared background server cannot redirect to a different store. Note that OpenCode's CLI can create a new session if the ID was deleted; see the [OpenCode CLI reference](https://opencode.ai/docs/cli).
- **Ctrl-O** and `--open` send `opencode://session/<id>` to [OpenCode Desktop 2.4.4 or later](https://opencode.ai/changelog?area=desktop). No plugin is needed. If you installed the old helper, you can disable it or move `session-finder-opencode` out of `~/.config/opencode/plugins/` (or `$XDG_CONFIG_HOME/opencode/plugins/`).

  OpenCode looks up the ID across connected servers and selects the workspace. The link carries only the ID. Session Finder can verify that the OS accepted the request, but cannot confirm which tab opened. If you use a custom database, make sure Desktop can access that history or use **Enter** to pin the database in the terminal command.

### VS Code (and Remote-SSH)

- Scans `<workspaceStorage>/<hash>/chatSessions/<id>.json` and `.jsonl` plus sibling `globalStorage/emptyWindowChatSessions` under:
  - Linux: `~/.config/Code/User`, `~/.config/Code - Insiders/User`
  - macOS: `~/Library/Application Support/Code/User`, `~/Library/Application Support/Code - Insiders/User`
  - Remote-SSH servers: `~/.vscode-server/data/User`, `~/.vscode-server-insiders/data/User`
- Supports legacy snapshots and current mutation journals (nested sets, array updates, deletions), plus supplemental Copilot hook transcripts (`GitHub.copilot-chat/transcripts/<id>.jsonl`).
- Precedence per session ID: valid native journal > legacy snapshot > hook transcript. A valid empty or fully hidden native session suppresses older copies and is omitted. An incomplete trailing journal line is ignored during live writes; a corrupt journal is skipped so another valid copy can supply the session.
- `workspace.json` metadata is read once per workspace on every launch and `Ctrl-R` refresh without `--rebuild`. Multi-root workspaces retain their exact `.code-workspace` file.
- **Ctrl-O** opens saved native local chats directly via `code` or `code-insiders` with `--user-data-dir` (no helper extension needed). If Code is closed, Session Finder starts the workspace and waits for the runtime URL handler before sending the session route so Code does not drop the `session` parameter; if Code is already running, it opens a new target window and leaves the current workspace open. VS Code may show its standard local-file protocol confirmation. Deleted saves are checked before opening.
- **Enter** copies `session-finder --open 'VSCode:ID'` for exact-openable sessions, a workspace-opening command for recovery-only or nonstandard layouts, or a shell comment when no workspace is known.
- **Remote-SSH:** Server storage has no `workspace.json`. Session Finder recovers the folder from Copilot's debug log or paths mentioned in the chat and accepts it only when `md5("vscode-remote://ssh-remote%2B<host><folder>")` matches the storage directory name. `Ctrl-O` passes `vscode://vscode-remote/ssh-remote+<host><folder>?windowId=_blank&session=...` to `$BROWSER` (which VS Code's integrated terminal forwards to the client machine), or prints the URL if `$BROWSER` is unset. Multi-root remote workspaces are not recovered.

### Cursor

- Reads Cursor's desktop SQLite database live on every launch (consistent read-only snapshot including committed WAL updates). Excludes subagent chats and empty drafts.
- **Ctrl-O** opens the exact existing chat in Cursor Desktop through the local helper extension in `cursor-extension/`. **Enter** prints a command for the same link. Install the helper once on macOS:

  ```sh
  cd cursor-extension
  zip /tmp/session-finder-cursor.vsix extension.vsixmanifest '[Content_Types].xml' extension/package.json extension/extension.js
  /Applications/Cursor.app/Contents/Resources/app/bin/cursor --install-extension /tmp/session-finder-cursor.vsix
  ```

  Reload the Cursor window after updating the helper. The helper opens the recorded workspace or worktree before selecting the chat, using Cursor's internal session commands (which may change across Cursor updates). In classic mode, Cursor may show a saved transcript if the chat is no longer available. Errors are shown in Cursor and logged to the "Session Finder" output channel.

## Index, caching, and privacy

- Claude, Codex, Copilot CLI and VS Code use a private SQLite index at `~/.cache/session-finder/index.sqlite3` on macOS and Linux. The first run builds it from the original logs. After saving it successfully, Session Finder removes the old default `index.json` only if it recognizes a version 6 Session Finder index.
- Five scans can run together. Claude, Codex (including archives), and Copilot CLI plus VS Code check file sizes and modification times in three groups. Cursor and OpenCode each read a live, read-only snapshot of their own database. If a worker cannot start, its scan runs on the main thread.
- File discovery uses bounded queues and processes active Codex logs before archives, even when roots overlap. Up to eight workers parse new or changed logs. One transaction saves the changes and removes deleted files. If a source read fails, the previous index stays intact. Files deleted during a scan are skipped.
- The picker searches full user and assistant text. List and resume commands skip cached message bodies and stop processing each live conversation once they find its first usable user prompt. Use `Ctrl-R` to refresh an open picker.
- Session Finder rebuilds a missing index or a recognized database with incompatible table definitions or malformed metadata. Use `--rebuild` to reparse every file, including when the picker reports damaged message text. Full builds use a temporary database and atomic rename. A sibling `.lock` file coordinates concurrent refreshes.
- The index stores source paths as raw Unix bytes so non-UTF-8 names stay distinct. The first run with this format automatically rebuilds older SQLite indexes from the original logs.
- The cache contains unencrypted messages and stays on your machine. New cache directories use mode `0700` and files use `0600`. For `SESSION_FINDER_CACHE`, choose a missing or empty file, a Session Finder SQLite index or a version 6 JSON index. Session Finder leaves the default cache alone and refuses to replace unrecognized nonempty files even with `--rebuild`.

## Configuration

| Variable | Effect |
| --- | --- |
| `SESSION_FINDER_CACHE` | Override the SQLite index path (default `~/.cache/session-finder/index.sqlite3`). |
| `SESSION_FINDER_CLAUDE_ROOT` | Override Claude projects directory (default `~/.claude/projects`). |
| `SESSION_FINDER_CODEX_ROOT` | Override Codex sessions directory (default `~/.codex/sessions`). |
| `SESSION_FINDER_CODEX_ARCHIVE_ROOT` | Override archived Codex sessions directory (default `~/.codex/archived_sessions`). When both roots find the same path, the active copy takes precedence. |
| `SESSION_FINDER_COPILOT_ROOT` | Override Copilot `session-state` directory directly (otherwise `$COPILOT_HOME/session-state` or `~/.copilot/session-state`). |
| `SESSION_FINDER_VSCODE_ROOT` | Colon-separated list replacing default VS Code `workspaceStorage` roots (also reads each root's sibling `globalStorage/emptyWindowChatSessions`; uses `code-insiders` when path contains `Code - Insiders` or `.vscode-server-insiders`). |
| `SESSION_FINDER_CURSOR_DB` | Override Cursor SQLite database path (default `~/Library/Application Support/Cursor/User/globalStorage/state.vscdb`). |
| `SESSION_FINDER_OPENCODE_DB` | Override OpenCode SQLite database directly (highest precedence; relative paths resolve against the current working directory). |
| `OPENCODE_DB` | OpenCode's database override (relative paths resolve under `$XDG_DATA_HOME/opencode` or `~/.local/share/opencode`; `:memory:` has no persistent history). |
| `XDG_DATA_HOME` | Base data directory for OpenCode's default database (default `~/.local/share`). |
| `FZF_DEFAULT_OPTS` | Passed through to `fzf` for appearance and key bindings. |
| `BROWSER` | Client URL opener used for VS Code Remote-SSH chats. |
| `SESSION_FINDER_DEBUG` | When set, prints timing diagnostics to stderr. |

## Tests

```sh
cargo test
node --test cursor-extension/extension.test.js
```

## Releasing

The `CI` workflow runs formatting, Clippy, Rust tests, JS helper tests, runtime-dependency checks (`readelf` static musl on Linux, `otool -L` system dylibs on macOS), and the clean-environment smoke test on every pull request and push to `main`. The `Portable binaries` workflow runs on `v*` tags and manual (`workflow_dispatch`) runs: it invokes `CI` in `--release` mode, builds and verifies linkage for all four targets from scratch (without a build cache), and uploads archives (publishing only on tags). CI checks fail if Linux binaries require an ELF interpreter or shared libraries, or if macOS binaries link non-system dylibs.

To publish a release:

1. Merge release changes, bump `version` in `Cargo.toml`, run `cargo check` to update `Cargo.lock`, and push.
2. Push a matching tag (for example `git tag v0.1.5 && git push origin v0.1.5`) or create a release with that tag on GitHub. The tag must equal `v<Cargo version>`.
3. Once all builds pass, the workflow publishes all four archives and `SHA256SUMS`. Existing release titles and notes are preserved; duplicate asset uploads fail rather than overwriting published files.
