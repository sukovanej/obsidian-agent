# obsidian-agent

Keeps an Obsidian vault in sync between your computers and your own server, and lets Claude read and edit the server's copy over MCP.

iCloud keeps syncing between the iPhone and the computers. On each computer, `obsidian-agent client` runs as a daemon and syncs the same vault folder with the server. On the server, `obsidian-agent server` stores the canonical copy as plain files, serves the sync API, and exposes MCP tools at `/mcp`.

```
iPhone ──iCloud──┬── Windows PC   (client) ──┐
                 └── Personal Mac (client) ──┼── HTTPS ── server (sync + MCP) ── Claude
Work Mac         (client, no iCloud) ────────┘
```

The iPhone can't run the daemon, so phone edits reach the server only when one of the iCloud computers is awake and running the client.

## Layout

| Crate | Path | What it does |
|---|---|---|
| `obsidian-agent-core` | `crates/core` | Vault paths (NFC, no `..`), BLAKE3 hashing, ignore rules, wire types, three-way merge, atomic writes |
| `obsidian-agent-server` | `crates/server` | SQLite change log, blob store, axum sync API, SSE change feed, MCP tools (`rmcp`) |
| `obsidian-agent-client` | `crates/client` | File watcher, push/pull engine, conflict handling, local state, self-update from GitHub releases |
| `obsidian-agent` | `crates/cli` | The single binary, with `server` and `client` subcommands |
| `obsidian-agent-wasm` | `crates/wasm` | JavaScript bindings of the core crate, compiled to WebAssembly for the plugin |

`plugin/` is an Obsidian plugin that syncs a vault on the iPhone (or any Obsidian) straight with the server.

`deploy/` has the droplet provisioning script, its pinned tools, systemd units, the Caddyfile and a launchd plist for macOS clients.

## Quick start

