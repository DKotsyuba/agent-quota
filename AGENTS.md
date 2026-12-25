# agent-quota — agent instructions

`rust-minijinja-v1` response profile. Read [docs/MCP_RESPONSE_STANDARD.md](docs/MCP_RESPONSE_STANDARD.md) before adding or modifying MCP tools; [docs/architecture.md](docs/architecture.md) is the behavior truth source and [docs/api.md](docs/api.md) is the local wire contract.

## Repository map

### Crates and dependencies

- **Root crate `agent-quota`** (`Cargo.toml`, binary-only, `autotests = false`, `publish = false`): resident quota daemon, local Unix socket API v1, SQLite persistence, CLI, Agent Bridge Pull producer, stdio MCP frontend (`rmcp`), and single-binary delivery commands.
- **`xtask/`** (`xtask/Cargo.toml`): Rust-only repository automation (`check`, `standard check`, `contract check|update`, `add-tool`, `notices [--check]`, `test <suite>`, `package [verify]`, `release prepare|publish|wait`, `template diff|upgrade`).
- **Pinned shared crates** (`DKotsyuba/agent-mcp-libs`, pinned by commit `rev`, never tag): `agent-mcp-delivery`, `agent-mcp-presentation`, `agent-mcp-xtask`, `agent-mcp-fs`.

### Source entry points (`src/`)

- `src/main.rs` — CLI (`clap`), `CURRENT_STATE_SCHEMA` (must stay in lockstep with store layout; read by `xtask`), stdio MCP server (`Handler` + 30 s service version-skew check), `hook bridge-pull`, retired `hook context` stub, `doctor`, `contract`, `self-install`, `releases use`.
- `src/tools/mod.rs` — authoritative Rust MCP tool registry (`get_status`, `get_quota`, `get_capacity`), embedded MiniJinja templates, readiness list, and `xtask` insertion markers. `schemas/tools.json` is an exported snapshot, not a second source.
- `src/service.rs`, `src/ipc.rs` — resident polling engine, Unix socket peer-UID authentication, and protocol v1 request/response dispatch.
- `src/store.rs`, `src/store/{priority,failure,redeem,plan}.rs` — SQLite schema and transactions for observations, sparse current-cycle history, exhaustion latches, credits, hysteresis anchors, owner priority, plan prices, probe failures, and redemptions.
- `src/config.rs`, `src/credentials.rs`, `src/collector.rs`, `src/delegated.rs`, `src/backoff.rs`, `src/process.rs` — strict TOML parsing, read-only credential store resolution, collector execution, external `probe`/`ingest`, failure backoff, and process-identity checks.
- `src/forecast.rs`, `src/advice.rs`, `src/capacity.rs`, `src/pace.rs`, `src/pace_view.rs`, `src/display.rs`, `src/hook.rs`, `src/response.rs` — cycle/recent burn rates, legacy capacity ranking, pace policy v1, hook digest/formatting and Bridge Pull producer, and bounded MiniJinja rendering.
- `src/priority.rs`, `src/plan.rs`, `src/redeem.rs`, `src/refresh.rs`, `src/refresh/{profile,ledger}.rs` — owner priority rules, subscription plan prices, reset-credit redemption, and opt-in native-Linux Claude OAuth renewal.
- `src/assets.rs` — compile-time embedding, export, and verification of `scripts/collectors/` and `scripts/systemd/`.

### Scripts, schemas, tests, and skill

- `install.sh` — checksum-verified bootstrap installer for `single-binary-v1` releases (Linux x86-64 / macOS arm64; invokes `self-install`).
- `scripts/collectors/*.{sh,jq}` — embedded provider quota and reset-credit redemption scripts (Codex, Claude, GLM, OpenCode Go).
- `scripts/systemd/*` — embedded optional Linux systemd units, tmpfiles rule, and two-UID owner collection/redemption launcher (`scripts/systemd/tests/` contains launcher tests).
- `scripts/wait-release.sh` — thin wrapper invoking `cargo xtask release wait`.
- `schemas/{tools,reset-credits,redeem}.json`, `examples/config.toml`, `skills/agent-quota/SKILL.md`.
- `tests/it/main.rs` — single integration-test binary importing `assets`, `collectors`, `delivery`, `install`, `owner_launcher`, `protocol`, `redeem`, and `service` (plus fixtures in `tests/fixtures/`). **Add every new `tests/*.rs` as a module of `tests/it/main.rs`.**

## Family manifest and managed files

This repository uses root `family.toml` (there is no `.family/family.toml`) together with `.family/`:

- **`family.toml`**: declares product identity (`agent-quota`), repository, env prefix (`AGENT_QUOTA_`), family standard (`1.0.0-rc.2`), response profile (`rust-minijinja-v1`), process/state/transport profiles (`resident`, `local`, `stdio`), supported MCP protocol revisions, candidate/qualified targets and hosts, and release gates (`qualification`, `release.enabled`). `src/main.rs` embeds `family.toml` at compile time for `doctor` and `get_status`; `xtask` validates standard compliance and release gating against it.
- **`.family/origin.json` and `.family/baseline/`**: record the template provenance revision and pristine baseline copies of template-managed files (`.cargo/config.toml`, `deny.toml`, `.config/nextest.toml`, `.github/*`, `install.sh`, `rust-toolchain.toml`, `xtask/*`, etc.) so `cargo xtask template diff` and `template upgrade --dry-run` can compute three-way upgrade plans offline without a live template repository.

Leave `family.toml` qualification/release gates and `.family/` managed files untouched unless performing an explicit reviewed qualification or template-upgrade change.

