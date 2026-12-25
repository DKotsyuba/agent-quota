# Changelog

## Unreleased

### Changed

- Rust 1.101.0 builds and checks the project. New dependency releases are resolved only
  after they are a week old. Unused dependencies fail the lint check. Release
  binaries no longer contain build machine paths.

## 0.5.10

### Added

- Model rules: `priority_set` and `priority_clear` accept an optional `model`
  (CLI `--model`) to exclude a single model for a day or forever. `priority_list`
  gains `model_rules` and each provider's `models`; a model that is not
  configured answers `unknown_model`.
- Display names: `label_list`, `label_set`, `label_clear` and `label_audit`
  (CLI `agent-quota label`). Each account of `snapshot` and `pace_snapshot` gains
  `label`, a string or null.

### Changed

- The database is migrated on open: new tables for model rules and labels and a
  nullable `model` column in the priority audit. The schema version is unchanged;
  an older binary ignores model rules and labels, so model exclusions stop
  applying after a downgrade.
- `cargo xtask standard check` now runs `xtask/check-bridge-only.sh`, which
  refuses tracked code that writes text into an agent session without Agent
  Bridge.

## 0.5.9

### Removed

- `agent-quota hook context` no longer prints a capacity block into a chat or
  maintains its private session ledger under
  `${XDG_STATE_HOME:-$HOME/.local/state}/agent-quota/hook`. Agent Bridge delivers
  prompt context only through `agent-quota hook bridge-pull`; there is no direct
  fallback. Existing ledger files on disk are left untouched.

### Changed

- `agent-quota hook context` remains as a retired compatibility command for hook
  files installed before an upgrade. It accepts the old `--host`, `--socket`,
  `--server-uid` and `--max-chars` options, prints exactly `{}`, exits `0`, and
  reads or writes nothing.

## 0.5.8

### Added

- `agent-quota hook bridge-pull` also answers `SessionStart` for a root actor
  when native `source` is `compact`, `clear` or `resume`, using the same
  change-only cookie and outage/recovery rules as `UserPromptSubmit`.
  `startup`, missing and unknown sources return `empty` (`startup`) without a
  service read. The producer remains stateless and accepts no new dependency.

## 0.5.7

### Added

- Opt-in `agent-quota hook bridge-pull` answers one Bridge Pull v1
  (`bridge.pull.v1`) `UserPromptSubmit` request over stdin/stdout for Agent
  Bridge to deliver. It is stateless, uses isolated cookies, keeps change-only
  and outage/recovery behavior, enforces the existing renderer cap and the
  request's UTF-8 `max_bytes` budget, and never prints a native context envelope
  or touches the legacy hook ledger. Legacy `hook context` hooks remain until
  cutover; no rollout or automatic push notifications are added.

## 0.5.6

### Fixed

- After a Claude usage HTTP 429, the Linux owner launcher skips scheduled
  probes for that provider and account for about 15 minutes, then 30 minutes
  on a repeat 429, up to 60 minutes. The five-minute timer and other accounts
  keep their existing schedules.

## 0.5.5

### Fixed

- Claude OAuth renewal no longer refuses Claude Code releases after 2.1.322.
  Instead of an exact version pin, Quota accepts an official version line of at
  least 2.1.322, including later major versions. Its bounded, isolated `--help`
  probe must list each of the ten options used by the renewal turn as an option
  entry under its exact name. Both probes run before the allowance is charged.
  A refused CLI still reports `credential_refresh_unsupported_host` and starts no
  turn. Older and malformed versions are refused, as are help texts with missing
  or similar-looking options or options named only in descriptions.

## 0.5.4

### Fixed

- Report fixed diagnostic codes for Claude usage fetch failures through the
  existing owner collector and service status. The codes distinguish rejected
  authorization, rate limiting, other HTTP errors, transport failures, and
  rejected response formats without exposing response content.
- Deploy the binary, exported Claude usage collector, and exported owner
  launcher together to enable the diagnostic codes on existing Linux timers.

## 0.5.3

### Changed

- Reuse the validated collection plan while the exact configuration bytes remain
  unchanged. Reload a changed revision once, preserve the last valid settings on
  failure, and retain the configuration fences for delegated observations.
- Validate Quota IPC requests through one field-checking path. Supported methods,
  request fields, error codes, and snapshot schemas are unchanged.
