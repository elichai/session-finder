# OpenCode desktop session opening

Ctrl-O and `--open` must show the selected existing session in the native OpenCode desktop app and its recorded workspace. Enter keeps its terminal resume command. The user delegated implementation choices and confirmed the native desktop app as the target.

## Approaches

OpenCode 2.4.2 only accepts project/new-draft deep links. An upstream link extension would require a future OpenCode release. UI scripting or patching the installed app would depend on private application details. Use OpenCode's public experimental GUI plugin SDK instead: `ctx.tabs.open`, `ctx.sessions.current`, and main-process window focus.

## Design

A bundled GUI-only helper is installed explicitly with `session-finder --install-opencode-helper` under the global OpenCode plugin directory. Installation preserves existing different files and does not edit OpenCode configuration. No JavaScript runtime or package installation is needed.

The helper listens on a Unix socket in a private directory under `$XDG_CACHE_HOME` or `~/.cache`. Rust sends a bounded JSON request containing the native session ID and recorded cwd. The helper selects one native window, checks that the desktop's builtin server has that exact session and directory, and opens the existing tab. It acknowledges only after the current mounted session has the same ID, builtin server, and directory. Missing sessions and mismatches fail without creating sessions or changing the database selection. Custom database users must connect the desktop to the same sessions themselves.

Cold opening invokes the OS `opencode:` handler with an ignored helper host, then waits for the socket. No fabricated exact-session deep link is used. Warm opening uses the socket directly. A running macOS app with no windows is activated and the request waits for its next window. Each helper owns a unique socket filename: stale sockets are skipped, multiple live helpers are refused before sending a request, and no process unlinks another process's socket. Requests and acknowledgements have size limits and deadlines. The helper never sends a model prompt. Target macOS and Linux; native QA runs on the installed macOS app with isolated data/config/state.

## Validation

Test the real socket request/acknowledgement path, cold launching, missing/mismatched sessions, malformed requests/replies, unavailable helpers, concurrent opens, and confirmation before success. Verify SDK compatibility against the installed app using a controlled session and isolated desktop profile. Run the full Rust and helper suites plus formatting and Clippy. Get an independent review before opening a signed follow-up PR.
