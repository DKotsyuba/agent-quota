# CLI, MCP tools, and host hooks

Agent Quota exposes one binary (`agent-quota`) with four interfaces over the same resident service: CLI JSON commands, stdio MCP tools, Claude Code / Codex prompt hooks, and owner-only launcher/maintenance subcommands.

## Socket and home resolution

Every client and service command resolves paths the same way:

- `--home` defaults to `AGENT_QUOTA_HOME` or `$HOME/.agent-quota` (must be an absolute, owner-private `0700` directory; if absent, `serve` creates it when its parent exists).
- `--config` defaults to `<home>/config.toml`.
- `--socket` defaults to `AGENT_QUOTA_SOCKET` or `<home>/quota.sock` (must be absolute).
- `--server-uid` selects a service running under another OS UID; cross-UID readers also require a prepared setgid socket directory and `serve --allow-uid <UID>`. Both peer and socket owner UIDs are verified on every connection.

## CLI reference

### Running and inspecting the service

```bash
# Start the resident collector and Unix socket API
agent-quota serve \
  --home /absolute/private-home \
  --config /absolute/config.toml \
  [--socket /absolute/run/quota.sock] \
  [--allow-uid 1001] \
  [--allow-redeem-uid 1000]

# Check local frontend and running service readiness (no provider calls)
# Exits 0 when ready, 2 when unavailable or version-skewed
agent-quota doctor --json [--socket PATH] [--server-uid UID]

# Read nonsecret collection status, probe failures, and service version as JSON
agent-quota service-status [--socket PATH] [--server-uid UID]
```

### Reading quota and capacity

```bash
# Full schema-2 snapshot (per-account windows, latches, credits, identity, plan)
agent-quota limits [--socket PATH] [--server-uid UID] \
  [--account account-example] [--model model-example]

# Versioned pace snapshot (`pace_snapshot`, schema 1, policy 1)
agent-quota limits --pace [--socket PATH] [--server-uid UID] \
  [--account account-example] [--model model-example]

# Legacy account-free capacity order (`capacity`, schema 1)
agent-quota capacity [--socket PATH] [--server-uid UID] [--model model-example]

# Quota-pace account-free provider/model order (`pace_capacity`, schema 1, policy 1)
agent-quota capacity --pace [--socket PATH] [--server-uid UID] [--model model-example]
```

### Owner priority and plan prices

