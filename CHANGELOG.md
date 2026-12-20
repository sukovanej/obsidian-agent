# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.4.0] - 2026-12-20

### Added

- The server exports OpenTelemetry traces and metrics over OTLP/HTTP when the standard `OTEL_EXPORTER_OTLP_*` variables are set. It opens a span for every HTTP request and MCP tool call, continuing a caller's W3C `traceparent`, and records request and tool call durations, sync writes by outcome, rescan changes and open change feeds. Export is off by default, and nothing exported contains note paths or content.

### Removed

- The droplet provisioning: `deploy/provision.sh`, its pinned tools, the systemd units, the Caddyfile and the `server:provision`, `server:deploy`, `server:keys` and `server:logs` tasks. The README's "Run the server" section lists what the server needs. `build:server` still builds a static Linux binary, and the launchd plist for macOS clients stays in `deploy/launchd/`.

### Fixed

- The server stops within seconds of SIGTERM. Before, each connected daemon's `/api/events` stream held graceful shutdown open, so every restart or deploy waited for systemd's 90-second stop timeout and a SIGKILL. The streams now end on shutdown, and requests still open 10 seconds later no longer keep the process alive.

## [0.3.0] - 2026-12-20

### Added

- The client daemon updates itself from GitHub releases. It checks every 6 hours, verifies the download against GitHub's SHA-256 digest, makes sure it runs, swaps it in and restarts. A new version that crashes or keeps restarting in its first 2 minutes is rolled back and skipped. `--no-auto-update` turns updates off; builds from source never update.
- The client takes a lock on its state folder, so a second daemon or `--once` run on the same vault stops with an error instead of syncing alongside the first.
- Releases carry an `obsidian-agent` binary for macOS (Apple silicon and Intel), Windows and Linux (x86_64 and ARM, static musl), each with a `.sha256` file.
- `install.sh` installs the client on macOS and Linux with one `curl ... | sh`, verifying the checksum.
- `install.ps1` does the same on Windows with `irm ... | iex`, and adds the install folder to the user PATH.
- The MCP server's `serverInfo` now has a title ("Obsidian Agent"), a description and the repository URL, alongside the name and version.

### Changed

- The plugin tests moved from `plugin/test/` to `plugin/tests/`, matching the Rust crates. `mise run lint:no-inline-tests` now also fails on a test in `plugin/src/`.
- `release-plugin.yml` is now `release.yml`. The tag must match the version in `Cargo.toml` as well as `plugin/manifest.json`.
- The launchd plist runs the binary from `~/.local/bin`, which the daemon can write to when it updates.

## [0.2.0] - 2026-12-18

### Added

- This changelog.

### Changed

- The plugin is linted with oxlint and formatted with oxfmt instead of Biome. Both are pinned in `plugin/package-lock.json`, so `mise.toml` no longer installs Biome. `mise run plugin:lint` and `mise run plugin:fmt` keep their names.

### Fixed

- CSS snippets in `.obsidian/snippets/` now sync to the plugin and the desktop client. Before, a snippet an agent wrote over MCP stayed on the server, because both skipped the whole `.obsidian/` folder. The plugin reloads Obsidian's snippet list after it writes one. The rest of `.obsidian/` still stays local by default.
- Changing the ignore rules now brings down server files the old rules skipped. Each device pulls once from revision 0 after its rules change; before, those files sat behind the device's cursor until someone edited them. This is also how existing devices get snippets already on the server.

## [0.1.0] - 2026-12-18

### Added

- `obsidian-agent server`: stores the canonical vault as plain files with a SQLite change log, serves the sync API with an SSE change feed, and exposes MCP tools at `/mcp`.
- `obsidian-agent client`: a daemon that watches a local vault folder and syncs it with the server, with three-way merges and conflict copies.
- An Obsidian plugin that syncs a vault straight with the server, using the Rust core compiled to WebAssembly.
- Droplet provisioning, systemd units, a Caddyfile and a launchd plist for macOS clients.

[Unreleased]: https://github.com/sukovanej/obsidian-agent/compare/0.4.0...HEAD
[0.4.0]: https://github.com/sukovanej/obsidian-agent/compare/0.3.0...0.4.0
[0.3.0]: https://github.com/sukovanej/obsidian-agent/compare/0.2.0...0.3.0
[0.2.0]: https://github.com/sukovanej/obsidian-agent/compare/0.1.0...0.2.0
[0.1.0]: https://github.com/sukovanej/obsidian-agent/releases/tag/0.1.0
