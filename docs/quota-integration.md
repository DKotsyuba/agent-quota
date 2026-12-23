# agent-quota architecture and agent-run integration

Status: a resident service, local store, quota calculations, CLI/MCP, and a
versioned local API are implemented. Agent Bridge Pull v1 through
`hook bridge-pull` is the only path that delivers prompt context; there is no
direct fallback. Automatic Agent Bridge notifications are not implemented, and
old quota history is intentionally not imported.

## Product boundary

agent-quota is an independent application with its own continuously running
service, configuration, and durable database. It collects quota observations
from configured providers, keeps their history, computes all quota-related
metrics and warnings, and provides results to clients. It does not start model
turns merely to discover quota.

agent-run requests ready-to-use quota data when it needs them. It remains the
owner of agent launches, provider/model choices, account selection, local
admission policy (account enablement, pins, cooldowns), active-attempt
accounting, process limits, cleanup, and retries. It does not maintain a second
quota forecasting implementation or become the authoritative quota-history
store. A small reference to the quota result used for a launch is an
integration and audit detail, not another source of quota truth.

agent-quota is the single place that presents quota, limits, and capacity. The
provider and account ranking multipliers and the provider-to-model offering used
for ranking are Quota configuration ([configuration](configuration.md#capacity-ranking)).
Quota serves the account-free ranked order through `get_capacity`, the CLI
`capacity` (`--pace` for quota pace), the socket methods `capacity` and
`pace_capacity`, and the `hook bridge-pull` producer ([API](api.md#capacity-order)).
agent-run keeps its admission read: a fresh
`snapshot` or `pace_snapshot` per decision for `quota_exhausted` refusals and
account selection.

## Service and data flow

1. The service schedules collection from configured provider/account sources.
   Collection is bounded and runs with the credentials of the authorized owner.
   Failures, timeouts, and backoff are reported without exposing credentials or
   replacing valid observations with invented values.
2. Its database stores observations, physical pool and per-window model
   identities, collection status, and durable exhaustion facts. Source identity
   remains stable across aliases and restarts. Newly collected history and
   retention preserve the evidence needed for forecasts and latches; old
   agent-run quota history is not imported.
3. Quota calculations use those observations and the evaluation time. Responses
   expose remaining quota, reset, freshness, consumption speed, limiting windows,
   forecasts, and warnings where supported by evidence. Inferring speed from
   history requires enough compatible observations; absent data and estimates
   remain unknown, not zero. A provider-reported rate must be identified as such.
4. CLI, MCP, and the machine API for agent-run access the same service and quota
   logic. Ordinary reads use stored observations and do not call a provider.
   The API uses an authenticated local Unix socket; an explicit refresh
   operation is not implemented.
5. Existing risk levels and advisory recommendations are part of the quota
   result. Automatic warning delivery is not implemented; if added, warnings go
   only to the relevant coordinator/orchestrator through Agent Bridge.

The project declares a resident process and local-state profile. The service
must be explicitly started; it is not automatically installed or registered.

## Observation and API contract

The [local API](api.md) returns a versioned, bounded result for an explicit
scope. A response identifies its source/epoch/revision, scope and coverage,
evaluation and observation times, validity, and collection problems. It needs
global account and physical pool identity, source/window identity, and exact
per-window model membership so shared pools are neither duplicated nor summed.

For each applicable window, return known or unknown remaining percentage, reset,
the speed and time span used for its calculation, and the relevant forecast,
risk, and warnings. Report the active exhaustion state independently of
freshness. Preserve missing values and report insufficient history explicitly.
The result provides run-side selection with burn rate, observation span,
sustainable rate, projected balance, slack, risk, and the
warmup/thin-evidence/no-reset distinctions; reset-cycle calculation,
limiting-window selection, and unknown fallback form the compatibility baseline.

Include the calculation time, its validity bound, and calculation identity.
The same source revision does not make a forecast timeless: projections and
warnings depend on the clock, and a window can expire or reset without a new
observation. A validity bound does not claim that a time-sensitive estimate
remains numerically unchanged until that bound.

Clients must be able to distinguish a complete result from partial coverage,
unavailable sources, stale data, a changed source epoch, and an oversized or
inconsistent paged result. A read must not silently present incomplete data as
complete. The current API has bounded responses and refuses oversized results
instead of paginating; account and model filters narrow the scope. The normal
read response must not contain credentials, credential references, raw collector
output, or process diagnostics.

## Admission and unavailable service

Quota data are observed facts, not reservations or a guarantee of a provider's
remaining capacity at the moment an agent starts. The quota result can change
between agent-run reading it and committing its own launch. The two databases
do not form one transaction, and a source revision or a second read alone does
not close that race. Record the identity and time of the result used for a
decision; agent-run still rechecks its own account, local limits, cooldowns,
and current load in its transaction.

When agent-quota is unavailable, a launch continues with quota marked unknown.
A launch may therefore encounter the provider's limit; unknown must not be
represented as either exhausted or unlimited. A stopped quota service cannot
produce new warnings until it runs again. The snapshot schema supplies a
state-validity bound for each model; Run must fetch a fresh snapshot for each
decision or local selection retry and reject expired state. When coverage is
partial, available limits are shown with an explicit incomplete marker and other
quotas stay unknown. This does not provide an atomic fence against later Quota
updates.

A single quota service may provide the same observations to several independent
agent-run brokers. That alone does not combine their local active-attempt counts
or provide cross-broker admission or reservations.

## Exhaustion

The quota domain owns exhaustion facts and the rules for their release.
A confirmed restriction must survive missing or unknown observations. Positive
evidence can release an active restriction only under the existing freshness
and model-coverage rules. A newer covering zero may replace an older latch,
including across sources, without releasing the restriction.

agent-run can receive a provider refusal for exhausted quota during a run. That
fact is not sent to agent-quota: it learns of exhaustion at the next successful
provider poll, so other launches can see an older observation until then.
agent-run still handles the result of its own attempt and its existing failover
lifecycle. Ordered provider cooldowns, including billing errors, remain
run-specific state rather than fabricated measured quota.

Legacy rows without valid membership and rows with an explicitly empty model set
are different. The selection fallback uses pool-equals-model; legacy latch
settlement uses its historical any-model rule. Equal observation times are
ordered using the stored row identity.

## Bridge Pull producer (opt-in)

`agent-quota hook bridge-pull` lets Agent Bridge request Quota context at a
`UserPromptSubmit` or `SessionStart` event using Bridge Pull v1
(`bridge.pull.v1`). At `SessionStart` it answers only `compact`, `clear` and
`resume`; `startup`, missing and unknown sources return `empty` with static code
`startup` because the first prompt brings the block. Both events share the same
cookie rules: after a `SessionStart` block the next prompt with an unchanged
digest adds nothing, and an outage gives one notice then silence until recovery.
Bridge alone delivers context: Quota answers one request on stdin with one reply
on stdout, and Bridge parses it, enforces the plan deadline and budget, stores
isolated cookies per actor and producer, and prints any native context. Quota's
producer is stateless, never prints an `additionalContext` envelope, keeps no
local state, and leaves existing ledger files untouched; it answers `deliver`
and `shadow` identically with no side effects. Opt-in is explicit in Bridge
configuration, which must project the native `session_id`, `hook_event_name`
and `source` fields, and this repository makes no rollout claim.

The former direct `hook context` command no longer emits context. It remains
only as a retired compatibility stub that accepts the old options, prints `{}`
and exits `0` without reading or writing anything, so old installed hook files
do not break prompts. There is no direct fallback from the Bridge path: when
Bridge is unavailable or rejects the producer reply, Quota content is not
delivered to the session. The existing 1899-character default renderer budget
and the request's `max_bytes` UTF-8 byte ceiling apply to the reply
([CLI and hooks](cli-and-hooks.md#bridge-pull-producer-hook-bridge-pull),
[API](api.md#bridge-pull-v1-producer-exchange)). Pull requests are not automatic
push notifications.

## Bridge warnings (not implemented)

Automatic warning delivery is not part of the current product. If added, Agent
Bridge would be the delivery mechanism and agent-quota would be a Bridge
producer using an authorized producer identity and the relevant coordinator's
exact, verified recipient route; a path, process name, display label, or
model-provided address is not sufficient proof. Warning intent and a stable event
identity would be persisted before publication, and a lost publication response
reconciled with the same identity. Once Bridge accepts custody, Bridge owns
delivery; acceptance alone does not prove that a native session received or
acted on the message.

## Security and operational boundary

Provider credentials remain in the owner's approved credential store. Native
Linux deployments can have separate broker and worker UIDs; macOS can use native
login and Keychain identities (macOS remains unqualified). A shared local group
does not authorize another user's credential store. The transport and worker
arrangement must enforce the actual peer and credential-owner boundaries and be
checked for both authorized and denied callers.

Service supervision, startup, recovery, backup, and credential access are
defined by the supported deployment; the service is never installed, started, or
connected to provider accounts implicitly.
