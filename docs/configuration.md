# Quota service configuration

The service reads an absolute TOML config path. The supplied
[example](../examples/config.toml) is illustrative and must be edited before
use. A missing or invalid config prevents initial startup; an invalid later
revision does not replace the last valid settings and the affected polling
round is skipped. Configuration is re-read at each collection round.

`interval_seconds` defaults to 300 and `sample_retention` to 1000.
`sample_retention` budgets the global newest rows. For each physical window
(account, lane, source, and window) with a future reset, storage also keeps its
latest row and the first usable sample in each UTC hour of the current cycle.
Samples more than 31 days before reset use UTC day buckets. Sparse history
extends at most 374 days before reset, covering the longest supported provider
period and its reset tolerance. Active exhaustion latches retain their latest
membership row independently of both budgets. Existing databases retain their
schema and build sparse coverage from available and newly collected samples.

Each `[[sources]]` entry binds a global `account`, a provider alias, an `auth_family`,
a credential reference, a harness, a model list and, for `limits_source = "exec"`,
an external collector. A source with `limits_source = "none"` has no collector;
its configured models remain visible with unknown quota. `execution = "service"`
is the default; `execution = "external"` uses the separate credential-owner
probe described in [the local API](api.md).

Provider aliases preserve case and follow agent-run's identifier grammar: 1–64
ASCII characters, beginning with a letter or digit and continuing with letters,
digits, `_`, `-`, or `.`. Account IDs retain their separate lowercase-led grammar.

The same global account and stable collector source are collected once per
round, with the union of configured native model lanes. Conflicting aliases are
rejected before credentials are read. Set `source` explicitly to preserve its
physical identity; if omitted, the service derives it from the executable and
literal arguments. The command must be absolute. Arguments are not expanded by a
shell unless an interpreter is explicitly configured. The timeout defaults to
30 seconds and may be 1–300 seconds. Only names listed in `env_from` are added to
the restricted child environment; private `TMPDIR`, `TMP` and `TEMP` are supplied
inside the service or worker home.

## Capacity ranking