Writes require the calling UID to be listed in `[priority] writer_uids` (see [configuration](configuration.md#owner-priority) and [API](api.md#owner-priority)). Both command groups print JSON and exit `0` on read or applied write, `2` on compare-and-set revision conflict, and `1` on error (printing the `request_id` to stderr). Without `--expected-revision`, the CLI reads the current revision first.

```bash
# Owner priority rules (factor 0.5–3.0 or exclusion; expiry: until_reset|day|forever)
agent-quota priority list  [--socket PATH] [--server-uid UID]
agent-quota priority set   [--socket PATH] [--server-uid UID] \
  --provider glm --multiplier 2.0 --expiry until_reset [--reason "burn before reset"] \
  [--expected-revision N] [--request-id UUID]
agent-quota priority set   [--socket PATH] [--server-uid UID] \
  --provider claude --excluded --expiry day
agent-quota priority clear [--socket PATH] [--server-uid UID] \
  --provider glm [--expected-revision N] [--request-id UUID]
agent-quota priority audit [--socket PATH] [--server-uid UID] [--limit 50] [--before ID]

# Informational subscription plan prices (USD, 0 < price <= 10000, up to 2 decimals)
agent-quota plan list  [--socket PATH] [--server-uid UID]
agent-quota plan set   [--socket PATH] [--server-uid UID] \
  --account claude-acct --price-usd 200 --period month [--note "Max"] \
  [--expected-revision N] [--request-id UUID]
agent-quota plan clear [--socket PATH] [--server-uid UID] \
  --account claude-acct [--expected-revision N] [--request-id UUID]
agent-quota plan audit [--socket PATH] [--server-uid UID] [--limit 50] [--before ID]
```

### Reset-credit redemption

Requires `serve --allow-redeem-uid <UID>` and an external source with `[sources.redeem]` (see [API](api.md#reset-credit-redemption)). Exits `0` for `redeemed` or `pending`, `2` for `rejected`, `failed`, or `unknown`, and `1` if the service returned no record.

```bash
agent-quota redeem [--socket PATH] [--server-uid UID] \
  --account account-example --credit credit-example \
  [--request-id UUID] [--wait 90]
```

### External probes, assets, and maintenance

```bash
# Credential-owner external probe piped into service-owner ingest
agent-quota probe --home /absolute/worker-home --config /absolute/config.toml \
  --account account-example --provider codex --source codex-appserver \
  | agent-quota ingest [--socket PATH]

# Report an allowlisted probe failure code (service UID only)
agent-quota ingest-failure [--socket PATH] \
  --account account-example --provider claude --source claude-oauth-usage \
  --code credential_logged_out

# Export and verify embedded collector scripts and optional Linux systemd units
agent-quota export-assets --directory /absolute/private-parent/quota-assets
agent-quota verify-assets --directory /absolute/private-parent/quota-assets

# Export the MCP tool catalog or list unimplemented stubs
agent-quota contract export
agent-quota contract readiness

# Single-binary installation and rollback (see setup-and-delivery.md)
agent-quota self-install --bundle PATH --home ABS_PATH --bin-dir ABS_PATH
agent-quota releases use VERSION --home ABS_PATH --bin-dir ABS_PATH
```

Launcher-internal subcommands (`redeem-claim`, `redeem-execute`, `redeem-report`) are called by the optional Linux launcher documented in [Linux credential-owner collection](linux-owner-collection.md#reset-credit-redemption).

## Stdio MCP server and tools

Start the protocol-only stdio MCP server with:

```bash
agent-quota mcp [--socket PATH] [--server-uid UID]
```

MCP stdout carries protocol frames only; diagnostics go to stderr. The server advertises three read-only tools whose authoritative Rust definitions live in `src/tools/mod.rs` (exported to [schemas/tools.json](../schemas/tools.json)):

| Tool | Effect | Arguments | Purpose |
|---|---|---|---|
| `get_status` | read | `{}` | Product name, version, and release qualification (`family.toml`); touches no files or external services |
| `get_capacity` | read | `model?` (string or null, <=256 chars) | Account-free provider/model capacity order (`capacity` schema 1) with status reasons, quota windows, UTC resets, stale evidence, and ranking credits; up to 60 model rows |
| `get_quota` | read | `accounts?` (string array, <=256 items), `model?` (string or null, <=256 chars) | Stored per-account quota windows (`snapshot` schema 2), risk reasons, banked reset credits, and Codex paid credit balances; up to 20 model rows, 20 account credit summaries, and 20 credit rows |

None of the MCP tools contacts a provider, starts a model, or mutates quota state. Owner priority, plan prices, and reset-credit redemption are intentionally excluded from MCP.

- `get_capacity` is the orchestrator view: it applies configured provider/account multipliers and ranking credit adjustments from [configuration](configuration.md#capacity-ranking) and never returns account, pool, or credential identities.
- `get_quota` is the operator view with account labels.
- When a result exceeds the row cap or the 8 KiB text response budget, the tool refuses instead of truncating silently and suggests narrowing filters using `scope_options` candidates. Use CLI JSON or the [local API](api.md) for full machine-readable payloads.
- **Version-skew detection**: the MCP frontend checks the authenticated service version at legacy initialization and before tool calls (at most once every 30 seconds). On a confirmed mismatch, it sends `notifications/tools/list_changed` once and rejects tool calls with reconnect instructions until the host restarts the frontend.
- For MCP protocol revision `2026-07-28`, `tools/list` includes `ttlMs = 60000` and `cacheScope = "private"`; older revisions omit those fields.

## Host prompt hooks (`UserPromptSubmit` and `SessionStart`)

`agent-quota hook context [--host claude|codex] [--socket PATH] [--server-uid UID] [--max-chars N]` reads `pace_capacity` and prints a compact `UserPromptSubmit` `additionalContext` JSON envelope with one line per provider, highest effective pace score first. Each line shows the effective score, pace state, binding window and remaining percentage, UTC reset and approximate time left, and (when `owner_reserve = true`) the Claude 10% owner reserve headroom. Models are named only where their decision differs:

```text
Quota update · provider capacity order by pace (highest first, resets UTC, choose within tier).
glm · 2.136 burn 7d 74% · reset 04.12 12:00 (~2d)
codex · 1.000 steady 7d 95% · reset 09.12 00:00 (~6d 12h)
claude · 0.656 conserve 7d 13% · reset 21:00 (~9h) · owner reserve 10% (3 pp headroom)
opencode-go · 0.511 conserve monthly 3% · reset 23.12 12:00 (~3w)
```

A provider whose credential-owner probe is failing says why instead of showing stale data, for example `claude · LOGGED OUT since 07:46 — run /login for account Claude Max (work)`; the source's optional `login_hint` and `title` supply that text (see [probe failures](api.md#probe-failures)).

### Claude Code configuration

Merge these entries into the `hooks` object in Claude Code `settings.json` (for example, `~/.claude/settings.json`):

```json
{
  "hooks": {
    "UserPromptSubmit": [
      {"hooks": [{"type": "command", "command": "agent-quota hook context --host claude"}]}
    ],
    "SessionStart": [
      {
        "matcher": "compact|clear|resume",
        "hooks": [{"type": "command", "command": "agent-quota hook context --host claude"}]
      }
    ]
  }
}
```

### Codex configuration

Merge these entries into `~/.codex/config.toml` (or the corresponding file under `CODEX_HOME`), and approve managed hooks if the host prompts for trust:

```toml
[[hooks.UserPromptSubmit]]
[[hooks.UserPromptSubmit.hooks]]
type = "command"
command = "agent-quota hook context --host codex"

[[hooks.SessionStart]]
matcher = "compact|clear|resume"
[[hooks.SessionStart.hooks]]
type = "command"
command = "agent-quota hook context --host codex"
```

Pass the same `--socket` and `--server-uid` flags if your service runs outside the default home or under another OS user.

### Hook behavior and limits

- **Deadlines and bounds**: the hook completes within a 750 ms overall deadline (`--max-chars` defaults to `1899` and caps at `2500` characters) and always exits `0` so it never blocks a prompt.
- **Fallback**: a service without `pace_capacity` gets a labeled legacy capacity block; an invalid or unsupported pace response yields a bounded one-line unavailable notice.
- **Change-only delivery**: `SessionStart` (`compact|clear|resume`) invalidates the session digest so the next prompt refreshes context. Otherwise the hook emits only on a session's first prompt or a change in provider/model order, pace state, reason, eligibility, owner reserve status, binding window, window reset, 10-point remaining bucket, priority revision, owner rule expiry, or probe failures. Score drift alone does not re-emit.
- **Owner rules**: an active [owner priority](api.md#owner-priority) factor appears as `×2 owner` after the score; an exclusion appears as `excluded by owner`.
- **Outage and recovery**: an unreachable service emits one `Quota unavailable since HH:MMZ` line for a tracked session that previously received quota context, then stays quiet until recovery. The first successful read after recovery is always emitted even if quota is unchanged. Missing or invalid hook stdin falls back to emitting on every successful read.
- **State ledger**: the hook stores only SHA-256 session keys with quota digests or delivery markers under `${XDG_STATE_HOME:-$HOME/.local/state}/agent-quota/hook` (directory mode `0700`, file mode `0600`), retaining the 256 most recent sessions with separate keys for Claude Code and Codex.

### Bridge Pull producer (`hook bridge-pull`)

```bash
agent-quota hook bridge-pull [--host claude|codex] [--socket PATH] [--server-uid UID]
```

`hook bridge-pull` is an opt-in, stateless producer for Agent Bridge Pull v1 (`bridge.pull.v1`). It reads one newline-terminated JSON request from stdin until EOF, writes one newline-terminated JSON reply line to stdout, and exits `0` on a handled request or `1` on an invalid request or I/O failure. The dedicated stdio server enforces the request deadline by terminating the process with exit status `124`: before the write starts stdout is empty, while a deadline during an already-started write can leave a truncated line without its final LF. A write I/O failure can also leave partial stdout and prints no diagnostics on stderr. Bridge must therefore accept a reply only when stdout is a complete, valid LF-terminated reply line and the process exits successfully (`0`) within the deadline; truncated or partial stdout, a non-zero exit or a missed deadline is a failed pull and does not advance the stored cookie. The producer never prints a native `hookSpecificOutput`/`additionalContext` envelope: Bridge alone parses the reply, delivers items and handles stdout. There is no direct fallback from this path; if Bridge is unavailable or rejects the reply, nothing is injected. The existing `hook context` and its `SessionStart`/`UserPromptSubmit` configuration remain unchanged for current hooks until cutover, and `bridge-pull` never invokes them.

- **Opt-in and explicit modes**: nothing calls this subcommand unless Bridge is explicitly configured for the producer. It answers `mode: "deliver"` (primary delivery) and `mode: "shadow"` (check-only) identically and keeps no side effects or local state, so a shadow request is only a check of the would-be reply. Quota neither enables a generation nor claims a rollout, and adds no automatic push notifications.
- **Request checks**: the request must be a `UserPromptSubmit` or `SessionStart` event for a `root` actor whose canonical `actor.address` harness, `--host` mapping (`claude` → `claude-code`, `codex` → `codex`), `native.session_id`, and optional `native.hook_event_name` agree. For `SessionStart`, the producer also reads the native `source`: `compact`, `clear` and `resume` fetch and deliver like a prompt, while `startup`, a missing source or an unknown source returns `status: "empty"` with static code `startup` and keeps the cookie, because the first prompt brings the block. Mismatched boundaries return `status: "unavailable"` with a static code (`unsupported_event`, `not_root`, `harness_mismatch`, `invalid_address`, `session_mismatch`, `event_mismatch`) and no item or cookie update; the same checks apply to both events. Only `native.session_id`, `native.hook_event_name`, `native.source`, the trailing cookie and the request metadata are read; projected fields such as `tool_input` are not echoed.
- **Bridge configuration**: Bridge must project `session_id`, `hook_event_name` and `source` into the request's `native` object. For example, in the Bridge Pull configuration:

```toml
[[producer]]
name = "quota"
order = 20
events = ["SessionStart", "UserPromptSubmit"]
fields = ["session_id", "hook_event_name", "source"]
deadline_ms = 1000
max_bytes = 4096
argv.claude-code = ["/absolute/path/agent-quota", "hook", "bridge-pull", "--host", "claude"]
argv.codex = ["/absolute/path/agent-quota", "hook", "bridge-pull", "--host", "codex"]
```

- **Change-only cookies**: delivery state is passed by Bridge in `last_delivered.cookie` (`q:<64 lowercase hex>` for a delivered block digest, `u` for an outage notice, or absent). The producer keeps no file state and never reads or writes the legacy hook ledger; Bridge scopes cookies per actor and producer, so Quota's cookie is isolated from other producers and from the legacy hook. An unchanged digest with `same_context: true` returns `status: "empty"` (`unchanged`) and keeps the cookie. A new or changed digest, any `q:` cookie with `same_context: false` (for example after compaction, clear or resume), or an absent/`u` cookie with a reachable service returns `status: "ok"` with one `quota.capacity` item and replaces the cookie with the current `q:` digest. An unparseable cookie returns `unavailable` (`invalid_cookie`). The same rules are shared by both events: after a block at `SessionStart`, the next `UserPromptSubmit` in the same context adds nothing when the digest is unchanged, and a changed digest delivers again.
- **Bounds**: item text comes from the same bounded renderer as `hook context` (default `1899` characters, hard ceiling `2500`) and must additionally fit the request's `max_bytes` UTF-8 byte ceiling across all item texts. Oversize text is refused with `unavailable` and code `budget_exceeded`, never truncated, and the stored cookie is left unchanged for both events.
- **Outage and recovery**: an unreachable service (socket failure, unavailable reply or elapsed `deadline_ms`) emits one `quota.unavailable` item (`Quota unavailable since HH:MMZ`) and replaces the cookie with `u` only when the previous cookie was `q:`; with an absent or `u` cookie the reply is `empty` (`outage_quiet`). The next successful read after `u` or an absent cookie delivers `quota.capacity` and replaces the cookie, even when the digest is unchanged. A reachable read that renders no block returns `empty` (`empty`) and keeps the cookie; other service failures return `unavailable` (`service_error`) without changing it. Both events share this state: one outage notice is followed by silence until recovery.

See the host documentation for [Claude Code hooks](https://code.claude.com/docs/en/hooks) and [Codex hooks](https://developers.openai.com/codex/hooks). The Pull wire contract is summarized in [the API reference](api.md#bridge-pull-v1-producer-exchange).