Tools are pinned in `mise.toml`. Install [mise](https://mise.jdx.dev), then:

```bash
mise install
```

```bash
cargo build --release
```

Generate two API keys, one for the daemons and one for Claude:

```bash
target/release/obsidian-agent gen-key
```

Run a server locally:

```bash
target/release/obsidian-agent server --data-dir ./data --sync-api-key SYNC_KEY --mcp-api-key MCP_KEY
```

Point a client at a vault:

```bash
target/release/obsidian-agent client --vault ~/path/to/vault --server http://127.0.0.1:8787 --api-key SYNC_KEY
```

The first run uploads the vault. Run the client on a second vault folder and it downloads everything. Add `--once` to sync a single time and exit.

To seed the server from an existing vault, copy the vault into `<data-dir>/vault` before starting the server. It imports whatever it finds there.

## Auth

Two static API keys, set when the server starts. Keys must be at least 32 characters; `gen-key` prints 64 random hex characters.

- The sync key (`--sync-api-key`, `OA_SYNC_API_KEY`) is for the daemons and only opens `/api/*`.
- The MCP key (`--mcp-api-key`, `OA_MCP_API_KEY`) is for Claude and only opens `/mcp`.

Send a key as `Authorization: Bearer <key>` or `X-API-Key: <key>`. The server never reads keys from the URL. A missing or wrong key gets a plain 401 with no OAuth metadata, and there are no `/.well-known/oauth-*` routes, so Claude clients don't attempt OAuth. There is no OAuth support.

To rotate a key, change it in the server's environment, restart, and update each client.

## Connect Claude

**Claude Code**, from the command line:

```bash
claude mcp add --transport http obsidian https://vault.example.com/mcp --header "Authorization: Bearer MCP_KEY"
```

Or in a project's `.mcp.json`, keeping the key in an environment variable:

```json
{
  "mcpServers": {
    "obsidian": {
      "type": "http",
      "url": "https://vault.example.com/mcp",
      "headers": { "Authorization": "Bearer ${OBSIDIAN_MCP_KEY}" }
    }
  }
}
```

**Claude apps** (claude.ai, Desktop): Settings, Connectors, add a custom connector with URL `https://vault.example.com/mcp`. Under request headers, add `authorization` with value `Bearer MCP_KEY` (Claude sends the value exactly as typed), or `x-api-key` with value `MCP_KEY`. On Team and Enterprise plans only an Owner can add it. Auth settings can't be edited later; remove and re-add the connector to change the key.

Tools: `list_notes`, `read_note`, `write_note`, `append_note`, `edit_note`, `move_note`, `delete_note`, `search`, `recent_changes`, `note_history`, `revert_note`.

Each MCP write is logged as a revision by device `mcp`. The daemons pull it within a second, and `revert_note` undoes it.

## Deploy on a droplet

Provisioning runs from your machine over SSH. It cross-compiles a static Linux binary locally (Rust, zig and cargo-zigbuild, all pinned in `mise.toml`), so the droplet needs no Rust toolchain or compiler.

1. Create an Ubuntu droplet and point a DNS name at it.
2. Tell mise where it is, in `mise.local.toml` (git-ignored):

   ```toml
   [env]
   OA_SSH = "root@203.0.113.10"
   OA_PUBLIC_HOST = "vault.example.com"
   ```

3. Provision:

   ```bash
   mise run server:provision
   ```

4. Read the generated API keys:

   ```bash
   mise run server:keys
   ```

`server:provision` uploads `deploy/` and the binary, then runs `deploy/provision.sh` on the droplet. On every server the script:

- creates an `obsidian-agent` system user and installs the binary and its systemd unit
- generates the two API keys into `/etc/obsidian-agent/obsidian-agent.env` on the first run only (mode 0640, readable by the service user)
- writes the site to `/etc/caddy/sites/obsidian-agent.caddy`, validates the whole Caddy config, and rolls the site file back if validation fails
- checks `/health` locally, and `server:provision` then checks `https://$OA_PUBLIC_HOST/health` from your machine

What happens to Caddy depends on the server:

- **No Caddy yet.** The script installs mise itself (pinned by version and SHA-256 checksum), then the Caddy pinned in `deploy/mise.toml` under `/opt/mise`. It adds a `caddy` user, its own `caddy.service` and a main Caddyfile that imports `/etc/caddy/sites/*.caddy`.
- **Caddy already runs there** (for example from apt, serving other sites). The script leaves its binary, unit and main Caddyfile alone and runs `systemctl reload caddy`, so the other sites keep serving. The main Caddyfile must contain `import /etc/caddy/sites/*.caddy`; the script stops and says so if it doesn't. mise is not installed in this case.

Running it again is safe and keeps the keys. To upgrade the pinned Caddy or mise, change the version and run `server:provision` again.

Other tasks:

```bash
mise run server:deploy
```

```bash
mise run server:logs
```

`server:deploy` builds and ships a new binary and restarts the service. `server:logs` follows the journal of both services.

For an ARM server, set `OA_SERVER_TARGET = "aarch64-unknown-linux-musl"` in `mise.local.toml`.

The MCP endpoint rejects `Host` headers outside loopback and `OA_PUBLIC_HOST`. The server also rescans its vault folder every 10 seconds, so you can run Claude Code on the droplet in `/var/lib/obsidian-agent/vault` and its edits sync like any other.

## Traces and metrics

The server can export OpenTelemetry traces and metrics over OTLP/HTTP (protobuf). Export is off by default. Set the standard OpenTelemetry variables to turn it on, for example in `/etc/obsidian-agent/obsidian-agent.env` on the droplet:

```bash
OTEL_EXPORTER_OTLP_ENDPOINT=https://otlp.example.com
OTEL_EXPORTER_OTLP_HEADERS=authorization=Bearer%20TOKEN
```

A signal is exported when `OTEL_EXPORTER_OTLP_ENDPOINT` or its own endpoint (`OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`, `OTEL_EXPORTER_OTLP_METRICS_ENDPOINT`) is set, or when `OTEL_TRACES_EXPORTER` or `OTEL_METRICS_EXPORTER` is `otlp`. Setting either of those to `none` turns that signal off, and `OTEL_SDK_DISABLED=true` turns off both. The server refuses to start if `OTEL_EXPORTER_OTLP_PROTOCOL` asks for anything but `http/protobuf`, since sending HTTP to a collector's gRPC port would fail silently. The exporter reads the other `OTEL_EXPORTER_OTLP_*` variables (headers, timeout, `gzip` compression), the batch span processor reads `OTEL_BSP_*`, and the metric reader reads `OTEL_METRIC_EXPORT_INTERVAL`. `service.name` defaults to `obsidian-agent-server`; `OTEL_SERVICE_NAME` or `OTEL_RESOURCE_ATTRIBUTES` override it.

Spans:

- One server span per HTTP request, named after the route (`PUT /api/files/{*path}`). It continues a W3C `traceparent` sent by the caller.
- One span per MCP tool call (`tools/call read_note`), a child of the `POST /mcp` request that carried it, with the tool name and MCP session id.

Metrics:

| Name | Type | Attributes |
|---|---|---|
| `http.server.request.duration` | histogram, seconds, up to the response headers | method, route, status code |
| `mcp.server.operation.duration` | histogram, seconds | tool name, `error.type` when the call failed |
| `obsidian_agent.sync.writes` | counter | `put` or `delete`, and `written`, `unchanged` or `conflict` |
| `obsidian_agent.rescan.changes` | counter | |
| `obsidian_agent.events.streams` | up-down counter of open `/api/events` feeds, about one per connected daemon | |

No span or metric carries a note path, note content or search query. Routes appear as their template and tool calls by name only. Only the two kinds of span above are exported, with no log lines attached, whatever `RUST_LOG` says. Spans from dependencies, such as rmcp's, which hold whole MCP messages at trace level, stay out of the export. The server's spans also stay out of the console log. Only the server exports; the client daemon logs to stderr as before.

Request spans start before the API key check, so a caller without a key still gets a span (and a 401), and its `traceparent` decides whether that request is sampled.

## Install the client

Each GitHub release has an `obsidian-agent` binary for macOS, Windows and Linux. On macOS and Linux, `install.sh` picks the one for your machine, checks its SHA-256 against the `.sha256` file next to it in the release, and puts it in `~/.local/bin`:

```bash
curl -fsSL https://raw.githubusercontent.com/sukovanej/obsidian-agent/main/install.sh | sh
```

Set `OA_VERSION=0.3.0` for a specific release, or `OA_INSTALL_DIR` for another folder. Pick one the daemon can write to, since it replaces the binary when it updates. Running the script again reinstalls.

On Windows, `install.ps1` does the same in PowerShell, installs to `%LOCALAPPDATA%\Programs\obsidian-agent` and adds that folder to your user PATH (set `OA_NO_MODIFY_PATH=1` to skip that). It takes the same `OA_VERSION` and `OA_INSTALL_DIR`, and can replace the binary of a running daemon:

```powershell
irm https://raw.githubusercontent.com/sukovanej/obsidian-agent/main/install.ps1 | iex
```

The binaries in each release are `obsidian-agent-x86_64-pc-windows-msvc.exe`, `obsidian-agent-aarch64-apple-darwin`, `obsidian-agent-x86_64-apple-darwin`, `obsidian-agent-x86_64-unknown-linux-musl` and `obsidian-agent-aarch64-unknown-linux-musl`. Windows on ARM runs the x64 one under emulation. To fetch one by hand on a Mac, use `curl`, not a browser: macOS quarantines what a browser downloads and then refuses to run an unsigned binary.

### Auto-update

A release binary running as a daemon keeps itself up to date. A minute after it starts, and every 6 hours after that, it asks GitHub for the latest release. If that release is newer and has a binary for this platform, the daemon:

1. downloads it into the folder the running binary is in,
2. checks it against the SHA-256 digest GitHub lists for the asset,
3. runs it with `--version` and expects the new version back,
4. keeps the running binary as `obsidian-agent.old` and puts the new one in its place,
5. finishes the sync in progress and restarts with the same arguments.

On macOS and Linux the new binary takes over the same process, so launchd and systemd keep tracking it. On Windows the daemon starts the new binary and exits. The new process waits for the old one to let go of the state folder before it syncs, so two daemons never sync the same vault at once.

A new version starts on trial. If it crashes or fails to start within its first 2 minutes, or gets restarted 3 times without lasting that long, the daemon puts `obsidian-agent.old` back, restarts into it, and writes the bad version to `obsidian-agent.skip` so it won't install it again. A later release installs as usual. Once the new version has run for 2 minutes, the daemon deletes `.old`. Under launchd and systemd a crash loop rolls back by itself. On Windows nothing restarts a daemon that crashed during startup, so the rollback happens on the next start.

If a check or an install fails, the running binary stays as it was and the daemon tries again at the next check. It skips pre-releases. It needs write access to the binary's folder, which is why the launchd plist uses `~/.local/bin` and not `/usr/local/bin`. Leftovers of a download cut short are removed on the next start.

The SHA-256 check catches a corrupted download. It doesn't prove who built the binary: the digest and the binary both come from GitHub, so anyone who can publish a release in this repository can ship code to every daemon. Downloads go over HTTPS only.

On macOS the release binaries are not signed with a Developer ID. If macOS asked you to allow the daemon access to the iCloud folder, it may ask again after an update, because the permission is tied to the exact binary. Until you allow it again, the daemon logs errors and syncs nothing; it doesn't treat unreadable files as deleted.

`--no-auto-update` (or `OA_NO_AUTO_UPDATE=true`) turns updates off; a version already on trial still rolls back if it fails. `--once` never updates, and neither does a binary built from source: only the release workflow builds in the name of the asset to fetch.

## Run the client as a service

**macOS.** Fill in `deploy/launchd/com.obsidian-agent.client.plist`, copy it to `~/Library/LaunchAgents/` and load it with `launchctl bootstrap gui/$(id -u) <plist>`. The Obsidian iCloud vault lives under `~/Library/Mobile Documents/iCloud~md~obsidian/Documents/`.

**Windows.** For now, use a logon task:

```powershell
schtasks /Create /TN obsidian-agent /SC ONLOGON /TR "$env:LOCALAPPDATA\Programs\obsidian-agent\obsidian-agent.exe client --vault C:\Users\YOU\iCloudDrive\iCloud~md~obsidian\VAULT --server https://vault.example.com --api-key SYNC_KEY"
```

**Work laptop.** `--only Work` limits sync to one folder, so personal notes stay off the machine.

## Sync the iPhone with the plugin

The iPhone can't run the client daemon, so `plugin/` is an Obsidian plugin that does the same job inside the Obsidian app. Its sync engine is a TypeScript port of `crates/client/src/sync.rs`. Hashing, path normalization, ignore rules and merging come from the Rust core crate compiled to WebAssembly, so the phone merges exactly like the Macs.

How it behaves:

- It pulls on start, every 10 seconds while Obsidian is open, and when Obsidian comes back to the foreground. It pushes an edit 1.5 seconds after you stop typing.
- iOS doesn't run Obsidian in the background, so nothing syncs while the app is closed. Opening it catches up.
- Conflicts work as on the desktop: a clean three-way merge when possible, otherwise a `Name (conflict iphone 2026-12-18 0930).md` copy and a notice.
- `.obsidian/` doesn't sync through the plugin, except CSS snippets in `.obsidian/snippets/`. An agent can write a snippet over MCP and it shows up under Settings, Appearance, CSS snippets, where you turn it on. With "Only sync these folders" set, add `.obsidian/snippets` to the list to keep them. The plugin checks for local snippet edits on every poll, since Obsidian reports no events for its config folder. The API key sits in `.obsidian/plugins/obsidian-agent/data.json`; the sync state stays in Obsidian's per-device storage.

Give the plugin a vault that nothing else syncs. Running it and iCloud on the same vault means two sync engines fight over the same files. On the iPhone, create a new vault with "Store in iCloud" off, then install and enable the plugin. With an empty vault it downloads everything; files that already exist and differ become conflict copies.

Build it:

```bash
mise run plugin:build
```

That writes `plugin/dist/main.js` (about 1 MB, the WebAssembly inlined) and `plugin/dist/manifest.json`. Obsidian loads plugins from `<vault>/.obsidian/plugins/obsidian-agent/`. On a desktop vault:

```bash
mise run plugin:install ~/path/to/vault
```

The iPhone's Files app hides `.obsidian`, so install it there with BRAT, a community plugin that installs plugins from GitHub releases:

1. On the iPhone, in Obsidian, install and enable BRAT from Community plugins.
2. In BRAT, choose "Add beta plugin", enter `sukovanej/obsidian-agent`, pick the latest version and enable the plugin when asked.

BRAT checks for new releases when Obsidian starts and updates the plugin.

To release a new version, raise `version` in the root `Cargo.toml` and in `plugin/manifest.json`, run `cargo build` so `Cargo.lock` follows, commit, then push a tag with the same version and no `v`:

```bash
git tag 0.1.0
```

```bash
git push origin 0.1.0
```

`.github/workflows/release.yml` checks that the tag matches both versions, runs the plugin tests, builds the client binaries, and publishes one release with all of them plus `main.js` and `manifest.json`. A tag with a suffix, like `0.2.0-beta.1`, becomes a pre-release: BRAT can install it, the daemons ignore it. A pull request that changes the workflow, `Cargo.toml` or `Cargo.lock` runs the builds, smoke-tests every binary (the Intel one under Rosetta, the ARM Linux one on an ARM runner) and publishes nothing.

Then, in Obsidian, open Settings, Community plugins, enable "obsidian-agent sync", and in its settings enter the server URL and the sync API key (`mise run server:keys`, the `OA_SYNC_API_KEY` line). "Apply and sync" starts it. The device name defaults to `iphone` and shows in the server's change log.

## iCloud settings that matter

- macOS: in Finder, right-click the vault folder and choose "Keep Downloaded". Windows: "Always keep on this device". Evicted files are placeholders, and the client skips them rather than treating them as deleted, but a vault that is fully on disk avoids surprises.
- `.obsidian/` does not sync through the server unless you pass `--sync-obsidian-config`. iCloud already carries it between personal devices. Turn it on for the work laptop if you want the same plugins there. CSS snippets in `.obsidian/snippets/` sync either way, unless `--only` leaves them out; pass `--ignore '.obsidian/snippets/**'` to keep them local.

## How sync works

The server keeps one row per path (hash, revision) plus an append-only log, and every version's bytes in a content-addressed blob store. Each client remembers the hash and revision it last agreed on with the server for each path, and keeps the agreed text as a merge base.

- A local file whose hash differs from the agreed one has local edits. The client uploads it with `x-oa-base: <agreed hash>`.
- The server accepts if the base matches. If the server already holds the exact same bytes, it accepts that as a no-op. That rule makes iCloud's duplicate delivery harmless: two devices pushing the same edit produce one revision.
- Otherwise the server answers 409 with its current version. The client three-way merges text files against the agreed base. When the merge is clean, it pushes the merged result. When edits overlap, or the file is binary, the server's version keeps the path and the local copy becomes `Note (conflict <device> <date>).md`.
- An edit beats a delete on either side.
- The server pushes new revision numbers over SSE (`/api/events`). Clients pull on each event, every 60 seconds, and do a full scan every 5 minutes.

Ignored everywhere: `.DS_Store`, `*.icloud`, `.obsidian/workspace*.json`, `.trash/`, `.git/`, editor temp files.

## Development

Everything runs through mise tasks with pinned tools. `mise tasks` lists them.

```bash
mise run check
```

`check` runs what CI runs: it fails on a test in `src/` (Rust or plugin), shellcheck findings in `install.sh` and `deploy/`, unformatted code, any clippy warning, a rustdoc warning or a failing test. The pieces on their own:

```bash
mise run fmt
```

```bash
mise run lint
```

```bash
mise run test
```

Conventions:

- Tests live in a `tests/` directory, never in `src/`: `crates/<crate>/tests/` for the Rust crates, `plugin/tests/` for the plugin. They test through each crate's public API. `crates/server/tests/http_auth.rs` checks the header forms Claude sends, the 401 responses, the absence of OAuth discovery routes and the `Host` check. `crates/client/tests/sync.rs` starts a real server and several client vaults and covers propagation, iCloud echoes, merges, conflict copies, delete-vs-edit, evicted files, binary files, server-side edits and the live daemon. `crates/client/tests/update.rs` runs the self-update against a fake GitHub API. `crates/cli/tests/install_sh.rs` and `install_ps1.rs` run the install scripts against a fake release; the PowerShell one runs only on Windows.
- Lints are set once in the root `Cargo.toml` under `[workspace.lints]`: `clippy::pedantic` plus `unwrap_used`, `dbg_macro`, `todo` and `print_stdout`, and `unsafe_code` is forbidden. Every crate opts in with `[lints] workspace = true`. To silence a lint, use `#[expect(lint, reason = "...")]` on the narrowest item, not a crate-wide `allow`.
- `plugin/tests/` runs the plugin's sync engine against a real server, including a round trip with the Rust client, and loads the built `main.js` against a stub of the Obsidian API. `mise run plugin:lint` type-checks with `tsc` and runs `oxlint` and `oxfmt --check`; `mise run plugin:fmt` formats with `oxfmt` and applies `oxlint` fixes.
- `mise.toml` pins Rust (with rustfmt, clippy, the Linux musl targets and wasm32), zig, cargo-zigbuild, shellcheck, Node and the wasm-bindgen CLI. npm packages, oxlint and oxfmt included, are pinned to exact versions in `plugin/package-lock.json`. `rustfmt.toml` and `.editorconfig` set formatting. The minimum supported Rust is 1.91, set by the dependencies.
- CI (`.github/workflows/ci.yml`) installs the same pinned tools with `jdx/mise-action`, runs `mise run check` and `mise run build:server` on Linux, runs the tests on macOS and Windows, and builds with Rust 1.91.

## Not done yet

- Guard against iCloud delivering an older version after a newer one was pulled. The client would push it as a fresh edit. The old version stays in history and `revert_note` recovers it.
- Windows service and macOS installers.
- Full-text index (`tantivy`), backlinks, and link rewriting in `move_note`. `search` is a plain substring scan today.
- Garbage collection of old blobs.
- A test of the plugin inside the Obsidian app on a phone. The tests cover the engine and the bundle, not Obsidian's own vault API.
