# Agent Quota Documentation

This index maps the documentation for Agent Quota (release `0.5.4`). Start with [README.md](../README.md) for a quick overview, or jump directly to the guide that matches your role.

## Getting started and operations

- [Setup, platform support, and delivery](setup-and-delivery.md) — Linux vs. macOS qualification and limits, installing release `0.5.4`, exporting/verifying embedded assets, local packaging, CI/release workflow, third-party notices, `.family/` and `family.toml`, and existing-installation recovery.
- [Configuration](configuration.md) — TOML source declarations, credential references, capacity ranking weights, `observe_only` accounts, `owner_reserve`, account `title` and `login_hint`, `[priority] writer_uids`, `[sources.redeem]`, OpenCode Go, and opt-in Linux Claude OAuth renewal.
- [CLI, MCP tools, and host hooks](cli-and-hooks.md) — full CLI subcommand reference with examples, stdio MCP tools (`get_status`, `get_capacity`, `get_quota`), version-skew behavior, and the Agent Bridge Pull v1 producer for `UserPromptSubmit` + `SessionStart` events.
- [Linux credential-owner collection](linux-owner-collection.md) — optional root-managed two-UID systemd timers, reset-credit redemption units, and resident service startup migration runbook.

## Architecture and contracts

- [Architecture](architecture.md) — resident service internals, collector boundaries, SQLite storage, forecasts and pace policy, socket UID authentication, and MCP frontend lifecycle.
- [Local API](api.md) — Unix socket protocol v1 wire contract (`status`, `scope_options`, `snapshot`, `capacity`, `pace_snapshot`, `pace_capacity`, `priority_*`, `plan_*`, `label_*`, `redeem_*`, `ingest`), account identity, probe failures, and external probes.
- [Agent Run integration](quota-integration.md) — product boundary between Agent Quota and Agent Run, admission and unknown-fallback semantics, exhaustion latches, and unimplemented Bridge warnings.
- [Security boundary](../SECURITY.md) — trust boundaries, credential isolation, and redemption authorization.

## Contributor and family standards

- [Agent instructions](../AGENTS.md) — repository entry points, checks, invariants, and delivery rules.
- [MCP response and MiniJinja standard](MCP_RESPONSE_STANDARD.md) — normative `rust-minijinja-v1` response profile.
- [Read-only observation](READ_ONLY_OBSERVATION.md) — optional companion guidance for programmatic/desktop readers.
- [Family contract summary](FAMILY_CONTRACT.md) — Agent MCP Family Standard `1.0.0-rc.2` summary.

## Supporting files

- [Example configuration](../examples/config.toml) — annotated starting TOML with placeholder paths and model IDs.
- [Agent skill](../skills/agent-quota/SKILL.md) — concise skill description for coding agents deciding when to consult Agent Quota.
- [Changelog](../CHANGELOG.md) — release history through `0.5.4`.
- [Machine schemas](../schemas/tools.json) — exported MCP tool catalog (`schemas/tools.json`), [`reset-credits.json`](../schemas/reset-credits.json), and [`redeem.json`](../schemas/redeem.json).
