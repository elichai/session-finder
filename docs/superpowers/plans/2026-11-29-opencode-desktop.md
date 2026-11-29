# OpenCode desktop implementation plan

> **For agentic workers:** Use superpowers:executing-plans for inline implementation, followed by an independent review.

**Goal:** Ctrl-O opens the selected OpenCode session in its native desktop workspace.

**Architecture:** Embed a GUI-only OpenCode helper in the Rust binary. Exchange bounded JSON over a private Unix socket; the helper uses public GUI SDK tab APIs and confirms the mounted session.

**Tech Stack:** Rust standard library, serde, Node built-ins supplied by Electron, OpenCode experimental GUI SDK.

**Spec:** `docs/superpowers/specs/2026-11-29-opencode-desktop-design.md`.

## Global constraints

- Preserve Enter's terminal resume behavior and OpenCode database selection.
- No new Rust or runtime JavaScript dependencies; no app patching or model prompts.
- Validate native IDs, absolute directories, private socket paths, bounded payloads, and deadlines.
- Never overwrite different installed helper files or edit the user's OpenCode configuration.

## Review focus

- Cold startup must not lose requests or report success before mounting the session.
- Wrong builtin server/session directory must fail, including custom database use.
- Stale sockets and concurrent requests must not target another window or replay an old request.
- Oversized, malformed, or incomplete messages must fail within a bounded time.
- Disabling/reloading the plugin or closing its window must not leave pending requests running.

### Task 1: Helper and transport

- [x] Add failing helper tests in `opencode-plugin/gui.test.cjs` for session routing, failure cases, request limits, and lifecycle cleanup.
- [x] Add failing Rust integration tests in `tests/opencode.rs` for warm/cold opens, error replies, and helper installation.
- [x] Implement `opencode-plugin/gui-experimental.cjs` and its manifest using SDK IPC state plus acknowledgements.
- [x] Implement `src/opencode_open.rs`: `open(&Session)`, `install()`, and shared socket path selection; integrate with `src/main.rs` and `src/args.rs`.
- [x] Run focused Rust/helper tests until green.

### Task 2: Product verification and delivery

- [x] Update picker preview, help, README, and CI helper test command.
- [x] Verify a controlled existing session in an isolated native desktop profile, including a second selection while the app is warm.
- [x] Run full Rust/helper tests, fmt, and strict Clippy.
- [x] Obtain an independent review, resolve findings, and rerun affected checks.
- [ ] Sign the commit, push the branch, and open a follow-up PR with validation and SDK limitations.

## Verification record

101 Rust tests and 14 JavaScript helper tests pass. Strict Clippy, formatting, whitespace checks, and the release build pass. Native macOS OpenCode 2.4.2 restored both controlled session transcripts in different workspaces, restored a closed window before selecting a session, and refused a copied store with a mismatched directory. No model prompt was submitted. The independent review's lifecycle and socket publication findings were fixed and rechecked. Linux native UI verification is left to a Linux desktop; CI builds and tests Linux musl targets.