## Workflows and checks

### Inner edit loop

```bash
cargo fetch --locked
cargo fmt --all --check
cargo check --frozen -p agent-quota --all-targets --all-features
cargo nextest run --frozen -p agent-quota --all-features -E 'test(/^protocol::/)'
```

### Full gate and focused tasks

- `cargo xtask check` — full non-mutating gate (requires `cargo-nextest`; set `XTASK_TEST_TMPFS=0` to keep test temporaries off tmpfs). Runs `standard check`, `notices --check`, `cargo fmt --all --check`, `clippy -D warnings`, `nextest`, `rustdoc -D warnings`, and `contract check`.
- `cargo xtask test protocol` / `presentation` / `delivery` — focused regression suites.
- `cargo xtask standard check` — structural Rust family invariant checks (also verifies `AGENTS.md`, `SECURITY.md`, `CHANGELOG.md`, `LICENSE`, `THIRD_PARTY_NOTICES`, `schemas/tools.json`, `docs/MCP_RESPONSE_STANDARD.md`, and `tests/it/main.rs` coverage). It also runs `xtask/check-bridge-only.sh`, which refuses tracked code that writes text into an agent session without Agent Bridge; reviewed exceptions live in `bridge-only.allow`.
- `cargo xtask notices` / `cargo xtask notices --check` — regenerate or verify `THIRD_PARTY_NOTICES` from the locked dependency set.
- `cargo xtask add-tool NAME --effect read|write|external-write --response entity|page|ack [--idempotent]` — add a typed, release-blocking tool skeleton and fixture.
- `cargo xtask contract check` / `cargo xtask contract update` — check or explicitly update the exported `schemas/tools.json` discovery snapshot.
- `cargo deny --locked --workspace check` — supply-chain, advisory, and license audit (uses `deny.toml`; requires RustSec advisory DB).

## Invariants and rules

- **Toolchain and lints**: Rust 2024, resolver 3, pinned toolchain (`rust-toolchain.toml` = `1.101.0`, matching `workspace.package.rust-version`), committed `Cargo.lock`, `publish = false`, shared workspace lints (`unsafe_op_in_unsafe_fn`, `undocumented_unsafe_blocks`, `dbg_macro`, `unwrap_used`, `expect_used`, `print_stdout`, `todo`, `unimplemented` denied; `missing_docs` warned).
- **Rust-only automation**: no Python, Node, or Ruby scripting dependencies in `src/`, `xtask/`, or `crates/`. No daemon or database without a product requirement.
- **MCP presentation**: normal MCP text uses strict embedded MiniJinja over small typed views; never dump raw JSON. Preserve execution outcome, exact identifiers, pagination, and recovery even when rendering fails. `mcp` stdout is protocol-only.
- **Tool readiness**: definitions live in `src/tools/mod.rs`; `schemas/tools.json` is an exported snapshot updated explicitly via `cargo xtask contract update`. Generated stubs stay unimplemented (`IMPLEMENTED = false`) and release-blocking until behavior and tests are reviewed. Changes to embedded templates or assets require the same checks as code.
- **Secrets and boundaries**: secrets never enter TOML configs, tool arguments, MCP responses, snapshots, or diagnostics. Keep `agent-quota` in its quota-observation and policy domain; do not start agents or silently modify host configuration.

## Delivery, releases, and updates

- Current profile: `resident + local state + single-binary-v1`. Collector and Linux launcher files are embedded in the binary and exported only on explicit request (`export-assets` / `verify-assets`).
- Package locally only after committing source (`cargo xtask package`; verify with `cargo xtask package verify <dir>`).
- `cargo xtask release prepare VERSION [--apply]` defaults to dry-run preview and never commits, tags, or pushes.
- `cargo xtask release publish` checks `family.toml` qualification, tag/source/CI run identity, `THIRD_PARTY_NOTICES`, `cargo-deny`, zero incomplete tool stubs, and acceptance tests against the exact shipped payload bytes.
- Never flip `family.toml` qualification to make a pipeline green. No pruning, service restart, or host registration is implicit.
- Template updates (`cargo xtask template diff --from <dir>`, `template upgrade --dry-run --from <dir>`) are read-only three-way plans; resolve conflicts through normal Git review.
- Do not claim native or host tests passed without evidence from those runs.

## Runbooks and references

- [docs/index.md](docs/index.md) — full documentation map
- [docs/architecture.md](docs/architecture.md) — system architecture and behavior truth source
- [docs/api.md](docs/api.md) — Unix socket protocol v1, pace reads, priority, plan prices, redemption, and external probes
- [docs/configuration.md](docs/configuration.md) — TOML schema, credential references, weights, and Claude OAuth renewal
- [docs/cli-and-hooks.md](docs/cli-and-hooks.md) — CLI subcommands, MCP tool behavior, and host hook configuration
- [docs/setup-and-delivery.md](docs/setup-and-delivery.md) — Linux/macOS support matrix, installation, packaging, and delivery recovery runbook
- [docs/linux-owner-collection.md](docs/linux-owner-collection.md) — optional two-UID Linux systemd collection, redemption, and startup migration runbook
- [docs/quota-integration.md](docs/quota-integration.md) — Agent Run integration boundary
- [docs/MCP_RESPONSE_STANDARD.md](docs/MCP_RESPONSE_STANDARD.md) and [docs/FAMILY_CONTRACT.md](docs/FAMILY_CONTRACT.md) — family contracts
- [SECURITY.md](SECURITY.md) — security boundary and trust model