- `cargo xtask` takes workspace discovery, helper commands, managed-tree checks, test scratch
  and release text helpers from the shared library `agent-mcp-xtask` (github.com/DKotsyuba/agent-mcp-libs,
  pinned by commit). Commands, their output and error messages are unchanged. Differences from
  the previous private helpers: non-`gh` helpers (including the `cargo` acceptance runs of
  `release publish`) now also drop the Actions token and command-file variables; a helper that
  cannot be waited on is reaped; the stale test-scratch sweep removes only
  `xtask-<pid>-<pidns>-<16 hex>` directories of exited processes and leaves older or
  oddly named entries alone; and the doctest gate reads Cargo's per-target `doctest` flag
  instead of looking for a library target (same result for this binary-only workspace).
- The service takes the effective-UID lookup, the bounded ledger read and the exclusive
  rename from the shared library `agent-mcp-fs` (same source, pinned by commit). Socket and
  ledger publication open both parent directories once and rename relative to them, so each
  parent must be readable by the service and an ancestor renamed during publication can no
  longer redirect the rename. Every publication failure, an occupied destination and an
  unsupported host included, keeps the fixed `socket_publish_failed` code, and the ledger read
  keeps its own oversize diagnostic. The socket-directory and ledger-directory checks stay
  local: the shared policy also refuses a symlink in any ancestor, which would reject homes
  and socket directories under trusted aliases such as macOS `/var` or `/tmp`.

## 0.5.2

### Added

- Logged-out detection. The probe tells an ended Claude login apart from other credential
  problems and fails with the new fixed code `credential_logged_out` when the credential
  file records `loginEnded`, holds neither an access nor a refresh token, or has an expired
  refresh token and an access token that cannot be used. The code is allowlisted in the
  owner-collect launcher and never carries a field of the file. Before 0.5.2 this case was
  `credential_unavailable`, indistinguishable from a missing or unreadable store.
