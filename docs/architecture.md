# Architecture

The resident service owns a private SQLite database, collection schedule,
collector failure backoff, and quota calculations. The CLI and stdio MCP
frontend use the read methods of a versioned Unix socket API; a read never starts a
collector or a model. The database holds account-bound physical windows,
per-window model membership, history, durable exhaustion latches, pace
hysteresis anchors, non-secret account identity, latest probe failures, owner
priority rules, informational plan prices and display names, and the latest banked reset and paid
credit balance observations per account.

Configured external collectors receive a private version-1 JSON context on
stdin. Their bounded output is validated before one SQLite transaction updates
facts and revision. When the context contains a direct token, JSON keys and
strings are checked for that exact token. A native-login directory does not
supply a token to that check, which also cannot detect encoded or partial leaks;
configured collector code must therefore be trusted. A failed round
preserves earlier observations and their original times. The supplied Codex,
Claude, GLM and OpenCode Go collectors are external processes. Their source files under
`scripts/collectors/` are embedded in the binary and may be exported explicitly.
A Claude source may opt in to OAuth renewal: before a due collection of a token
near expiry on native Linux, Quota checks the trusted store path and unmanaged OAuth profile.
It also checks CLI compatibility: an official Claude Code version of at least
2.1.322, including later major versions, with `--help` listing every option the turn uses. Only then does it start
one isolated print-mode turn. The bounded probes run before the allowance is charged. The remote-settings cache may contain
an optional boolean `channelsEnabled` and must pass the policy file safety checks.
Claude Code renews its own store.
A directory-anchored lock and synced ledger cap attempts at six per store in a
trailing day and fence retries after unconfirmed cleanup. Quota checks the new
expiry against the current clock before collecting and never writes tokens.
Collectors normally execute as the service's OS user. An external probe and
owner-only ingest path can be launched separately under the credential owner.
An optional root-managed Linux launcher normally serializes those invocations;
automatic continuation follows uncertain outcomes.
The launcher backs off scheduled Claude usage probes after HTTP 429 using
private cooldown state for each provider and account. The timer keeps its
normal cadence and skips that probe until it is due again. See
[Linux credential-owner collection](linux-owner-collection.md).
Synthetic tests exercise the actual launcher with distinct UIDs in a
network-isolated container. Qualification of the host PAM and systemd lifecycle
is recorded per release in `family.toml` and the changelog (see
[platform support and limits](setup-and-delivery.md#platform-support-and-limits));
other hosts and macOS remain unqualified.

An owner may redeem one banked reset credit through a separately authorized
socket method (`--allow-redeem-uid`, default none). The service only records
the idempotent request in its database and writes a trigger file in its private
home. A root-managed launcher takes the request once, lets the credential owner
run the configured redemption script, reports the outcome and collects again.
The service still reads no credential and makes no provider call; an ambiguous
outcome is stored as `unknown` and never retried. The service identity is
trusted to spend credits; the credential owner only limits the rate. Redemption is not an MCP tool.
See the [redemption API](api.md#reset-credit-redemption).

Forecasts use the observed cycle-to-date burn rate for risk, ranking and pace
projections. Long windows also publish a separate recent rate for diagnostics.
Storage keeps sparse current-cycle evidence per physical window alongside its
global recent buffer.
Unknown, expired, failed, and exhausted observations remain distinguishable.
The account-free capacity order uses Agent Run's window score and tie rules,
with a credit adjustment for usable reset and paid capacity. A scored model
row publishes its native lane and window details from the account and lane
that supplied its best plan priority. See the [capacity API](api.md#capacity-order).
The versioned [pace reads](api.md#pace-reads) add a quota-only order by even-use
balance per physical window, with burn/steady/conserve states, an opt-in Claude
weekly owner reserve, runtime [owner priority](api.md#owner-priority) rules, and
hysteresis anchors that only ingest writes. `observe_only` sources are collected
for dashboard snapshots and omitted from agent-facing capacity reads, the hook
producer, and priority targets. `hook bridge-pull` reads the pace order; legacy
reads keep their schemas and meanings.
A service result is a timed observation, not a reservation or an atomic promise
about a later agent-run launch. Quota is treated as unknown when this
service is unavailable; native quota refusals are not sent back to this service.

The socket authenticates clients by OS UID; an additional UID needs an explicit
allowlist and a separately prepared group-accessible socket directory. Clients
verify the configured service UID. The private state home must belong to the
service user and have no group/other access. No service registration, provider
login, release, or host qualification is performed by the application startup.

MCP definitions remain Rust-authoritative in `src/tools/mod.rs`, with the
reviewed export in `schemas/tools.json`. MCP text uses bounded typed views and
embedded MiniJinja templates; machine clients use the JSON socket or CLI.
Automatic Agent Bridge warning delivery is not implemented. Existing
quota history is intentionally not imported. See
[integration design](quota-integration.md) for the product boundary.

The MCP frontend reads the authenticated service version at legacy initialization
and before tool calls, at most once per 30 seconds per frontend. A confirmed
mismatch invalidates the advertised tool list once and rejects calls with
reconnect instructions until the host launches a fresh frontend. A service
that omits its version has unknown version compatibility. Doctor reports both
versions when available and treats confirmed skew as unready.
