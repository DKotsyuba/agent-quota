# Local API and external probes

The resident service exposes protocol version 1 as one newline-delimited JSON
request and response per Unix socket connection. Reads use persisted observations;
they do not run collectors or start model turns. The only client-initiated
changes are the separately authorized [reset-credit redemption](#reset-credit-redemption),
[owner priority](#owner-priority) writes, [plan price](#plan-prices) writes and [display name](#display-names) writes. The service and client authenticate
the local peer by UID. The default socket is owner-only; a separate explicitly
allowlisted client UID requires an operator-prepared setgid socket directory.
Clients must configure the expected service UID when it differs from their own.

## Read requests

```json
{"version":1,"method":"status","accounts":[]}
{"version":1,"method":"scope_options"}
{"version":1,"method":"snapshot","accounts":["account-example"],"model":"model-example"}
{"version":1,"method":"capacity","accounts":[],"model":"model-example"}
{"version":1,"method":"pace_snapshot","accounts":["account-example"]}
{"version":1,"method":"pace_capacity","model":"model-example"}
```

For `snapshot`, omitted or empty `accounts` means all configured accounts;
`model` is optional and matches a configured or native model name. The result is
`{"version":1,"result":{...}}`; a failure is
`{"version":1,"error":"safe_code"}`. `status` reports the latest collection
round, external-ingest status, `probe_failures` (the last failed probe per
account and source) and service binary version. Older builds may omit the
version and `probe_failures`. `scope_options` returns bounded configured `accounts` and
`models` samples for narrowing oversized reads. `more_accounts` and
`more_models` indicate samples with additional candidates.
The client must reject unsupported protocol or snapshot schema versions and
unknown state values rather than treating them as available capacity.

The response envelope has exactly `version` plus either `result` or `error`;
unknown envelope fields and simultaneous result/error are invalid. The current
snapshot schema is `2`; the transport envelope remains version `1`. Within a
version-2 snapshot, additional informational fields may be added without a
schema-version change. Consumers may ignore those fields, but must validate the
required fields, types, bounds, identities, and enum values they use. Existing
field meanings, units, required fields, and recognized state values remain
stable. A change that affects how an older consumer interprets a result, or
requires a new field for a safe decision, requires a new snapshot schema version;
a change to the envelope requires a new protocol version.

The checked-in synthetic contract examples are
[request](../tests/fixtures/snapshot-request-v1.json),
[known snapshot](../tests/fixtures/snapshot-v2.json),
[unknown snapshot](../tests/fixtures/unknown-snapshot-v2.json),
[exhausted snapshot](../tests/fixtures/exhausted-snapshot-v2.json),
[numeric overflow snapshot](../tests/fixtures/overflow-snapshot-v2.json), and
[unknown-account error](../tests/fixtures/unknown-account-v1.json). Regression
tests build these snapshots from real store and projection code at fixed
times, replacing only the random source epoch and configuration hash. The old
snapshot-v1 fixtures are historical compatibility examples and are not served.

The snapshot includes the persistent database `source_epoch`, committed quota
`revision`, exact-byte `config_revision`, `evaluated_at`, account results, and
coverage. Each account includes configured model states (`known`, `unknown`,
or `exhausted`), physical pools, limiting window, remaining percentage, burn
rate in percentage points per hour, reset time, risk, evidence and quota score.
For known usable data, `quota_score` is `1 + limiting_window.slack`, before
multipliers; the [capacity order](#capacity-order) applies the configured
account and provider multipliers, and agent-run applies its local admission policy.
Window details carry exact source, runtime, lane, target, membership, observation
and validity times, forecast, and window explanation. `last_remaining_percent`
and `last_reset_at` are nullable raw facts from the latest sample and remain
available when that sample is stale; they do not establish freshness.
Timestamps are Unix seconds; nullable values remain unknown, not zero. Active latches are independent of
sample freshness. Advice and its noise-tolerant key are returned per account.

Each account also includes [`reset_credits`](../schemas/reset-credits.json).
`known: false` means the inventory is unavailable, with a null count and no
rows. A known zero is an explicit `available_count: 0`. A provider can report a
count without listing individual credits, or return rows without a usable
count. `observed_at` gives the Unix time of the last credit observation and is
null before any observation. The service stores one latest observation per
account. Counts and per-credit availability describe that observation.
Account-level credit information is included with model-filtered reads.

Codex accounts can also include an optional `credit_balance` object in the
version-2 snapshot, including model-filtered reads. It describes paid Codex
credits usable after the plan window is exhausted. Its shape is
`{"has_credits":true,"unlimited":false,"balance":"42.50"}`. The two flags are
booleans from the provider. The amount is an exact decimal string or null
when unavailable, including when the provider reports unlimited credits
without a numeric amount. An omitted object means the provider metadata is
unknown. A reported zero is the string `"0"` (or an equivalent decimal).

Version-1 collector output accepts the same optional `credit_balance` object.
An explicit null clears a previous balance observation when the new observation
is at least as recent. Omitting the field supplies no observation. The shipped
Codex collector emits null when paid-credit metadata is missing or invalid.
Invalid amounts become null and valid flags are preserved. A failed round
retains the last successful observation. See the [Codex 0.167.1 app-server
protocol](https://github.com/openai/codex/blob/rust-v0.167.1/codex-rs/app-server-protocol/src/protocol/v2/account.rs#L689-L807).

Version-1 collector output accepts an optional
[`reset_credits` object](../schemas/reset-credits.json#/$defs/collector).
Older collectors can omit the field. An omission supplies no credit observation,
so availability stays unknown until a collector reports an inventory.
A credit contains its provider ID and kind, label, scope,
nullable resets remaining and usability, and nullable grant and expiry times
in Unix seconds. The contract permits up to 64 rows. The service bounds text
fields in UTF-8 bytes (128 for ID, label and scope, and 64 for provider kind).

The normal collector and external-ingest paths require `observed_at` and supply
`valid_until` when omitted. An unsupported manually written or legacy row that
lacks either bound is not reported as a fresh known forecast; its raw last value
does not become confirmed quota evidence. Existing latches remain independent.
If a derived number exceeds the finite range, it is returned as null. The latest
sample can still be fresh for diagnostics; a window whose original forecast is
unsuitable for ranking has no `evaluation` and defers its model as unknown
unless an active governing latch takes precedence. Model `evidence: "stale"`
can therefore indicate unusable ranking evidence even when an individual sample
is fresh. This does not hide healthy models or active latches. An unrepresentable estimate
that is not used by the ranker, such as the sustainable rate, does not by itself
invalidate an otherwise usable score.

Each model has a required `state_validity` tagged object. It describes when
the model's **state class** can change as time passes, assuming no newer Quota
observation or configuration change:

- `{"kind":"until","at":...}` supplies an exclusive Unix-seconds boundary.
  For a known state or an unlatched fresh zero, it is the earliest validity or
  reset boundary of all governing windows. An active finite-reset exhaustion
  latch is bounded by the earliest active latch reset, even if its sample is
  stale. A boundary may equal `evaluated_at`; such a result is already unusable
  for a later decision.
- `{"kind":"latched_no_reset"}` means an active governing exhaustion latch
  has no clock reset in this particular snapshot. It is not proof of indefinite
  freshness or immunity from later observations.
- `{"kind":"unknown"}` accompanies an unknown state and grants no decision.

An account whose sources are all configured with
[`observe_only = true`](configuration.md#observe-only-sources) (added in 0.4.9)
carries `"observe_only": true` in the `accounts` of `snapshot` and
`pace_snapshot`. The field is omitted for every other account. Such an account is
collected and published for the owner's dashboard only: it is absent from
`capacity`, `pace_capacity` and the `capacity` projection of `pace_snapshot`,
never reaches the `hook bridge-pull` context, is not a priority target
(`priority_set` answers `unknown_provider` for a provider offered only by
observe-only sources, and `priority_list` omits it), and its
[owner reserve](#bindings-reserve-and-order) is never applied. A model named only
by observe-only sources is `unknown_model` in the capacity reads. Under a
provider name shared with normal sources, only the normal accounts decide that
provider's order. A client serving agents must ignore `observe_only` accounts.

Consumers must request a fresh snapshot for each new decision and after a
local selection retry. Immediately before local admission, they must reject a
clock earlier than `evaluated_at` and require `now < at` for `until`; an expired
result needs another request or an unknown fallback. No maximum response age
has been selected. `state_validity` does not freeze `quota_score`, risk, or
limiting-window order, which are estimates at `evaluated_at` and can change
before the boundary. A later service update can also change the state between
the response and admission; neither the deadline nor a version check provides a
cross-service transaction. A clock boundary can pass after a local check and
before commit, so the check must not be described as global time atomicity.

The revision is not a guarantee that a time-dependent estimate stays unchanged:
a window can expire or reset without a new observation. `coverage.state` is
`unknown` before a completed round, `partial` for failures or unobserved sources,
and `complete` after the current scheduled round succeeds and each external
source has supplied an observation under that configuration. A successful
collector can still report no windows. Coverage does not convert stale facts
into fresh ones; each model's `state`, `evidence`, and times must be inspected.
If a client splits an oversized request, equal source epoch and revision do not
make independently evaluated replies one atomic time snapshot. The client must
not silently combine them into a complete simultaneous ranking.

For example, a model with `state_validity.at` equal to the caller's current time
has expired even when collection coverage is complete. A model in a partial
snapshot can still have fresh exact-account evidence. A caller that requires
complete collection must enforce that separate condition.

Use the per-account `snapshot` model row when matching a new observation to
a failed attempt. Account-free `pace_capacity` can report a model's newest
observation across several bindings while taking `valid_until` and the window
details from the winning binding. Those fields cannot prove that one account
supplied both the newest observation and the winning deadline.

Requests are capped at 64 KiB for reads, 256 account IDs, and 256 bytes for a
model name. Responses are capped at 4 MiB; the service refuses oversized views
and retained histories over 50,000 rows per account instead of silently cutting
them. Narrow the account/model scope when `response_too_large` is returned;
`history_too_large` requires operator attention. One absolute five-second I/O
deadline applies to each socket exchange. The CLI `limits` prints the same
snapshot JSON. MCP `get_quota` renders up to 20 model rows, 20 account credit
summaries, and 20 credit rows within its 8 KiB text budget. An oversized result
requires a narrower account or model scope. The CLI `capacity` prints the capacity
JSON; MCP `get_capacity` renders at most 60 model rows on the same terms.
`limits --pace` and `capacity --pace` print the [pace reads](#pace-reads).

### Rate evidence

The window's `forecast` and the model row's limiting-window rate can include
`rate_cycle`, `rate_recent` and `rate_basis`. Pace snapshot windows and the
window details in both capacity projections expose the same optional fields.
Each rate object carries `percent_per_hour` (percentage points per hour) and
`span_seconds` (actual time between its two observations).

The cycle rate divides the drop in remaining percentage by the elapsed time
from the oldest retained observation in the same reset cycle to the latest
one. It clamps increases in remaining percentage to zero burn. For recognized
windows of at least 24 hours, the recent rate uses the oldest usable same-cycle
observation within 24 hours of the latest one. Shorter and unrecognized windows
use the same measurement for both rates. If there are insufficient observations
for either measurement, its field is omitted.

`rate_basis: "cycle"` identifies the rate carried by `burn_percent_per_hour`.
Risk and pace projections use that rate to keep a short burst from
dominating a long-cycle estimate. Projection decisions still require at least
one hour of evidence. A new cycle or a deployment with already-pruned history
starts with the evidence on hand and builds coverage as observations arrive.

## Account identity

Every account of `snapshot` and `pace_snapshot` (schema 2 and the pace schema,
unchanged) can carry an optional `identity` object that names the concrete
subscription behind it. All fields are optional strings, present only when
known, and the whole object is omitted when nothing is known:

```json
"identity":{"title":"Claude Max","email":"owner@example.com","organization":"Example Org",
            "plan":"Team · Max 5x","source":"claude-config"}
```

| Field | Meaning |
|---|---|
| `title` | Owner-set display name from the source's `title` in the [configuration](configuration.md#account-identity). The first title among the account's sources wins. |
| `email` | Login e-mail of the subscription owner, at most 254 bytes. |
| `organization` | Organization or workspace display name, at most 128 bytes. |
| `plan` | Human plan name, for example `Team · Max 5x`, `Max 20x`, `ChatGPT Pro` or `GLM Coding Pro`, at most 128 bytes. |
| `source` | Where the collector found `email`, `organization` and `plan`: `claude-config`, `codex-id-token`, `codex-app-server` or `glm-zai-quota`. Not set for `title`. |

Identity is never a secret and never a UUID: tokens, keys, provider account or
organization ids and every other login field stay out of the contract. Texts are
trimmed, printable UTF-8. It is informational: no ranking reads it, and
`capacity`, `pace_capacity`, `hook bridge-pull` and the MCP tools never carry it (the one
exception is the owner-set `title`, published as `account_title` only while that
account's [probe fails](#probe-failures)). A consumer
should show `title`, else `plan` and `email`, and treat every field as optional.

Version-1 collector output accepts the same object under `identity`, with
`title` not allowed. Omitting the field supplies no observation and the service
keeps the last one; an explicit `null` or empty object clears it when the new
observation is at least as recent. An unknown key, a non-string value, padding,
control characters or an over-long text rejects the whole observation. The service
stores one latest observation per account and does not advance the capacity
revision for it. Which provider yields which fields:

| Provider | Fields | Origin |
|---|---|---|
| Claude | `email`, `organization`, `plan` | `oauthAccount.emailAddress` and `organizationName` of `.claude.json`, plus `subscriptionType` and `rateLimitTier` of `.credentials.json`, all in the login directory (or beside a default `~/.claude`). |
| Codex | `plan`, `email`, `organization` | `planType` of the rate-limit response, else the `chatgpt_plan_type` claim; `email` and the default organization's title from the local `auth.json` ID token claims (decoded, never emitted). |
| GLM | `plan` | `level` of the quota response, when present. |
| OpenCode Go | none | The usage response names no plan; use `title`. |

## Probe failures

When a credential-owner probe fails with an allowlisted code, the launcher reports it
and the service keeps the last failure per account and collector source until a
collection of that source succeeds. `status` lists them, with the configured provider
and `login_hint`:

```json
"probe_failures":[{"account":"acct","provider":"claude","source":"claude-oauth-usage",
  "code":"credential_logged_out","since":1796209200.0,"updated_at":1796212500.0,
  "login_hint":"run /login"}]
```

Every account of `snapshot` and `pace_snapshot` carries the same objects (without
`account` and `provider`) as an optional `probe_failures` array, and every provider
of `pace_capacity` (and of the capacity inside `pace_snapshot`) an optional array of
`{code, since, login_hint?, account_title?}`. They are omitted when nothing failed, so
consumers that ignore unknown fields are unaffected. The legacy `capacity` read never
carries them. A failure change advances the capacity `revision`.

`since` is when the code began to repeat without a success; a different code restarts
it. `code` is one of `credential_unavailable`, `credential_expired`,
`credential_logged_out` (the provider ended the login: only a new login helps),
`credential_refresh_failed`, `credential_refresh_limited`,
`credential_refresh_unsupported_host` (also with the suffix
` (credential_refresh_policy_cache_unknown)`; it also covers an incompatible Claude CLI),
`credential_refresh_cleanup_unconfirmed`,
`external_probe_failed`, `external_config_invalid`, `external_source_unavailable`,
`collector_output_invalid`, `collector_output_empty`, and
`collector_output_contains_credential`. The bundled Claude collector also reports
`claude_usage_transport_failed`, `claude_usage_auth_rejected` (HTTP 401 or 403),
`claude_usage_rate_limited` (429), `claude_usage_http_failed` (other non-success HTTP
responses), and `claude_usage_response_invalid` (the usage parser rejected the response).
Treat unknown codes as a generic failure. No
secret, file content or free-form diagnostic is ever stored or published. Only
configured sources are listed. `login_hint` and `account_title` are the owner's text
from the configuration (`login_hint`, `title`); `hook bridge-pull` shows them so an agent can tell
its owner which login to renew.

The report is an owner-only `ingest` request whose `observation` is
`{"version":1,"account":…,"provider":…,"source":…,"failure":{"code":…}}`; the service
checks the exact external binding and the allowlist and refuses anything else. The CLI
form is `agent-quota ingest-failure --socket … --account … --provider … --source …
--code …`.

## Capacity order

`capacity` is an account-free read added within protocol version 1; a service
older than this method answers `unsupported_method`. `accounts` must be empty;
`model` optionally narrows the order to one configured or native model name
(`unknown_model` otherwise). It reads every configured account once, at one
evaluation clock, under the same configuration as the snapshot it ranks.

```json
{"schema_version":1,"source_epoch":"...","revision":12,"config_revision":"...",
 "evaluated_at":1763490000.0,"coverage":{"state":"complete","incomplete":false},
 "providers":[{"provider":"codex","priority_multiplier":1.0,"score":2.62,"status":"available",
   "models":[{"model":"gpt","native_model":"gpt","status":"available","best_priority":2.62,
     "evidence":"fresh","newest_observed_at":1763489900.0,"exhausted_until":null,
     "limiting_window":"five_hour","remaining_percent":64.0,"reset_at":1763500000.0,
     "risk":"low","valid_until":1763490800.0,
     "windows":[{"window":"five_hour","source":"codex-appserver","known":true,
       "remaining_percent":64.0,"reset_at":1763500000.0,
       "observed_at":1763489900.0,"valid_until":1763490800.0}]}]}]}
```

The ranking is agent-run's former provider capacity order, now owned by Quota:

- A provider offers the models of its `[[sources]]` in declaration order. A
  source's account is eligible for its own models with the source's
  `priority_multiplier`; an account with several eligible sources uses the
  maximum, never a sum. `ordered_accounts = true` ranks with neutral weights.
- Per account, a `known` model whose `state_validity` is still valid has
  priority `quota_score * account multiplier`; a valid `exhausted` model is
  exhausted. A valid known model whose weighted priority overflows has
  `priority_overflow`. An expired bound or other unavailable evidence is unknown.
- Model `status`: `available` if any account has known capacity at low or
  medium risk; `limited` if all accounts with known capacity are at `high`
  risk (at most 10% remaining, or with sufficient evidence, burn above 1.5
  times the sustainable rate after the remaining quota exceeds 30%).
  With no known priority, the status is `unknown` if any
  eligible lane is unknown, `priority_overflow` if any overflows, and
  `exhausted` otherwise. `best_priority` is the highest known priority.
- `evidence` is `fresh` for a known or exhausted decision, `stale` when
  samples exist but yield no known priority or exhaustion decision, and
  `missing` otherwise.
  `exhausted_until` is the earliest known reset of the exhausted accounts.
- Model `ranking_priority` is the highest credit-adjusted account priority.
  For each known or exhausted binding, start with its plan score (zero for
  exhaustion). If usable reset credits cover the limiting window, apply the
  configured reset floor and then Agent Run's historical multiplier
  `1 + n/(n + 1)`, where `n` is the number of usable resets. An inventory
  containing only a count uses the reported count. With individual rows,
  only usable, started, unexpired rows with the matching window, model,
  or `all` scope count. A usable row with no reported uses counts as one.
  For Codex bindings, add the configured paid credit bonus when
  `has_credits || unlimited`. Apply the account multiplier to the result.
  An exhausted binding can contribute a positive priority this way while
  retaining its exhausted plan status. Unknown bindings remain unscored.
- `ranking_credits` carries the adjusted winner's `reset_uses` count and
  nullable `paid` balance. `credit_availability` contains two counts for the
  model's eligible bindings: total applicable reset uses and number reporting
  available Codex paid credits. This method omits credit IDs.
- Provider `score` is the best `ranking_priority` times the provider
  `priority_multiplier` (saturated at the largest finite number), or null
  without a scored model. Providers sort by descending score, then best
  model status in Agent Run's order (known, `unknown`, `priority_overflow`,
  `exhausted`), then name. Both `available` and `limited` count as known.
- For a scored row, `native_model`, `limiting_window`, `remaining_percent`,
  `reset_at`, `risk`, `valid_until` and `windows` (at most 8) come from the
  account and native lane that supplied `best_priority`. The status still
  summarizes all eligible lanes and `newest_observed_at` uses their newest
  observation. Exhausted rows use the soonest-reset exhausted lane for those
  details. The optional `additional_windows` contains counters beyond the
  first eight, or counters from the newest matching lane for unknown and
  overflow rows. Model rows add `burn_percent_per_hour`. Window rows add
  `last_remaining_percent`, `burn_percent_per_hour`, and `model_specific`.
- `coverage.incomplete` is true when collection coverage is not `complete` or
  any eligible lane is unknown or its weighted priority overflows.

[Observe-only](configuration.md#observe-only-sources) accounts take no part in this order: a provider
offered only by observe-only sources is absent, and a model named only by them
is `unknown_model`. No account, pool, credential or source-command identity is
returned. The
order is quota-only: account enablement, cooldowns, pins and active-attempt
limits are agent-run admission state and are not applied. Like the snapshot,
the result is an estimate at `evaluated_at`, not a reservation; a client must
not use it as an admission fence. Automated admission uses its own snapshot
adapter. This ranking has no redemption or spending effect.

## Pace reads

`pace_snapshot` and `pace_capacity` are opt-in reads added within protocol
version 1. Their results carry `schema_version: 1` and `pace_policy_version: 1`;
a service older than these methods answers `unsupported_method`. They use the
scope, byte limits and safe errors of `snapshot` and `capacity` respectively,
and evaluate one store read, configuration revision and clock per response. The
existing `snapshot` (schema 2) and `capacity` (schema 1) fields, order, scores and
credit meanings are unchanged. [Observe-only](configuration.md#observe-only-sources)
accounts appear in `pace_snapshot.accounts` with `observe_only: true` and in
neither `pace_snapshot.capacity` nor `pace_capacity`. Consumers must validate the versions, required
fields, enum values, finite numbers and timestamps they use and treat an unknown
version or unsupported method as unavailable pace, never as capacity.

### Window metrics and states

At `evaluated_at` let `R` be the effective remaining percentage, `A` the
spendable allowance (normally 100 pp), `H` the time to a
future reset and `D` the cycle: 5h for `five_hour`, 168h for `seven_day`, the
provider-declared minutes for Codex `min<N>`, and a 30-day estimate for
`monthly` (`period_basis` `standard`, `provider_window` or `estimated_30d`).
A reset up to 2% beyond its period (31 days for the monthly estimate) is
accepted with the time share bounded to 1; further, or an unrecognized window,
is unknown (`reset_outside_period`, `missing_period`). No period is inferred
from observations.

```text
time_share = min(1, H / D)        even_remaining_percent = A * time_share
pace_ratio = R / even_remaining_percent        surplus_pp = R - even_remaining_percent
projected_left_pp = R - burn_percent_per_hour * H(hours)
```

A projection is `reliable` with at least one hour of same-cycle burn history,
otherwise `insufficient_history`, and the decision is marked
`decision_basis: "balance_only"`. A negative signed projection means run-out
before reset; `runout_at` is published only for positive burn. States are tested
in this order:

| `pace_state` | Entry | Hysteresis |
| --- | --- | --- |
| `exhausted` | Active exhaustion latch (`exhaustion_latched`) or fresh 0% (`no_remaining`) | Follows the latch; after an elapsed reset, waits for fresh evidence |
| `unknown` | Missing, stale, future-dated or unusable evidence, elapsed reset or missing reset with a positive balance below 99.5%, unknown period, unrepresentable metric | None; reason and last observation are kept |
| `conserve` | Reliable negative projection (`projected_runout`) or ratio ≤ 0.75 (`behind_even_pace`) | Exits at ratio ≥ 0.90 with no negative reliable projection |
| `burn` | Windows of 7 days or longer only: ratio ≥ 1.30 and surplus ≥ 5 pp, no negative reliable projection (`surplus_before_reset`) | Held while ratio > 1.15 and surplus ≥ 3 pp |
| `steady` | Fresh balance ≥99.5% without a reset (`idle_window`), every pace-computable window shorter than 7 days, or any other window near even use (`on_pace`) | Entry thresholds |

An idle window has time share 1, even balance 100%, ratio raw remaining / 100,
surplus raw remaining − 100 pp, score 1 and no reset projection.

Only weekly and longer windows can burn: `seven_day`, `monthly` and a Codex
`min<N>` window of at least 10080 minutes. A shorter window, such as
`five_hour`, is never `burn`, because burning it every cycle would exhaust the
weekly allowance. Its surplus is `steady` with `on_pace` at any ratio, and a
stored `burn` anchor does not hold on it; `exhausted`, `unknown` and `conserve`
apply to short windows unchanged. `pace_ratio` and `surplus_pp` are still
published for every window (added in 0.4.8).

The hysteresis anchor is the state recorded at ingest for the exact physical
window, sample and reset cycle: ingest first advances the previous sample's
state to the new observation time and then applies the new sample. A reset
identity change or a validity gap clears it. Reads use the anchor but never
write it, so their result can change as time passes. Usable windows have a
dimensionless `base_score`: steady 1, conserve `0.5 + 0.25 min(1, ratio)`, burn
`1 + min(3, ratio - 1)(1 - time_share)`. `state_until` bounds when evidence
expires or a threshold can be crossed without a new observation.

### Bindings, reserve and order

Each binding (provider, account, offered and native model) is evaluated over
all its governing windows, shared and model-scoped. Exhausted binds first,
then unknown, then conserve (lowest score). A shorter window may burn only if
every longer window burns: a `burn` window binds only when each governing
window with a strictly longer `period_seconds` is also `burn`. Equal periods,
such as a shared and a model-scoped 7d window, never block each other, and an
unknown period counts as longer. Burn therefore comes from the longest
governing window: a burning 7d window binds when no monthly window governs the
binding or the month burns too, and a monthly window close to its reset with a
large surplus is `burn` above a steady week. When no burn window may bind, the
longest steady window binds and its state, reason and score apply, so a steady
month holds a burning week, which the binding reports as
`suppressed_burn_window`. Priority always comes from the larger window: a
window shorter than 7 days never supplies burn, so a full 5h window is steady
and the week decides a binding that has no monthly window, for the hook context
line and for the reset that an `until_reset` priority rule captures alike. A window
with an unknown period counts as the longest. Otherwise the highest burn score
binds, or steady. Ties use the earliest reset, then the exact window key. The
binding rule reads the hysteresis anchors and never writes them. An
[owner priority](#owner-priority) factor multiplies the binding window's score
and remains the explicit way to use a binding whose weekly burn is held by a
longer steady window. Claude accounts that opt in with `owner_reserve = true`
(`provider = "claude"`, not `observe_only`; off by default) carry `reserve`: the
fresh shared `seven_day` counter (`weekly_all`) must exceed 10%. At or below it
every Claude binding of that account is `blocked` with `owner_reserve`; without
a fresh counter it is `blocked` with `owner_reserve_unverified`. Shared Claude weekly pace uses a 90 pp allowance
and max(raw balance − 10, 0) as its effective balance. A model window is
capped by the lowest fresh usable balance among its shared windows of the
same period and account. `remaining_percent` reports the raw balance,
`effective_remaining_percent` reports the balance used for active pace,
and `reserve_adjusted` indicates that the owner reserve was applied.
`capped_by` is the exact shared window reference in the account snapshot
when the cap reduces the balance, otherwise null. `headroom_pp` and
`projected_headroom_pp` are signed points above reserve now and at reset.

`eligibility` is `eligible` (scored), `unverified` (unknown pace, a fallback only
where all owner policy is verified) or `blocked`. `effective_score` is
`base_score * effective_multiplier`, rounded to three decimals, for eligible
bindings only. `effective_multiplier` is the factor of an active
[owner priority](#owner-priority) rule for the binding's provider, otherwise 1;
an active exclusion makes the binding `blocked` with `owner_excluded` and a null
effective score. `priority_expires_at` is that rule's expiry (null without a rule
or for `forever`) and `priority_revision` the revision of the rules read (0 before
the first change). Source and provider `priority_multiplier` weights and reset
or paid credits apply only to the legacy reads. `reevaluate_at` is the earliest
window `state_until` or active rule expiry, capped at 300 seconds after
`evaluated_at` because scores drift with time.

### Results

`pace_snapshot` returns `source_epoch`, `revision`, `config_revision`,
`priority_revision`, `evaluated_at`, `reevaluate_at`, the snapshot `coverage`,
`accounts` and `capacity`. Each account lists `windows` with exact `lane`,
`source` and `window`, a safe `label` and `scope` (`shared` or `model`), raw
`observed_at`, `valid_until`, `reset_at`, `last_remaining_percent`, `latched`,
and the metrics above with `pace_state` and `reason_code`. Its `bindings` give
`provider`, `model`, `native_model`, `governing_windows`, `binding_window`,
`suppressed_burn_window`, `pace_state`, `eligibility`, `reason_code`,
`base_score`, `effective_multiplier`, `effective_score`, `valid_until`,
`reserve`, `priority_expires_at`, `evidence` and `newest_observed_at`.
`binding_window` is the exact `{lane, source, window}` reference of the window
that decided the state. `suppressed_burn_window` is the same kind of reference
for the burn window with the highest `base_score` among those the steady
binding window holds, or null when a burn window binds or none burns. Since
0.4.8 only weekly and longer windows burn, so it names a burning week held by
a longer steady window, typically a monthly one, and is null for a binding
governed by short and weekly windows alone. It is
informational: the held window keeps its own `windows` row and hysteresis and
does not contribute to the binding's state or score. It was added in 0.4.7
within schema 1, so consumers must accept its absence and may ignore it.
`capacity` is the account-free projection below over the same accounts.

`pace_capacity` reads every configured account and returns the producer fields,
`coverage` (`state`, `incomplete`) and `providers`:

```json
{"schema_version":1,"pace_policy_version":1,"source_epoch":"...","revision":12,
 "config_revision":"...","priority_revision":0,"evaluated_at":1796212800.0,
 "reevaluate_at":1796213100.0,"coverage":{"state":"complete","incomplete":false},
 "providers":[{"provider":"claude","score":0.656,"pace_state":"conserve","eligibility":"eligible",
   "models":[{"model":"claude-opus-5-5","native_model":"claude-opus-5-5","pace_state":"conserve",
     "eligibility":"eligible","reason_code":"behind_even_pace","base_score":0.6556,
     "effective_multiplier":1.0,"effective_score":0.656,"valid_until":1796213700.0,
     "reserve":{"threshold_percent":10.0,"status":"clear","remaining_percent":13.0,
       "headroom_pp":3.0,"projected_headroom_pp":0.3},
     "priority_expires_at":null,"evidence":"fresh","newest_observed_at":1796212740.0,
     "binding_window":{"window":"seven_day","label":"7d","scope":"shared","pace_state":"conserve",
       "reason_code":"behind_even_pace","remaining_percent":13.0,"effective_remaining_percent":3.0,"reserve_adjusted":true,"reset_at":1796245200.0,
       "period_seconds":604800.0,"period_basis":"standard","time_share":0.0536,
       "even_remaining_percent":4.821,"pace_ratio":0.622,"surplus_pp":-1.821,
       "burn_percent_per_hour":0.3,"projected_left_pp":0.3,"projection_status":"reliable",
       "decision_basis":"projection","runout_at":1796248800.0,"base_score":0.6556,"...":"..."},
     "windows":["... governing windows, binding window first, at most 8 ..."]}]}]}
```

Each model takes its highest effective eligible binding, ties by exact account
and native model, or otherwise the best unverified or blocked binding for its
details. Models sort by eligibility, descending `effective_score` and model ID;
providers by best model eligibility, `score` and name. Rows with complete fresh
evidence therefore sort ahead of unknown ones. No account, pool, lane, source,
binding or credential identity is returned. `coverage.incomplete` is true when
collection coverage is not `complete` or any ranked binding is unknown. Like
the other reads, the result is an estimate at `evaluated_at`, not a reservation:
recheck before each new launch, because one launch can consume more than the
headroom and concurrent starts can see the same observation.

## Owner priority

Four methods within protocol version 1 let the owner raise, lower or exclude a
provider in the [pace order](#pace-reads). A service older than these methods
answers `unsupported_method`. They use the read transport: one request per
connection, the 64 KiB request cap and the five-second deadline. A rule targets
one configured provider alias (all its accounts and models): either a factor in
0.5–3.0 or an exclusion ("do not use"). The legacy `capacity` order and its
configured `priority_multiplier` weights are unaffected.

```json
{"version":1,"method":"priority_list"}
{"version":1,"method":"priority_audit","limit":50,"before":120}
{"version":1,"method":"priority_set","provider":"glm","multiplier":2.0,"expiry":"until_reset","reason":"burn before reset","expected_revision":3,"request_id":"0b6f1f0e-8d0a-4c55-9d0e-2f3b6a7c8d9e"}
{"version":1,"method":"priority_set","provider":"claude","excluded":true,"expiry":"day","expected_revision":4,"request_id":"5d0c8a7e-1f2b-4c3d-8e4f-5a6b7c8d9e0f"}
{"version":1,"method":"priority_set","provider":"claude","model":"opus","excluded":true,"expiry":"forever","expected_revision":5,"request_id":"3c2b1a0f-9e8d-4c7b-8a6f-5e4d3c2b1a0f"}
{"version":1,"method":"priority_clear","provider":"glm","expected_revision":5,"request_id":"9a8b7c6d-5e4f-4a3b-9c2d-1e0f9a8b7c6d"}
```

`op` is accepted in place of `method`; no other field may be present. Fields:

| Field | Methods | Meaning |
|---|---|---|
| `provider` | set, clear | Configured provider alias. |
| `multiplier` | set | Finite factor 0.5–3.0. Exactly one of `multiplier` and `excluded: true`; `excluded: false` may accompany a factor. |
| `excluded` | set | `true` for "do not use". It overrides any factor. |
| `expiry` | set | `until_reset`, `day` or `forever`. |
| `reason` | set | Optional note, trimmed, at most 256 UTF-8 bytes, no control characters. Blank means none. |
| `expected_revision` | set, clear | Required compare-and-set `priority_revision`. |
| `request_id` | set, clear | Client-chosen canonical lowercase version-4 UUID. |
| `limit` | audit | Page size 1–200, default 50. |
| `before` | audit | Return entries with `id` below this cursor; omit for the newest page. |

**Expiry.** The service stores the concrete end time when it commits a set:
`day` is 24 h after commit. `forever` has a null `expires_at` and lasts until
replaced or cleared. `until_reset` captures the reset of the provider's binding
window. While that window holds a shorter window's burn, it is the longer
window's reset, so such a rule lasts until the longer window resets. It uses
the first model, in the provider's pace order without owner
rules, with fresh pace evidence and a future binding-window reset. That is the
`until_reset_at` reported by `priority_list`. Without one the set fails with
`reset_unavailable`; use `day` or `forever`. A rule stops applying when
`evaluated_at >= expires_at`, also after a restart. No background job deletes
it: `priority_list` reports it as `expired` until it is replaced or cleared.

**Model rules.** `priority_set` and `priority_clear` accept an optional
`model`: a configured model id of the provider, exactly as `pace_snapshot` and
`pace_capacity` name it. Without it the request addresses the provider rule, as
before. With it, a set accepts only `"excluded":true` with `expiry` `day` or
`forever` (no `multiplier`, no `until_reset`). A provider rule and any number
of its model rules coexist; each is replaced and cleared on its own, and all
share `priority_revision`, compare-and-set, `request_id` replay and the audit.

A model exclusion blocks only that model's bindings, for every account of the
provider: eligibility `blocked`, reason `owner_excluded`, a null effective score
and the model rule's `priority_expires_at`. When the provider is excluded too,
the binding stays blocked and `priority_expires_at` is the later of the two ends
(null when either never expires). A provider factor keeps applying to the
provider's other models.

**Rule object** (in list, write results and audit):

```json
{"provider":"glm","multiplier":2.0,"excluded":false,"expiry":"until_reset",
 "expires_at":1796572800.0,"reason":"burn before reset","set_at":1796212800.0,
 "set_by_uid":1000,"revision":4}
```

`multiplier` is null for an exclusion. `set_at` is the server commit time, and
`set_by_uid` the authenticated peer UID. `revision` is the priority revision
the rule created. Times are Unix seconds. A model rule also has
`"model":"<id>"`; a provider rule has no such field. Write results and audit
entries about a model rule carry `model` as well.

**`priority_list`** is open to every connected reader:

```json
{"version":1,"result":{"priority_revision":4,"evaluated_at":1796212900.0,
 "writes_enabled":true,"can_write":false,
 "providers":[{"provider":"claude","until_reset_at":1796245200.0,"models":["opus","sonnet"]},
              {"provider":"glm","until_reset_at":null,"models":["glm"]}],
 "rules":[{"provider":"glm","multiplier":2.0,"excluded":false,"expiry":"until_reset",
   "expires_at":1796572800.0,"reason":"burn before reset","set_at":1796212800.0,
   "set_by_uid":1000,"revision":4,"status":"active"}],
 "model_rules":[]}}
```

`providers` lists configured providers in declaration order, each with its
configured model ids in declaration order. `rules` lists every stored provider
rule with `status` `active` or `expired`, including a rule for a provider that
was later removed from the configuration. `model_rules` lists every stored model
rule the same way, by provider and model.
`writes_enabled` means the configuration names at least one writer. `can_write`
means the calling peer is one of them.

**`priority_set` / `priority_clear`** are restricted to UIDs in
[`[priority] writer_uids`](configuration.md#owner-priority). Each successful
write increments `priority_revision` by one. It also replaces or removes the
provider's rule and appends one audit entry in the same SQLite transaction. A
clear of a provider without a rule is also a recorded change. An applied write
returns:

```json
{"version":1,"result":{"status":"applied","request_id":"0b6f1f0e-8d0a-4c55-9d0e-2f3b6a7c8d9e",
 "provider":"glm","priority_revision":4,"audit_id":17,"previous":null,
 "rule":{"provider":"glm","multiplier":2.0,"excluded":false,"expiry":"until_reset",
   "expires_at":1796572800.0,"reason":"burn before reset","set_at":1796212800.0,
   "set_by_uid":1000,"revision":4},"replayed":false}}
```

`rule` is null after a clear, and `previous` is the replaced or removed rule or
null. A stale `expected_revision` is not an error and stores nothing:

```json
{"version":1,"result":{"status":"conflict","request_id":"...","provider":"glm",
 "expected_revision":3,"priority_revision":5,"rule":{"...":"current rule or null"},"replayed":false}}
```

Re-read `priority_list` and retry with the current revision. A conflict does
not bind the `request_id`, so the retry may reuse it.

Idempotency applies to applied writes. Repeating the same `request_id` from the
same peer UID with the same payload returns the stored original result with
`"replayed":true`, even when its `expected_revision` is now stale. The payload is
`provider`, `model` when given, set fields and `expected_revision`. Nothing changes. The same
`request_id` with another payload or UID returns `request_conflict`. A
client whose reply was lost gets `outcome_unknown`. It must resend the same
request, never a new `request_id` for the same intent. The CLI does this once
automatically.

**`priority_audit`** is open to every connected reader and returns entries
newest first:

```json
{"version":1,"result":{"priority_revision":5,"evaluated_at":1796213000.0,
 "entries":[{"id":18,"revision":5,"at":1796212950.0,"actor_uid":1000,
   "request_id":"9a8b7c6d-5e4f-4a3b-9c2d-1e0f9a8b7c6d","action":"clear","provider":"glm",
   "old":{"provider":"glm","multiplier":2.0,"...":"rule object"},"new":null,"expired":false}],
 "next_before":18}}
```

`action` is `set` or `clear`. `old` and `new` are rule objects or null. `at` is
the server commit time and `actor_uid` the authenticated peer UID. `expired`
is true when `new` has expired at `evaluated_at`. `next_before` is the
cursor of the next older page, or null on the last page. Entries are never
changed or deleted.

**Errors** (`{"version":1,"error":"code"}`):

- `priority_writes_disabled`: the configuration names no writer. This is the default.
- `unauthorized`: the peer UID is not in `writer_uids`.
- `invalid_request`: missing, extra or malformed fields; a factor out of
  range; both or neither of `multiplier` and `excluded: true`; an unknown
  `expiry`; an over-long reason; a `request_id` that is not a canonical v4 UUID;
  or an audit `limit` outside 1–200.
- `unknown_provider`: set for an unconfigured provider, or clear for a
  provider that is neither configured nor has a stored rule.
- `unknown_model`: set for a model that is not configured for the provider, or
  clear of a model that is neither configured nor has a stored rule.
- `reset_unavailable`: `until_reset` without a fresh future reset.
- `request_conflict`: the `request_id` was applied with another payload or UID.
- `storage_error`: nothing was committed. `outcome_unknown` (client only):
  the reply was lost after sending a write.

**Effect.** Every pace read evaluates the stored rules at its own
`evaluated_at` under the same store lock as the quota rows. A committed write
therefore changes the next `pace_capacity` and `pace_snapshot`, `hook bridge-pull`
and Agent Run's guide without waiting for a collection or for a restart. The
hook digest includes `priority_revision` and each model's
`priority_expires_at`, so a change or an expiry re-emits the block.
`hook bridge-pull` shows a factor as `1.967 ×3 owner` after the effective score
and an exclusion as `excluded by owner` in place of the score. Pace schema 1
and policy 1 are unchanged; the fields were already part of version 1.

The priority methods are not exposed as MCP tools. The CLI prints results as JSON:

```bash
agent-quota priority list  --socket /absolute/quota.sock --server-uid 990
agent-quota priority set   --socket ... --server-uid 990 --provider glm --multiplier 2 \
  --expiry until_reset [--reason TEXT] [--expected-revision N] [--request-id UUID]
agent-quota priority set   --socket ... --provider claude --excluded --expiry day
agent-quota priority set   --socket ... --provider claude --model opus --excluded --expiry forever
agent-quota priority clear --socket ... --provider glm [--model ID] [--expected-revision N]
agent-quota priority audit --socket ... [--limit 50] [--before ID]
```

Without `--expected-revision` the CLI reads the current revision first, so a
concurrent change between the two reads still conflicts. It exits 0 for a read
or an applied write, 2 for a conflict and 1 for an error. On error it prints the
`request_id` to stderr.

## Plan prices

Four methods within protocol version 1 let the owner store the subscription
plan price of an account, so a dashboard can show task cost in subscription
terms (task quota % × plan price). A service older than these methods answers
`unsupported_method`. They follow the owner priority pattern: the read
transport, compare-and-set, an idempotent `request_id` and an append-only
audit. A plan is informational only: no ranking reads it.

```json
{"version":1,"method":"plan_list"}
{"version":1,"method":"plan_audit","limit":50,"before":12}
{"version":1,"method":"plan_set","account":"claude-acct","price_usd":200.0,"period":"month","note":"Max","expected_revision":3,"request_id":"0b6f1f0e-8d0a-4c55-9d0e-2f3b6a7c8d9e"}
{"version":1,"method":"plan_clear","account":"claude-acct","expected_revision":4,"request_id":"5d0c8a7e-1f2b-4c3d-8e4f-5a6b7c8d9e0f"}
```

`op` is accepted in place of `method`; no other field may be present. Fields:

| Field | Methods | Meaning |
|---|---|---|
| `account` | set, clear | Configured account name, observe-only sources included. |
| `price_usd` | set | Required finite price in US dollars: above 0, at most 10 000, with at most two decimals. |
| `period` | set | Required billing period. Only `month` exists; the field allows a later `year`. |
| `note` | set | Optional note, trimmed, at most 256 UTF-8 bytes, no control characters. Blank means none. |
| `expected_revision` | set, clear | Required compare-and-set `plan_revision`. |
| `request_id` | set, clear | Client-chosen canonical lowercase version-4 UUID. |
| `limit` | audit | Page size 1–200, default 50. |
| `before` | audit | Return entries with `id` below this cursor; omit for the newest page. |

**Plan object** (in list, write results and audit):

```json
{"account":"claude-acct","price_usd":200.0,"period":"month","note":"Max",
 "set_at":1796212800.0,"set_by_uid":1000,"revision":4}
```

`set_at` is the server commit time and `set_by_uid` the authenticated peer UID.
`revision` is the plan revision the plan created. Times are Unix seconds.

**`plan_list`** is open to every connected reader:

```json
{"version":1,"result":{"plan_revision":4,"writes_enabled":true,"can_write":false,
 "accounts":[{"account":"claude-acct","plan":{"account":"claude-acct","price_usd":200.0,
   "period":"month","note":"Max","set_at":1796212800.0,"set_by_uid":1000,"revision":4}},
  {"account":"glm-acct","plan":null}],
 "plans":[{"account":"claude-acct","...":"plan object"}]}}
```

`accounts` lists configured accounts in declaration order, each with its plan
or null. `plans` lists every stored plan by account, including one of an
account removed from the configuration.

**`plan_set` / `plan_clear`** are restricted to the same UIDs as the priority
writes, [`[priority] writer_uids`](configuration.md#owner-priority); there is
no second list. Each successful write increments `plan_revision`, replaces or
removes the account's plan and appends one audit entry in the same SQLite
transaction. A clear of an account without a plan is also a recorded change.
An applied write returns:

```json
{"version":1,"result":{"status":"applied","request_id":"5d0c8a7e-1f2b-4c3d-8e4f-5a6b7c8d9e0f",
 "account":"claude-acct","plan_revision":4,"audit_id":17,
 "previous":{"account":"claude-acct","price_usd":180.0,"...":"plan object"},
 "plan":null,"replayed":false}}
```

`plan` is null after a clear, and `previous` is the replaced or removed plan or
null. A stale `expected_revision` is not an error and stores nothing:

```json
{"version":1,"result":{"status":"conflict","request_id":"...","account":"claude-acct",
 "expected_revision":3,"plan_revision":5,"plan":{"...":"current plan or null"},"replayed":false}}
```

Re-read `plan_list` and retry with the current revision. A conflict does not
bind the `request_id`. Replay follows [owner priority](#owner-priority): the
same `request_id`, peer UID and payload (`account`, set fields,
`expected_revision`) returns the stored result with `"replayed":true`; another
payload or UID returns `request_conflict`.

**`plan_audit`** is open to every connected reader and returns entries newest
first:

```json
{"version":1,"result":{"plan_revision":4,"evaluated_at":1796213000.0,
 "entries":[{"id":17,"revision":4,"at":1796212950.0,"actor_uid":1000,
   "request_id":"5d0c8a7e-1f2b-4c3d-8e4f-5a6b7c8d9e0f","action":"clear",
   "account":"claude-acct","old":{"account":"claude-acct","...":"plan object"},
   "new":null}],
 "next_before":17}}
```

`action` is `set` or `clear`. `old` and `new` are plan objects or null.
`next_before` is the cursor of the next older page, or null on the last page.
Entries are never changed or deleted.

**Errors** (`{"version":1,"error":"code"}`):

- `priority_writes_disabled`: the configuration names no writer. This is the default.
- `unauthorized`: the peer UID is not in `writer_uids`.
- `invalid_request`: missing, extra or malformed fields; a price out of range
  or with more than two decimals; an unknown `period`; an over-long note; a
  `request_id` that is not a canonical v4 UUID; or an audit `limit` outside
  1–200.
- `unknown_account`: set or clear for an account that is not configured.
- `request_conflict`: the `request_id` was applied with another payload or UID.
- `storage_error`: nothing was committed. `outcome_unknown` (client only):
  the reply was lost after sending a write.

**Exposure.** Every account of `snapshot` and `pace_snapshot` carries its plan
as `plan`, observe-only accounts included:

```json
"plan":{"price_usd":200.0,"period":"month","set_at":1796212800.0,"revision":4}
```

Read `plan` as null when it is absent (no plan is set). `capacity`,
`pace_capacity` and `hook bridge-pull` never carry it. Pace schema 1 and policy 1 are
unchanged.

The plan methods are not exposed as MCP tools. The CLI prints results as JSON
with the same exit statuses as `agent-quota priority`:

```bash
agent-quota plan list  --socket /absolute/quota.sock --server-uid 990
agent-quota plan set   --socket ... --server-uid 990 --account claude-acct --price-usd 200 \
  [--period month] [--note TEXT] [--expected-revision N] [--request-id UUID]
agent-quota plan clear --socket ... --account claude-acct [--expected-revision N]
agent-quota plan audit --socket ... [--limit 50] [--before ID]
```

## Display names

The owner can give a subscription account a custom display name. `label_list`,
`label_audit`, `label_set` and `label_clear` behave exactly like the
[plan price](#plan-prices) methods: the same transport, account key, writer
UIDs, compare-and-set, `request_id` replay, append-only audit, conflicts and
errors, with their own `label_revision`. A label is presentation only: no
ranking, admission, digest or identity uses it, and it never appears in text
delivered to agents.

```json
{"version":1,"method":"label_list"}
{"version":1,"method":"label_audit","limit":50,"before":12}
{"version":1,"method":"label_set","account":"glm-1","label":"My GLM","expected_revision":2,"request_id":"0b6f1f0e-8d0a-4c55-9d0e-2f3b6a7c8d9e"}
{"version":1,"method":"label_clear","account":"glm-1","expected_revision":3,"request_id":"5d0c8a7e-1f2b-4c3d-8e4f-5a6b7c8d9e0f"}
```

`label` is trimmed and must then be 1 to 64 UTF-8 bytes without control or
bidirectional formatting characters.

**Label object:**

```json
{"account":"glm-1","label":"My GLM","set_at":1796212800.0,"set_by_uid":1000,"revision":3}
```

**`label_list`** result:

```json
{"version":1,"result":{"label_revision":3,"evaluated_at":1796212900.0,"writes_enabled":true,
 "can_write":true,
 "accounts":[{"account":"glm-1","label":{"account":"glm-1","...":"label object"}}],
 "labels":[{"account":"glm-1","...":"label object"}]}}
```

An account without a label has `"label":null`. Write results carry `label` and
`label_revision` where plan results carry `plan` and `plan_revision`; audit
entries carry `old` and `new` label objects. Each account of `snapshot` and
`pace_snapshot` has `label`, a plain string or null, next to `plan`.

The CLI commands are `agent-quota label list|set|clear|audit`, shaped like the
`plan` commands with `--label TEXT` as the value.

## Reset-credit redemption

Two methods let an explicitly authorized local UID spend one banked reset credit
from an account's [`reset_credits`](../schemas/reset-credits.json) inventory. They
use the same transport as the reads: one newline-terminated JSON request and one
reply per Unix socket connection, protocol `version` 1, the five-second exchange
deadline and the 64 KiB request cap. The checked-in contract is
[schemas/redeem.json](../schemas/redeem.json).

```json
{"version":1,"method":"redeem_reset_credit","account":"account-example","credit_id":"credit-example","request_id":"0b6f1f0e-8d0a-4c55-9d0e-2f3b6a7c8d9e"}
{"version":1,"method":"redeem_status","request_id":"0b6f1f0e-8d0a-4c55-9d0e-2f3b6a7c8d9e"}
```

The key `op` is accepted in place of `method`. `version` is required. No other
field may be present. `request_id` is a canonical lowercase version-4 UUID chosen
by the client; `credit_id` is the `id` of an inventory row (1–128 bytes).
Both methods answer with the same record:

```json
{"version":1,"result":{"request_id":"0b6f1f0e-8d0a-4c55-9d0e-2f3b6a7c8d9e","account":"account-example","credit_id":"credit-example","state":"pending","reason":null,"created_at":1763990000,"updated_at":1763990000}}
```

`created_at` and `updated_at` are integer Unix seconds; `updated_at` is the time
of the latest state change. `reason` is null or a fixed code of `a-z0-9_`, at
most 64 bytes; it never contains provider text. `state` is one of:

| state | meaning | final |
|---|---|---|
| `pending` | recorded; the credential owner's launcher has not reported yet | no |
| `redeemed` | the provider confirmed the reset | yes |
| `rejected` | the service or the provider refused; the credit was not spent | yes |
| `failed` | the provider was not asked to redeem (no executor, credentials, authentication) | yes |
| `unknown` | the call may have reached the provider and its outcome is not known | see below |

Authorization and errors:

- Only a UID named by `serve --allow-redeem-uid` may call either method; the
  default is none, and the service's own UID is not implied. Every other caller
  gets `{"version":1,"error":"unauthorized"}`. A redemption UID must also be the
  service UID or be named by `--allow-uid`, otherwise the service refuses to start
  with `redeem_uid_not_allowed`.
- `invalid_request`: malformed fields, an extra field, or a `request_id` that is
  not a canonical version-4 UUID. `unknown_account`: the account is not
  configured. `unknown_request`: `redeem_status` for an id the service does not
  hold. `request_conflict`: the `request_id` was already used with another
  account or credit. `storage_error`: the request was not recorded.
- A refusal by rule is not an error. It is a stored record with
  `state: "rejected"` and one of these reasons: `redeem_not_configured` (the
  account has no `[sources.redeem]` binding), `redeem_in_progress` (another
  request for the account is pending), `inventory_unknown` (no known inventory),
  `inventory_stale` (an earlier redemption is newer than the stored inventory),
  `credit_not_usable` (the credit is absent from the latest inventory or not
  `usable_now: true`).

Idempotency: a repeated `redeem_reset_credit` with the same `request_id`,
account and credit returns the existing record and has no further effect, in any
state. A client whose reply was lost must repeat the same request or call
`redeem_status`; it must not send a new `request_id` for the same intent.
Records are never deleted: a `request_id` stays bound to its account, credit and
final state permanently and can never start a second redemption.

The service never calls a provider and holds no credential. For a `pending`
request it writes the trigger file `<service home>/redeem/<instance>.pending`
(`instance` from the binding, default the account id). A root-managed
[launcher](linux-owner-collection.md#reset-credit-redemption) then takes the
request once, performs the provider call as the credential owner, reports the
outcome and runs a normal collection, so `reset_credits` reflects the result.
Poll `redeem_status` until the state is no longer `pending`; a healthy launcher
finishes within about a minute.

No outcome is retried automatically. The reasons form a closed list; the
service accepts no other code from an executor, so a reason never carries
provider text or any other free value:

- `failed` (the provider was not asked to redeem): `executor_unavailable` (no
  launcher took the request within 10 minutes), `trigger_unavailable`,
  `binding_changed` (the configuration changed between admission and hand-out),
  `owner_binding_changed` (the credential owner read a different configuration
  than the request was admitted under), `auth_rejected` (provider answered 401
  or 403), `profile_unavailable`, `organization_unknown`,
  `provider_unreachable` (no connection was made), `unsupported_scope`,
  `codex_method_unsupported`, `codex_app_server_unavailable`,
  `redeem_script_unavailable`, `redeem_request_invalid`,
  `redeem_not_configured`, `config_unavailable`, `clock_invalid`,
  `owner_guard_unavailable`, `credential_unavailable`, `credential_expired`,
  `credential_logged_out`,
  `credential_refresh_failed`, `credential_refresh_limited`,
  `credential_refresh_unsupported_host`,
  `credential_refresh_cleanup_unconfirmed`.
- `rejected` by an explicit provider verdict: `already_used`, `not_limited`,
  `cooldown`, `ineligible`, `unavailable` (Claude); `nothing_to_reset`,
  `no_credit` (Codex). GLM documents no refusal codes, so a GLM redemption is
  never `rejected` by the provider. `owner_rate_limited` comes from the
  credential owner's side: it executes at most one redemption per account in
  120 seconds.
- `unknown`: `rate_limited` (429), `provider_conflict` (408 or 409),
  `provider_error` (5xx), `provider_timeout`, `network_error`,
  `provider_response_unrecognized` (any answer that is not a listed verdict,
  including every other 4xx and contradictory or unlisted envelopes),
  `redeem_timeout`, `redeem_script_failed`, `redeem_output_invalid`,
  `redeem_output_contains_credential`, `executor_failed`, and
  `outcome_unreported` (a taken request without a report after 15 minutes).
- `redeemed` normally has a null reason. `already_redeemed` means Codex reported
  that this idempotency key had already completed.

The first verdict reported for a request is final. The single exception is a
request that timed out as `unknown` (`outcome_unreported`): the executor's own
verdict for that claim may still arrive and replace it. Nothing else changes
an `unknown` state. In particular the service does not infer an outcome from
later inventories.

**Warning: `unknown` means the credit may already be spent.** Submitting a new
`request_id` after an `unknown` result is a new redemption and can spend another
credit. Check the provider's quota and the refreshed `reset_credits` first, and
send a new request only if the reset demonstrably did not happen.

The admission rules are applied twice: when the request is recorded and again
when the launcher takes it. A request can therefore move from `pending` to
`rejected` (`inventory_stale`, `credit_not_usable` or `inventory_unknown`)
without any provider call. Each request is also pinned to the exact
configuration revision and launcher instance it was admitted under; after any
configuration change it ends as `failed` (`binding_changed`) instead of being
handed out.

Two further methods, `redeem_claim` and `redeem_report`, serve the launcher. Like
`ingest`, only the service's own UID may call them. A claim carries a random
token that the matching report must repeat; the token is never part of a record. They are not part of the
client contract. None of the four methods is exposed as an MCP tool.

The CLI client is:

```bash
agent-quota redeem --socket /absolute/quota.sock --server-uid 990 \
  --account account-example --credit credit-example [--request-id UUID] [--wait SECONDS]
```

It generates a `request_id` when none is given, prints the record as JSON and,
with `--wait`, polls once per second while the state is `pending`. It exits 0
for `redeemed` or a still pending request, 2 for `rejected`, `failed` or
`unknown`, and 1 when the service returned no record; in that case the
`request_id` is printed to stderr for a later `redeem_status`.

## Credential-owner probe

An optional source configured with `execution = "external"` is not polled by the
resident service. An operator can run the same binary as the credential-owning
OS user to produce a bounded, token-free fenced observation:

```bash
agent-quota probe --home /absolute/worker-private-home \
  --config /absolute/shared-nonsecret-config.toml \
  --account account-example --provider codex --source codex-appserver
```

The probe resolves credentials only under its own UID, executes the configured
collector, rejects a credential echoed in JSON, and writes a compact envelope to
stdout. The service owner can pipe that envelope to:

```bash
agent-quota ingest --socket /absolute/private-home/quota.sock
```

Only the service UID may ingest, even when other UIDs can read the socket. The
service re-reads and compares the exact configuration revision, binds account,
provider, source and models to its own configuration, validates the observation,
and commits through its single writer. Invalid, empty, oversized, or changed
configuration results do not replace the last good data. Configuration can
still change after the last file check and before commit; the fence is not a
filesystem/database transaction.

Ingestion does not automatically retry. If its reply is lost after a possible
write, the CLI returns `outcome_unknown`; do not resend as a new operation.
The current storage logic, inherited from agent-run, does not provide an
idempotent external receipt or a general out-of-order observation fence. An
operator scheduling external probes must prevent overlapping normal invocations
for the same physical account and its sources through the ingest response. The
optional launcher serializes invocations, but automatic
continuation follows an interrupted probe or an unknown ingest outcome: an earlier
operation may still finish later. Different sources for one physical window also
need ordered scheduling: an old zero arriving after a newer positive observation
can re-establish a latch.

The two commands do not switch UID, install a scheduler, change permissions, or
read another user's login. An optional [Linux launcher example](linux-owner-collection.md)
is provided for a root-managed scheduler; it is not installed or enabled by
Quota. The operator must arrange its trusted configuration, private worker home,
and separate execution identities. The synthetic tests in this repository do not qualify the real cross-UID path;
host qualification is recorded in `family.toml` and the changelog. macOS is unqualified.

## Bridge Pull v1 producer exchange

`agent-quota hook bridge-pull` is not a Unix socket method. It implements the opt-in
`bridge.pull.v1` producer contract over stdin/stdout using the shared
`bridge-protocol` crate (see [CLI and hooks](cli-and-hooks.md#bridge-pull-producer-hook-bridge-pull)
for invocation and behavior). Bridge writes one request frame plus LF to the
producer's stdin and closes it; the producer writes one reply frame plus LF to
stdout and exits.

The request identifies the actor and event, the mode (`deliver` or `shadow`),
time budget `deadline_ms`, UTF-8 byte budget `max_bytes` for total item text, and
optional `last_delivered` (`cookie`, `same_context`). Quota answers
`UserPromptSubmit` for a `root` actor matching `--host` and the canonical native
address/session, and `SessionStart` for the same actor when `native.source` is
`compact`, `clear` or `resume`; it reads `native.session_id`,
`native.hook_event_name`, and for `SessionStart` `native.source` for those
checks, and no other native field is retained or reflected. A `SessionStart`
with `startup`, a missing source or an unknown source answers `empty` with code
`startup` without reading the service or changing the cookie. Replies are `ok`
with one `quota.capacity` or `quota.unavailable` item, `empty`, or `unavailable`
with a static diagnostic code. Both events share the cookie rules. The only
cookie values produced are `q:<64 lowercase hex>` (full block digest) and `u`
(outage); an absent cookie keeps Bridge's stored cookie. The producer is
stateless and keeps no file state. The former direct `hook context` command is
retired: it accepts the old options, prints `{}`, and exits `0` without reading
or writing anything, and existing ledger files are left untouched. This
exchange provides no direct native fallback, claims no rollout, and adds no
automatic push notifications. See
[agent-run integration](quota-integration.md#bridge-pull-producer-opt-in)
for the delivery boundary.