The [capacity order](api.md#capacity-order) uses two optional weights migrated
from agent-run's provider configuration. Both must be positive finite numbers
and default to `1.0`; existing files need no change.

```toml
[[sources]]
account = "acct-personal"
provider = "codex-plus"
priority_multiplier = 2.0   # account weight for this provider binding
# ...

[providers.codex-plus]      # must name a configured source provider
priority_multiplier = 5.0   # provider weight
ordered_accounts = false    # true: account weights are a fallback order, ranked neutrally
reset_credit_floor = 0.25   # default unweighted floor for a usable banked reset
paid_credit_bonus = 0.5     # default unweighted bonus for available Codex paid credits
```

Mapping from an agent-run schema-2 provider configuration:

| agent-run | agent-quota |
|---|---|
| `[providers.P] priority_multiplier` | `[providers.P] priority_multiplier` |
| `[providers.P] ordered_accounts` | `[providers.P] ordered_accounts` |
| `[[providers.P.models]] id/native_model` | `models = [{ id, native_model }]` of each source with `provider = "P"` |
| `[[providers.P.bindings]] account, priority_multiplier` | `account`, `priority_multiplier` of a source with `provider = "P"` |
| binding `models = [...]` subset | that source's own `models` list |

Every agent-run provider that should appear in the order needs at least one
source; one without a collector uses `limits_source = "none"` and stays
`unknown`. Changing a weight changes the configuration revision, so coverage is
`partial` until the next completed collection round under that revision. The
weights affect only the legacy capacity order; collection, `get_quota` and the
[pace reads](api.md#pace-reads) are unchanged. The pace order is quota-only;
only runtime [owner priority](#owner-priority) rules change its multipliers.

Both credit settings accept numbers from `0.0` to `2.0`. The reset floor is
applied before the historical reset multiplier `1 + n/(n + 1)`; a zero floor
keeps that multiplier on positive plan scores. A zero paid bonus removes the
paid-credit increase. These settings affect the order reported by
`capacity` and `get_capacity`, not the pace order used by `hook bridge-pull`. They do not
authorize credit spending.

Pace thresholds and score formulas are fixed by pace policy version 1 and have
no configuration keys. The 10% Claude weekly owner reserve is opt-in per source
with `owner_reserve = true` (default `false`), intended for subscriptions shared
between the owner's own sessions and agents. It applies only when
`provider = "claude"`, `owner_reserve = true`, and `observe_only = false` (not
to GLM, OpenCode Go, or `observe_only` sources); when enabled, all bindings of
that account share the reserve.

## Observe-only sources

`observe_only = true` on a `[[sources]]` entry (default `false`) is for a
subscription the owner wants to watch without offering it to agents, for example
the owner's own Claude Code subscription. Quota collects it exactly like any
other source, and it appears with `"observe_only": true` in `snapshot` and
`pace_snapshot` for the dashboard. Agents and Agent Run never see it:

- absent from `capacity`, `pace_capacity` and `hook bridge-pull` context lines;
- never a priority target: `priority_list` omits a provider offered only by
  observe-only sources and `priority_set` answers `unknown_provider`;
- no owner reserve, even with `owner_reserve = true`, since agents do not share it.

The flag is per account: every source of the account must set it. Use a distinct
provider label, such as `claude-owner` rather than `claude`. If an observe-only
source does share a provider name with normal sources, only the normal accounts
decide that provider's order, reserve and priority. See [the API](api.md).

```toml
# The owner's personal Claude Code subscription, collected as a dedicated
# credential-owning OS user by the owner-collect launcher (docs/linux-owner-collection.md).
# Shown in the dashboard with observe_only = true; never offered to agents.
[[sources]]
account = "owner-claude-personal"
provider = "claude-owner"        # keep distinct from the agents' "claude"
auth_family = "anthropic"
credential = "native:claude-code" # OPERATOR: login reference of the credential owner
native_directory = "/ABSOLUTE/PATH/TO/CLAUDE-LOGIN"         # OPERATOR: placeholder
observe_only = true
execution = "external"           # the probe runs as the credential owner
models = [{ id = "replace-with-configured-model" }]

[sources.harness]
id = "claude-code"
binary = "/ABSOLUTE/PATH/TO/CLAUDE"                         # OPERATOR: placeholder
# home = "/HOME/OF/CREDENTIAL-OWNER/.claude"                # OPERATOR: for a named login
# refresh_oauth = true

[sources.collector]
command = "/bin/bash"
args = ["/ABSOLUTE/PRIVATE/PARENT/quota-assets/collectors/claude.sh"]   # OPERATOR: placeholder
source = "claude-oauth-usage"
timeout_seconds = 30
```

The credential reference, login and harness paths are placeholders: replace
them with the paths of the credential-owning OS user, and prepare one
`/etc/agent-quota/probes/<instance>.env` launcher instance for this source as
described in [owner collection](linux-owner-collection.md). The service does not
read that user's credential store.

## Account identity

`title = "GLM Coding Pro"` on a `[[sources]]` entry (optional; at most 128 UTF-8
bytes, printable, no leading or trailing space) is a display name the owner sets
for the subscription behind that source. Quota publishes it as `identity.title`
beside the e-mail, organization and plan its collectors observe (see
[the API](api.md#account-identity)), so an account without an e-mail, such as a
GLM or OpenCode Go key, still gets a clear name. If several sources share an
account, the first title in declaration order is used. It is cosmetic: changing it
does not affect collection, ranking or priority.

```toml
[[sources]]
account = "acct-glm"
title = "GLM Coding Pro"
```

The shipped Claude collector now also reads the login directory it already holds
a token from (the `directory` Quota adds to the Claude collector's private
context): only `oauthAccount.emailAddress` and `organizationName` of
`.claude.json`, and `subscriptionType` and `rateLimitTier` of `.credentials.json`.
The Codex collector decodes only the e-mail, plan and default organization claims
of the `id_token` in its `auth.json`. Both run as the credential owner and make no
extra network call. A file that is missing, unreadable or malformed just leaves
the identity unknown. A custom collector that wants an identity can emit it as
documented in the API.

## Login hint

`login_hint = "run /login"` on a `[[sources]]` entry (optional; at most 128 UTF-8
bytes, printable, no leading or trailing space) is the instruction `hook bridge-pull`
and `status` show while the login behind that source has ended (`credential_logged_out`,
see [probe failures](api.md#probe-failures)). Without it `hook bridge-pull` says
`log in again`. Put the exact command or step for that account, for example the
`/login` of the right Claude profile:

```toml
[[sources]]
account = "acct-claude"
title = "Claude Max (work)"
login_hint = "run /login"
```

`hook bridge-pull` then reads `claude · LOGGED OUT since 07:46 — run /login for account
Claude Max (work)`. The text is cosmetic: it does not affect collection or ranking.
Changing it changes the configuration revision like any edit.

## Owner priority

Runtime provider rules (a factor in 0.5–3.0 or "do not use") are stored in the
service database and changed with the [priority methods](api.md#owner-priority)
or `agent-quota priority`. The configuration names only who may change them:

```toml
[priority]
writer_uids = [1000]   # peer UIDs allowed to change owner settings
```

`writer_uids` governs all owner settings: the priority writes
(`priority_set`, `priority_clear`) and the [plan price](api.md#plan-prices)
writes (`plan_set`, `plan_clear`) and the [display name](api.md#display-names)
writes (`label_set`, `label_clear`). There is no second list.

Absent or empty `writer_uids` (the default) refuses every write of either
kind with `priority_writes_disabled`. Reads (`priority_list`, `priority_audit`,
`plan_list`, `plan_audit`, `label_list`, `label_audit`) stay open
to every connected peer. The service UID is not implied: list it to write from
the service account. A listed UID must also be able to connect at all, as the
service UID or through `serve --allow-uid` with the prepared shared socket
directory. At most 64 entries are accepted. The list is re-read on each write,
so a configuration change takes effect without a restart. Like any edit, it
changes the configuration revision.

## Reset-credit redemption

An external source can name the command that redeems one banked reset credit of
its account. Without this table every redemption request for the account is
rejected with `redeem_not_configured`.

```toml
[sources.redeem]                 # only with execution = "external"
command = "/bin/bash"
args = ["/absolute/quota-assets/collectors/claude-redeem.sh"]
timeout_seconds = 60             # 1–300, default 60
env_from = []                    # optional granted environment names
instance = "claude-subscription" # launcher instance; default: the account id
```

At most one source per account may carry this table, and two accounts cannot
share an `instance`. `instance` (1–96 of `A-Za-z0-9_.-`, alphanumeric first) names
the trigger file `<service home>/redeem/<instance>.pending` and must equal the
`agent-quota-owner-redeem@<instance>` unit instance, which is also the name of
that unit's `/etc/agent-quota/probes/<instance>.env`. The command runs as the
credential owner, never as the service, and receives the collector's private
version-1 context on stdin with one added object:

```json
{"redeem":{"request_id":"<uuid>","credit_id":"<id>","scope":"five_hour","provider_kind":"GRANT"}}
```

It must print one JSON object `{"version":1,"state":S,"reason":R}` where `S` is
`redeemed`, `rejected`, `failed` or `unknown` and `R` is one of the reason codes
listed for that state in the [API](api.md#reset-credit-redemption) (null only
for `redeemed`). Any other code makes the outcome `unknown`
(`redeem_output_invalid`). `failed` is reserved for cases in which the
provider was certainly not asked to redeem. A timeout, nonzero exit, invalid
output or an echoed credential becomes `unknown`; nothing is retried. The
supplied scripts are:

- `claude-redeem.sh [origin]`: reads `GET /api/oauth/profile` for the
  organization UUID, then sends one
  `POST /api/organizations/<uuid>/reset_rate_limits` with
  `{"program":"cedar_ember","grant_id":<credit id>,"request_id":<request id>}`
  and the same client headers as `claude.sh`. Only a 2xx answer with a known
  `result` is a verdict and 401/403 is `failed`; every other answer is `unknown`. Needs a token credential context,
  as the Claude collector does.
- `codex-redeem.sh`: starts the configured Codex CLI's app-server in a temporary
  home, as `codex.sh` does, and sends one `account/rateLimitResetCredit/consume`
  with `idempotencyKey` = request id and `creditId` = credit id. No model turn
  is started. A CLI that answers "method not found" or "invalid params" yields
  `failed` (`codex_method_unsupported`); every other RPC error is `unknown`.
- `glm-redeem.sh [quota-url]`: sends one
  `POST <origin of the quota URL>/api/biz/customer-package-reset/use` with
  `targetType`, `resetType` (`FIVE_HOUR` or `WEEK` from the credit scope),
  `recordId`, `requestId` and, when known, `grantType`. Only HTTP 200 with
  `success: true` and code 0 or 200 is `redeemed`; HTTP 401/403, or HTTP 200
  with `success: false` and code 1001, is `failed`; every other answer is
  `unknown`. Pass the same URL
  argument as `glm.sh` when a regional host is configured.

## Credential references

Never put a token value in TOML, command arguments, diagnostics, or logs.
Supported references are:

- `native:codex`: the native Codex login directory; `native_directory` can name
  it explicitly. The collector queries app-server metadata without a model turn.
- `named:codex:<label>`: the named Codex directory under `app_home/accounts/codex`.
- `native:claude-code`: the current Claude Code login. On macOS the login
  Keychain may supply its OAuth document; an explicit `native_directory` selects
  the matching named Keychain service.
- `named:claude-code:<label>`: the named Claude login under `app_home`; a
  `harness.home` is also required to check the legacy location. Ambiguous
  distinct locations are rejected instead of selecting another login.
- `env:<NAME>`, `file:</absolute/path>`, or `keychain:<service>:<account>`:
  an explicit existing store reference. Credential files must be owned by the
  executing UID, private, regular, and at most 64 KiB.

The service does not create logins or change credential permissions. A service
running under one UID cannot read a private store owned by another UID; use the
external-probe path with a separately authorized launcher where needed. The
supplied Codex, Claude, GLM and OpenCode Go scripts require jq;
the HTTP scripts also require curl. Use `agent-quota export-assets --directory`
to create a new owner-private export from the running binary, then configure the
absolute script path under its `collectors/` directory. The command never
overwrites an existing destination; `verify-assets` compares the export to this
exact binary. For another binary version, make a fresh export rather than
silently replacing files used by a running service.
Verification checks the files at that moment; it does not prevent later changes.
An interrupted export or `assets_output_uncertain` requires inspecting the
destination before retrying. If the export reports
`assets_export_succeeded_output_failed`, verify the same directory instead of
repeating the export: the files were created, but the CLI response was lost.
Configured collectors execute as trusted code. When the context includes a
direct token, the output check rejects that exact token in JSON keys and strings.
Native-login directory references supply no token to this check; it also cannot
prove the absence of an encoded or partial leak.

## Claude OAuth renewal

A Claude Code OAuth access token expires a few hours after its last renewal, and
only the Claude CLI renews it, normally while a Claude agent runs. A Claude token
whose recorded `expiresAt` has passed is never sent to the provider: the
collection fails with `credential_expired`.

Set `refresh_oauth = true` in `[sources.harness]` (only for `native:claude-code` or
`named:claude-code:<label>` credentials) to let the configured harness `binary`
renew the login. Only when a collection is due and the token is within five
minutes of expiry (Claude Code's own renewal window), Quota runs, as the
executing user:

```text
<binary> -p --model haiku --tools "" --strict-mcp-config --mcp-config '{"mcpServers":{}}' \
  --no-session-persistence --disable-slash-commands --setting-sources "" \
  --settings '{"disableAllHooks":true,"disableClaudeAiConnectors":true}' \
  --system-prompt "Reply with OK." -- "Reply with OK."
```

The supported profile is an official Claude Code executable, release
**2.1.322** or later, and an unmanaged Pro, Max or Team OAuth login on native
Linux (Enterprise logins are refused). Before the renewal turn, Quota runs two
probes without the login environment. Each has a 5-second deadline,
process-group cleanup and private bounded stdout:

- `<binary> --version` must print exactly `MAJOR.MINOR.PATCH (Claude Code)`
  with plain decimal components and at least 2.1.322; later major versions such
  as 3.0.0 also qualify. Suffixes such as `-dev`, leading zeros and extra output
  are refused.
- `<binary> --help` must exit successfully with at most 48 KiB of UTF-8 text that
  lists each option the turn uses: `-p`, `--model`, `--tools`,
  `--strict-mcp-config`, `--mcp-config`, `--no-session-persistence`,
  `--disable-slash-commands`, `--setting-sources`, `--settings` and
  `--system-prompt`. Only option entries count: lines that start with an option
  after at most eight characters of indentation. Names must match exactly. A
  mention in a description, including a wrapped description line, or a similar
  name such as `--model-name` does not count.

Releases 2.1.322, 2.1.339 and 2.1.345 list all ten options. A later release,
including a new major version, qualifies without a Quota update while it keeps
these options. Quota reads the help output while the probe runs, so help up to
the 48 KiB limit qualifies even when the operating system's pipe capacity is
smaller. That capacity is normally 64 KiB on Linux but can shrink to a few KiB,
for example 8 KiB, when the user's pipe-buffer allowance is exhausted. Help
larger than 48 KiB is refused as soon as it crosses the limit.
Managed settings take precedence over the hook flag, and a managed MCP file
conflicts with strict MCP configuration. Quota checks for `managed-settings.json`,
`managed-settings.d`, `managed-mcp.json` and `CLAUDE.md` under
`/etc/claude-code`. It also excludes alternate Anthropic profiles.
If present, a remote-settings cache in the selected login or default `.claude`
location must be a readable, regular, single-link file owned by the probe user,
with group and other write bits clear. It must contain a JSON object of at most
4 KiB. The only allowed key is `channelsEnabled`, with one boolean value when
present. The renewal turn enables no MCP channels. Refused caches report
`credential_refresh_unsupported_host (credential_refresh_policy_cache_unknown)`.
Claude Code continues to enforce its separate policy-limits cache and sidecars.

Quota checks the caches again after CLI qualification and before charging or
launching the renewal turn. Claude Code opens the cache after this final check.
The previous absence check had the same window. Quota accepts this race with
the login owner or root as trusted writers. Other unprivileged UIDs have no
write path through the checked directories or cache files.

macOS and WSL return `credential_refresh_unsupported_host`,
as do managed policy, unreadable policy paths, ineligible logins and an unrecognized
or incompatible CLI, including a failed or timed-out probe.
Existing credential collection without renewal still supports the macOS Keychain.
See [Claude Code managed settings](https://code.claude.com/docs/en/managed-settings),
[server-managed settings](https://code.claude.com/docs/en/server-managed-settings),
and the [CLI reference](https://code.claude.com/docs/en/cli-reference).

Claude Code awaits its OAuth renewal before the single small model request and
writes its own credential store. The turn uses a small amount of the subscription.
The renewal CLI gets a fixed system `PATH`, the credential owner's `HOME`, an
explicit canonical `CLAUDE_CONFIG_DIR`, private `TMPDIR`, `LANG=C`, and fixed
settings to suppress nonessential traffic and Claude.ai MCP. Collector
`env_from` grants apply exclusively to the collector. The turn has null stdio,
a 90-second deadline and process-group cleanup. `claude auth status` can exit
before Claude Code 2.1.322 finishes saving the rotated token. `--bare` skips the
OAuth credentials used by this profile.

Every directory component of the configured store path, from the filesystem root,
must be owned by root or the credential owner and deny group and other writes.
Quota refuses directory symlinks, then uses the canonical directory to identify
the store by device and inode. The private credential file must belong to that directory
without file-level symlinks or hard links. A private `.agent-quota-oauth-renewal.lock` and
`.agent-quota-oauth-renewals.json` in that directory coordinate aliases and
different Quota homes. The synced ledger caps the store at six attempts in a
trailing 24 hours. Recent entries in a version-1 Quota-home ledger also count
until they age out, regardless of the old path spelling. Inaccessible, malformed
or non-private ledger state prevents a launch.

Quota syncs a pending marker before the version and help probes, then charges
the rolling allowance immediately before launching the print turn. A refused or
failed probe charges nothing and starts no turn. Unconfirmed probe cleanup
leaves the store fenced, as described below. It clears the marker
after confirmed cleanup. If termination is uncertain, including after an interrupted collection,
Quota reports `credential_refresh_cleanup_unconfirmed` and leaves the store
fenced beyond the daily window. Recovery requires the credential owner to verify
the previous invocation and its descendants are stopped before clearing only the
ledger's `pending` flag, preserving its attempt times.

Quota rechecks the store and wall clock after the CLI exits, then checks the
wall clock again immediately before resolving collector credentials. If the token
remains valid after a confirmed run with no renewal, collection proceeds and the
next due collection can try again. If it has expired, the collection fails with
`credential_refresh_failed`, with `credential_refresh_limited` when the cap (or an
unusable ledger) prevented the attempt, or with `credential_expired` when the
store has no refresh token (the CLI is then not started). A store without
`expiresAt` (for example a long-lived token) is never renewed. With service
execution, failures also count toward collector backoff.

## OpenCode Go source

The `opencode-go.sh` collector reads the undocumented account-level usage endpoint
`GET https://opencode.ai/inference/go/v1/usage` with `Authorization: Bearer <key>`
from a `file:`/`env:` token credential. Declare `auth_family`, `harness` and the
provider id exactly as the Agent Run provider does (for a Go key used through
Claude Code: `auth_family = "anthropic"`, `harness.id = "claude-code"`); the
harness binary is only passed through to the collector, never run by it.
Its `usage.rolling`, `usage.weekly` and `usage.monthly` windows (5 hours, 7 days and
the full month; `percent` is percent **used**) become the `five_hour`, `seven_day`
and `monthly` windows of pool `primary`, with `remaining = 100 - percent`, and
apply to every model of the source. A status other than `ok` is never read as zero
use: `exhausted`/`limited` report 0 remaining, any other value reports unknown
remaining. Missing, extra or mistyped windows, a missing reset, or a percent
outside 0–100 fail the whole observation, which keeps earlier observations.
Provider limits are dollar-based per model, so the percentages are an
account-level approximation. See `examples/config.toml`.

## Interpretation

Remaining percentage, reset and observation times are provider facts. A speed
is inferred only when compatible historical observations exist; the first
sample is a warmup and does not imply zero consumption. The transferred
agent-run forecast marks remaining quota at or below 10% as high risk and at or
below 30% as medium; above that it also considers burn against the sustainable
rate when at least one hour of evidence exists. Advice is informational and
does not override an explicit owner choice. Automatic Bridge warning delivery is not implemented.
