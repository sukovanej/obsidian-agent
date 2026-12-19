# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- The MCP server's `serverInfo` now has a title ("Obsidian Agent"), a description and the repository URL, alongside the name and version.

### Changed

- The plugin tests moved from `plugin/test/` to `plugin/tests/`, matching the Rust crates. `mise run lint:no-inline-tests` now also fails on a test in `plugin/src/`.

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

[Unreleased]: https://github.com/sukovanej/obsidian-agent/compare/0.2.0...HEAD
[0.2.0]: https://github.com/sukovanej/obsidian-agent/compare/0.1.0...0.2.0
[0.1.0]: https://github.com/sukovanej/obsidian-agent/releases/tag/0.1.0