- Probe failures reach the service. The launcher now reports the allowlisted code of a
  failed probe through the new owner-only `agent-quota ingest-failure` command (the existing
  `ingest` method with a `failure` report; it carries no observation and is best effort, so
  an older service or a refused report never changes the probe's own outcome). The service
  keeps the last failure per account and source (`code`, `since`, `updated_at`) in an
  additive table, restarts `since` only when the code changes, and deletes the row when a
  collection succeeds. A change advances the capacity revision. In-process collection
  records and clears failures the same way.
- `status` (and `agent-quota service-status`) lists `probe_failures`; every account of
  `snapshot` and `pace_snapshot` carries an optional `probe_failures` array, and each
  provider of `pace_capacity` an optional `probe_failures` array with `code`, `since`,
  `login_hint` and the owner-set `account_title`. All fields are additive and omitted when
  nothing failed, so existing clients keep working. The legacy `capacity` read is unchanged.
- The `UserPromptSubmit` hook says why a provider has no usable data, for example
  `claude · LOGGED OUT since 07:46 — run /login for account Claude Max (work)`, instead of
  `unknown 5h (stale: 1h old)`. A provider that still has fresh data keeps its line and
  gets the failure appended; other codes read `probe failing since 07:46: <code>`.
- New optional source key `login_hint` (at most 128 bytes, printable) replaces the default
  `log in again` in that line, for example `login_hint = "run /login"`.

### Upgrade

- The launcher script changed: run `agent-quota export-assets` and install the new
  `agent-quota-owner-collect.sh` together with the new binary, or failures stay unreported.
  Without it the service and hook work as before.

## 0.5.1

### Added

- Account identity: every account of `snapshot` and `pace_snapshot` can carry an
  optional, non-secret `identity` object (`title`, `email`, `organization`, `plan`,
  `source`; each optional, omitted when unknown) so a dashboard can name the concrete
  subscription instead of a generic label. Version-1 collector output accepts an
  optional `identity` (null or empty clears; absent keeps the last observation), stored
  per account in an additive table. The Claude collector reads the e-mail, organization,
  subscription type and rate-limit tier from the login directory (Quota passes the
  nonsecret path as `auth.directory`); Codex takes the plan from the rate-limit response
  and the e-mail, plan and default organization from the `auth.json` ID token claims; GLM
  reports its `level`. OpenCode Go reports none. A new optional `title` on a source is
  published as `identity.title`. Tokens, keys and provider ids never enter it, and agent
  reads, the hook and the MCP tools do not carry it. See
  [Account identity](docs/api.md#account-identity).

### Changed

- Quota history keeps sparse evidence for each active reset cycle alongside
  the global recent buffer. Risk and pace projections use the cycle-to-date
  burn rate so a brief burst does not dominate a weekly forecast. Dashboard
  reads expose the recent and cycle rates, their spans and the rate basis.

- MCP text presentation now comes from the shared library `agent-mcp-presentation`
  (github.com/DKotsyuba/agent-mcp-libs, pinned by commit) instead of the private
  copy `crates/mcp-presentation`; rendered output is unchanged.
- Delivery (package, verify, install, rollback) now comes from the shared library
  `agent-mcp-delivery` (same source, pinned by commit) instead of the private copy
  `crates/family-delivery`; delivery checks are consumer-owned in `tests/delivery.rs` and
  existing installations keep upgrading and rolling back, with stricter refusal of layout
  drift (see README "Existing installation: preflight and recovery").

## 0.5.0

### Added

- Owner subscription plan prices per account: protocol-v1 methods `plan_list`,
  `plan_set`, `plan_clear` and paginated `plan_audit`, plus
  `agent-quota plan list|set|clear|audit`. A plan is a price in US dollars
  (above 0, at most 10 000, two decimals), a `period` (only `month` exists; the
  field allows a later `year`) and an optional note. It is informational: the
  account's `plan` (`price_usd`, `period`, `set_at`, `revision`) is added to
  `snapshot` and `pace_snapshot`, observe-only accounts included, and to
  nothing an agent reads (`capacity`, `pace_capacity`, the hook). Writers are the
  same `[priority] writer_uids` list, which now governs all owner settings.
  Writes use compare-and-set on `plan_revision`, an idempotent `request_id` and
  an append-only audit, like priority. An unconfigured account answers
  `unknown_account`. Pace schema 1 and policy 1 are unchanged.

## 0.4.9

### Added

- Per-source `observe_only = true` (default `false`) for a subscription the
  owner wants to watch without offering it to agents. It is collected and
  published like any source, with `observe_only: true` on the account in
  `snapshot` and `pace_snapshot` (omitted otherwise), and is absent from
  `capacity`, `pace_capacity` and the hook. It is not a priority target
  (`unknown_provider` from `priority_set`, omitted by `priority_list`) and
  gets no owner reserve. With a provider name shared with normal sources,
  only the normal accounts decide that provider's order.

## 0.4.8

### Changed

- Only weekly and longer windows can burn. A window shorter than 7 days, such
  as `five_hour` or a Codex `min<N>` window below 10080 minutes, is never
  `burn`: burning it every cycle would exhaust the weekly allowance. Its surplus
  stays `steady` (`on_pace`) and a stored `burn` anchor no longer holds on it.
  `exhausted`, `unknown` and `conserve` are unchanged for short windows.
- Burn comes from the longest governing window: a 7d window with a large
  surplus binds as `burn` when no monthly window governs, and a monthly window
  close to its reset with a large surplus is `burn` above a steady week. The
  0.4.7 rule is unchanged: a burn binds only when every longer governing window
  burns, and equal periods never block each other.
- Priority always comes from the larger window: when no burn may bind, the
  longest steady window binds, where 0.4.7 took the steady window with the
  earliest reset. The week decides a steady 5h and 7d binding, and an
  `until_reset` priority rule set on it lasts to the weekly reset, not to the
  5h one. A window with an unknown period counts as the longest; the earliest
  reset and the exact window key only break ties between equal periods.
- `suppressed_burn_window` now names only a weekly burn held by a longer steady
  window, typically a monthly one; it is null for bindings governed by short and
  weekly windows alone. Pace schema 1 and policy 1 are unchanged.

## 0.4.7

### Changed

- A shorter window may burn only if every longer window burns. A `burn` window
  binds only when each governing window with a strictly longer period is also
  `burn`; equal periods never block each other and an unknown period counts as
  longer. Otherwise the steady window with the earliest reset binds with its
  own state and score, so a full 5h window no longer outranks a steady week.
  Exhausted, unknown and conserve still bind first, and the highest burn score
  binds when every longer window burns. Hysteresis, exclusions and owner
  priority are unchanged; a factor now multiplies the steady score 1.0.
- `pace_snapshot` bindings add the optional `suppressed_burn_window`: the exact
  window reference of the burn window with the highest score that a steady
  binding window holds, or null. It is informational. Pace schema 1 and policy
  1 are unchanged, so existing Run and Hub readers keep working.
- A priority rule with `until_reset` set while a shorter window's burn is held
  lasts until the binding (longer) window's reset.

## 0.4.6

### Added

- Owner priority per provider: protocol-v1 methods `priority_list`,
  `priority_set`, `priority_clear` and paginated `priority_audit`, plus
  `agent-quota priority list|set|clear|audit`. A rule is a factor in 0.5–3.0 or
  an exclusion, with `until_reset` (the captured binding-window reset), `day` or
  `forever` expiry and an optional reason. Writes need a peer UID in the new
  `[priority] writer_uids` (default none). They use compare-and-set on
  `priority_revision` and an idempotent `request_id`, and append an audit entry
  in the same transaction. Rules live in additive tables of the existing
  database (schema version unchanged).
- Pace reads apply active rules at evaluation time: `effective_multiplier`,
  `effective_score = base_score × multiplier`, `blocked`/`owner_excluded` for
  an exclusion, `priority_expires_at`, `priority_revision`, and `reevaluate_at`
  bounded by the next expiry. The hook re-emits on a change or expiry and marks
  `×N owner` or `excluded by owner`. Pace schema 1 and policy 1 are unchanged.
  The legacy `capacity` order and its configured multipliers are unaffected.

## 0.4.5

- The Claude owner reserve is opt-in per source (`owner_reserve = true`), off by default: agents use a separate subscription from the owner.
- Model-scoped windows are capped by the shared window when memberships use native model ids (live Claude naming).

## 0.4.4

- Recognize idle quota windows, pace Claude shared weekly quota above the owner reserve, and cap model windows by their shared allowance.
- Pace policy stays 1: the new window fields (`effective_remaining_percent`, `reserve_adjusted`, `capped_by`) are additive, so existing Run and Hub readers keep working.

## 0.4.3

### Fixed

- The owner reserve applies only to the Claude provider; GLM and OpenCode Go sources (also run through Claude Code with Anthropic-style auth) were wrongly held by it.

## 0.4.2

### Added

- Opt-in `pace_snapshot` and `pace_capacity` reads (schema 1, pace policy 1) and
  `limits --pace` / `capacity --pace`. Each physical window publishes its time
  share, even-use balance, pace ratio, surplus, signed projected leftover and a
  `burn`, `steady`, `conserve`, `exhausted` or `unknown` state with a stable
  reason. Bindings aggregate all governing windows, Claude subscriptions apply
  the 10% weekly owner reserve, and the account-free order ranks by a rounded
  quota-only effective score.
- Store per-window pace hysteresis anchors at ingest in an additive table; reads
  never write them.

### Changed

- The `UserPromptSubmit` hook now reads `pace_capacity` and prints the provider
  order by pace with state, binding window, UTC reset, approximate time left and
  Claude reserve headroom. An older service yields a labeled legacy block; an
  unusable pace result yields a bounded notice. Credit badges are no longer
  shown in the hook because credits do not affect the pace order.

## 0.4.1

### Changed

- Paid credit balances are shown rounded to two decimals without a currency sign;
  credits are not dollars.

## 0.4.0

### Added

- Expose the optional Codex paid credit balance per account in socket snapshots
  and CLI JSON, preserving its exact decimal representation and unknown state.

### Changed

- Report one changed-only quota outage line per previously updated hook session.
- Show account and model narrowing filters and candidate identifiers for oversized reads.
- Detect resident service version skew in MCP and doctor. MCP invalidates the tool
  catalog once and asks the host to reconnect.

- Rank provider capacity with usable banked resets and available Codex paid
  credits, while preserving the plan's status and window priority in the local API.
- Show all model windows, UTC resets, rounded percentages, stale evidence and
  risk reasons in quota text. Show the paid Codex balance in `get_quota`.
- Inject quota context on the first prompt and significant changes per host
  session. The `SessionStart` hook refreshes context after compact, clear or resume.

### Security

- Provide a resident Linux unit and tmpfiles rule with no privileged startup
  command beneath a service-writable directory. See the installed-host migration
  in the Linux owner collection guide.

## 0.3.0

Dated 2026-11-24.

### Added

- Owner-requested redemption of one banked reset credit for Claude, Codex and GLM. New socket methods `redeem_reset_credit` and `redeem_status` are idempotent per client `request_id` and are open only to UIDs named by the new `serve --allow-redeem-uid` flag (default none). `agent-quota redeem` is their CLI client. They are not MCP tools.
  The service stays credential-free: it records the request and writes a trigger file under its home. The new root-managed `agent-quota-owner-redeem@.path` and `.service` units run the launcher's new `redeem` mode, which executes the new `[sources.redeem]` script (`claude-redeem.sh`, `codex-redeem.sh`, `glm-redeem.sh`) as the credential owner and then collects again. An ambiguous provider outcome is stored as `unknown` and never retried. The service OS identity is trusted to spend credits of accounts that have `[sources.redeem]`; the credential owner executes at most one redemption per account in 120 seconds.
  Upgrading needs no change for existing deployments; redemption stays off until the flag, the source table and the units are added. See `docs/linux-owner-collection.md`.

## 0.2.4

Dated 2026-11-24.

### Fixed

- Claude OAuth renewal accepts Team subscription logins as well as Pro and Max; Enterprise logins remain refused. A Team login previously failed with `credential_refresh_unsupported_host` once its access token expired, leaving Claude quota unknown.
- Codex reset credits of kind `codexRateLimits` (full reset of the 5-hour and weekly windows) report scope `all` instead of `unknown`.

## 0.2.3

Dated 2026-11-24.

### Added

- Collect banked reset credits for Claude, Codex and GLM. Account results in CLI `limits`, IPC snapshots and MCP `get_quota` expose the latest observed inventory and distinguish unknown availability from zero.
  Claude grants are requested with the Claude Code CLI client headers, because the usage service reports them only to that surface; an ineligible surface reads as unknown.

## 0.2.2

Dated 2026-11-23.

### Fixed

- Claude OAuth renewal accepts the pinned CLI's benign remote-settings cache with a boolean `channelsEnabled`. Unsafe or unrecognized caches still block renewal and identify the cache check in diagnostics.
  The final cache check leaves the same trusted-writer race as the previous absence check. Quota accepts updates by the login owner or root in that window. Other unprivileged UIDs have no write path.

## 0.2.1

Released 2026-11-19. Qualification in `family.toml` is unchanged from 0.1.1: Linux x86-64 on dobi, evidence from earlier candidates of the same source line, not the exact release bytes. Claude OAuth renewal is off by default and has not been exercised against a live login.

### Added

- On native Linux, `refresh_oauth = true` in `[sources.harness]` enables one isolated Claude Code 2.1.322 Haiku turn to renew an unmanaged personal Claude login within five minutes of expiry. Renewal requires a trusted store path and allows at most six turns per store in a trailing 24-hour window. Quota never writes tokens. Live OAuth renewal has not been exercised.

### Changed

- A Claude OAuth token past its recorded `expiresAt` is no longer sent to the provider; collection fails with `credential_expired`, `credential_refresh_failed` when an attempted renewal left it expired, or `credential_refresh_limited` when the renewal cap prevented an attempt.
- The owner-collection launcher appends an allowlisted probe failure code to its journal message (for example `probe failed: credential_expired`); other diagnostics stay private.

## 0.2.0

Released 2026-11-19. Qualification in `family.toml` is unchanged from 0.1.1: Linux x86-64 on dobi, evidence from earlier candidates of the same source line, not the exact release bytes. The capacity ranking has not been exercised against live Agent Run integration on dobi.

### Added

- Capacity ranking moved from agent-run: optional source `priority_multiplier` (account weight per provider binding; an account's weight on a model is the maximum of its bindings) and `[providers.<alias>]` tables with `priority_multiplier` and `ordered_accounts`. Omitted values are neutral, so existing configurations stay valid.
- `get_capacity` MCP tool, `agent-quota capacity` CLI and protocol-v1 socket method `capacity`: account-free ranked providers and models with status `available`, `limited` (known capacity, high risk on every known account), `unknown`, `priority_overflow` or `exhausted`, best priority, remaining percentage, limiting window, reset, risk, evidence freshness and per-window details. It has no account or pool identities. The capacity result has its own `schema_version` 1.
- `agent-quota hook context`: read-only, fail-soft `UserPromptSubmit` block with the provider capacity order, in the line format of agent-run's former block.

### Changed

- `get_status` describes the product name, version and release qualification instead of the template's "scaffold qualification status".

## 0.1.1

Released 2026-11-15. Qualification in `family.toml` is unchanged from 0.1.0: Linux x86-64 on dobi, evidence from earlier candidates of the same source line, not the exact release bytes. The OpenCode Go collector has not been exercised against a real OpenCode Go login.

### Added

- OpenCode Go collector (`collectors/opencode-go.sh` and `.jq`, embedded in the binary): reads the account-level usage endpoint with a bearer key and reports `five_hour`, `seven_day` and `monthly` windows for every configured model; unknown statuses are unknown, schema drift fails closed.

### Changed

- Stale test scratch cleanup accepts only canonical decimal PIDs and is skipped when the PID namespace is unknown.
- Gate test scratch directories are named with the PID namespace and a random suffix, and stale cleanup only removes directories of exited processes from the same namespace.
- The integration-test check ignores commented-out module lines and requires `autotests = false`.
- CI installs cargo-nextest into a runner-owned directory added to `PATH` (macOS runners lack `~/.cargo/bin`).
- `cargo xtask check` follows the Rust gate standard: tests run under cargo-nextest (required; CI installs 0.9.149 from a checksum-verified archive) with every failure reported, doctests via `cargo test --doc`, and test temporaries in a fresh tmpfs directory (`XTASK_TEST_TMPFS=0` opts out). Integration tests build into one `it` binary: every `tests/*.rs` must be a module of `tests/it/main.rs`. Release acceptance runs `--test it <suite>::` filters and refuses a filter that selects no tests. The dev profile keeps line-table debug info only (`--profile debugging` for full).

## 0.1.0

### Added

- Linux x86-64 (`x86_64-unknown-linux-gnu`) release qualified on dobi (Ubuntu 24.04.5 LTS x86-64):
  `family.toml` records `qualification = "verified"` and enables release publication. Evidence came from
  earlier candidates of the same source line, not the exact release bytes: a real Codex quota metadata
  read (candidate `3a704d5`), a real Claude quota metadata read (candidate binary SHA-256 `2d3c142b`) and
  a privileged two-UID PAM/systemd launcher qualification of that candidate (run `9e478e83da01`).
  No model turn was started; real GLM logins and macOS are untested and unclaimed.
- Reproducible `THIRD_PARTY_NOTICES` (`cargo xtask notices [--check]`) from the locked dependency set; the full gate fails on drift.
- Release publication uploads and checksums `LICENSE` and `THIRD_PARTY_NOTICES` beside the binary; the strict two-file bundle is unchanged.
- Linux CI package job also runs on manual dispatch and archives a verified candidate artifact.
- Single-binary embedded collector and Linux launcher assets, with explicit
  no-overwrite export and verification against the running executable.
- Resident quota service with local SQLite history, transferred collector,
  exhaustion-latch, forecast, risk, and advisory behavior from agent-run.
- Versioned local socket API, `limits` and `service-status` CLI commands, and
  the read-only `get_quota` MCP tool. Agent-run integration is in progress and
  has not been deployed.
- Credential-owner external probe and owner-only ingest for separately managed
  OS identities; automatic Bridge notifications remain deferred.
- Optional, uninstalled Linux owner-UID probe and ingest launcher with a shared
  lock and explicit continuation after uncertain outcomes.
- Initial agent-quota working set: the read-only `get_status` identity tool and
  the local development gate.

### Changed

- Update `rmcp` to 3.9.0 and `rusqlite` to 0.41.1 (RUSTSEC-2026-0457, -0459, -0461, -0462); EOF before a
  stateless client's first request is a clean stdio close.
- Prepare the installer, CI and release workflow for Linux x86-64 on Ubuntu 24.04.
- Audit dependencies of every workspace member before release.
- Run release checks and payload construction in parallel while keeping publication gated on both.
- Seed separate check/package dependency caches from main; document focused checks for local iteration.
- Reuse Cargo dependency builds and versioned cargo-deny tooling in CI and release jobs.
- Run Clippy/tests once for featureless workspaces; retain both default and all-features configurations when workspace features exist.

### Fixed

- Modern MCP 2026-07-28 tools/list includes a 60000 ms private cache lifetime; legacy catalog responses stay unchanged.
- Raw stdio regression tests cover modern/legacy tools/list and modern server/discover; supported protocol revisions are explicit.
