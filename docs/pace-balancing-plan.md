# Quota pace balancing

Design for Agent Quota, Agent Run, model-tiers and Agent Hub. Thresholds and wire names are proposed v1 defaults.

## Decisions in ten lines

1. Classify each subtask first. Rank only its listed, launchable model-and-effort rows by quota pace. Use skill order for ties.
2. Quota computes even-use balance and projected leftover for each physical window at one evaluation time.
3. An exhausted, unknown or conserving governing window can prevent a model from receiving burn priority. A steady window permits another window to drive burn priority.
4. Below or at 10% in the shared Claude weekly window, agents start no Claude rows. Missing fresh reserve evidence also suppresses a recommendation.
5. Fable is a same-tier last resort for review, diagnosis or design without code changes. GLM's approved C, D and E rows stay in their listed tiers.
6. Quota publishes versioned pace, evidence, reasons and expiry alongside the existing quota interface.
7. Run's guide identifies an exact “use now” row per tier and gives a one-line reason per row. The hook summarizes quota-only ordering.
8. Hub shows burn priority with a distinct color and label, and uses warning colors for genuine depletion or conservation.
9. Quota owns the later owner controls: ×0.5–×3, “do not use”, reset/day/forever expiry and audited changes.
10. Committed changes affect the next hook evaluation and guide immediately. Hub refreshes its effective order on commit, invalidation and expiry.

## Current behavior and source evidence

- Quota's [forecasts](../src/forecast.rs) derive same-cycle burn in percentage
  points per hour, sustainable burn, projected remaining and risk. Remaining
  above 10% and at most 30% is always `medium`, even when the projection is
  positive. [Service projection](../src/service.rs) selects minimum governing
  slack for `quota_score = 1 + slack` and applies exhaustion latches and freshness.
  [Display](../src/display.rs) can report “runs out before reset”. The Codex,
  Claude, GLM and OpenCode Go [collectors](../scripts/collectors) normalize
  5h/7d windows, OpenCode Go adds monthly, and Claude separates shared
  `weekly_all` from model-specific `weekly_scoped` windows.
- `agent-quota limits` reads `snapshot`, while `capacity` and the
  `UserPromptSubmit` hook read account-free `capacity`. The latter ranks the best
  model per provider using existing source/provider weights and can boost ranks
  for reset or paid credits. Details can describe the plan winner even when a
  different account supplied the credit-adjusted rank. The hook suppresses
  duplicate deliveries with a digest. [Local API](api.md#capacity-order),
  [CLI/hook](../src/main.rs), [ranking and digest](../src/capacity.rs).
- Run's `Service::delegation_guide_filtered` fetches Quota's **snapshot** over
  Unix IPC. `quota_adapter` matches account, provider and offered/native model.
  `quota_projection` adds Run-local eligibility/cooldowns and ranks with
  `provider_ranking`. `provider_catalog` supplies configured model, profile,
  parameter and recommendation details. The current guide template says to
  choose the first compatible provider and has no tier rows. Run uses the maximum
  eligible binding weight per account, multiplies quota score in weighted mode
  and applies a separate provider weight to provider order. For ordered providers,
  binding weights are a fallback sequence and quota scoring uses neutral weights.
  Source paths in Agent Run are
  `crates/agent-run-core/src/{service.rs,capacity/{quota_adapter,quota_projection,provider_ranking,provider_catalog}.rs}`
  and `assets/delegation_guide.txt.j2`.
- Hub 0.3.25 (`origin/main` at `1c726c3`) reads Quota snapshots directly via
  `server/observer/src/quota.rs`. `packages/view-model/src/quota{,-pace}.ts`
  supplies its even-pace marker, run-out text and warning tone.
  `src/web/catalog.tsx` renders the Quota row's upstream risk badge independently
  of the forecast, with translations in `src/web/strings.ts`. This yields
  “Средний” and a warning tone alongside “в запасе · хватит до сброса” in the
  reported Claude case. The shared helper also feeds overview focus selection.
- The model-tiers skill body already says pace within a tier, list order as
  tie-break, weekly Claude reserve and Fable fallback. The listed GLM C pilot
  row is owner-approved. Run has no typed tier source today.

## Quota metric and states

At `evaluated_at` let `R` be the effective remaining percentage, `A` the spendable
allowance in percentage points, `H` hours
until the future reset and `D` full cycle hours. Use 5h, 168h and a provider-supplied
monthly duration when available, otherwise a marked 30-day estimate. Accept up
to 2% clock tolerance (up to 31 days for the monthly estimate). Bound the time
share to 1 within tolerance. An unrecognized period or reset further outside the
period yields unknown pace. Do not infer a period from one observation.

```text
time_share = min(1, H / D)
even_remaining_pct = A * time_share
pace_ratio = R / even_remaining_pct
surplus_pp = R - even_remaining_pct
projected_left_pp = R - burn_pp_per_hour * H
```

Publish only finite results. A negative signed projection means run-out before
reset. Show spendable leftover as max(0, projected_left_pp). Compute run-out time
with positive burn only. Use Quota's existing projection evidence rule (at least
one hour of valid same-cycle history). Present thin or missing history as an
unknown projection. Fresh, complete balance and reset evidence can still yield
burn or conserve by ratio. Mark that decision as balance-only.

| Window state | Entry | Hysteresis |
| --- | --- | --- |
| Exhausted | Active exhaustion latch or fresh 0% | Follow existing latch validity. At an elapsed reset, wait for fresh evidence. |
| Conserve | Negative reliable projection, or ratio ≤0.75 | Exit when ratio ≥0.90 and any currently reliable projection is ≥0. A newly negative projection takes effect immediately. |
| Burn | Ratio ≥1.30 and surplus ≥5 pp, with no negative reliable projection | Hold while ratio >1.15 and surplus ≥3 pp, unless conserve or exhausted applies. |
| Steady | Fresh balance ≥99.5% and no reset (`idle_window`), or other fresh pace-computable cases | Use the entry thresholds for transitions. |
| Unknown | Missing, stale, future-dated, expired or unusable balance/reset/period data | No positive priority. Preserve the reason, last observation and any active latch. |

An idle window has time share 1, even balance 100%, ratio raw remaining / 100,
surplus raw remaining − 100 pp, and score 1. It has no reset projection. A
missing reset below 99.5% still yields `missing_reset` for positive balances.

Order the tests as exhaustion, unknown, conserve, burn, steady. Keep the prior
state per exact physical window and reset cycle on accepted observations; use it
as the hysteresis anchor for pure reads. At ingest advance the old sample's
state to the new observation time before applying the new sample. Clear the
anchor on a reset identity change or gap in validity. Reads may change order as
time passes. They do not write history or trigger collection.

Use a dimensionless base score for usable windows. Steady is 1, conserve is
`0.5 + 0.25 × min(1, pace_ratio)`, and burn is
`1 + min(3, pace_ratio − 1) × (1 − time_share)`. This caps the near-reset boost and
rewards both surplus and reset proximity. Round model ordering scores to three
decimal places after applying weights, and use that same precision for ties.
Keep raw percentages for threshold checks.

### Governing windows and eligible bindings

Evaluate each binding/model with all its governing physical windows, including
shared and model-specific caps. Deduplicate aliases of the same pool. Apply
exhausted first, then unknown, then conserve. Among conserving windows use the
lowest score. If all windows are steady or burn, choose the highest burn score,
or steady if there is no burn. Tie windows by earliest reset then exact
window key. Emit the binding window for the decision and the governing
windows for evidence. A steady 5h window permits a weekly burn. An exhausted
5h window or a conserving monthly window can bind even when the weekly balance
would otherwise justify burn.

Apply the Claude owner reserve to pace and the new-start gate. Use the fresh
`weekly_all` counter for the Claude subscription, including access via aliases
and every Claude row drawing from it. Block new starts at raw remaining ≤10%.
If its current value cannot be verified, give no “use now” recommendation for
that subscription. Show raw percentage and headroom above the reserve
separately. For shared Claude weekly pace, use max(raw remaining − 10, 0)
and an allowance of 90 pp. Use that spendable balance for ratio, surplus and
projection. Other windows use a 100 pp allowance. For a model-scoped window
with a fresh governing shared counter of the same account and window period
(including 5h or 7d), cap its balance at the lowest shared spendable balance.
Use the capped balance for the model pace and projection. Publish raw
`remaining_percent`, `effective_remaining_percent`, `reserve_adjusted`, and
`capped_by` with the exact shared window reference in the account snapshot.
Recheck before each new launch. A single launch can consume more than the
remaining headroom and concurrent starts can see the same observation. This
policy governs starts against observed quota. A hard consumption guarantee
would need metering or reservations. Existing work can continue.

Quotas with complete fresh evidence sort ahead of unknowns. Run may offer
compatible unknown non-Claude rows as unverified fallbacks when it can verify
any applicable owner policy. Active latches and exclusions still block. Keep
paid/reset credits separate from pace. Fresh post-reset observations rank normally.

| Illustrative window | Even-use balance | Ratio | Result |
| --- | ---: | ---: | --- |
| Claude 7d, 13% with 9h left | 4.82% | 0.62 | Conserve. There are 3 pp above reserve now and 0.3 pp projected above it at 0.3 pp/h. |
| GLM 7d, 74% with ~48h left | 28.57% | 2.59 | Burn given a nonnegative or unknown projection. Applies only to listed GLM rows. |
| Codex 7d, 95% with ~6.5d left | 92.86% | 1.02 | Steady given a nonnegative or unknown projection. |
| OpenCode Go monthly, 3% with ~21d left | ~70% | ~0.04 | Conserve even if 5h and 7d have room. |

“Use now” also requires fresh governing windows, policy and actual launch compatibility.

## Versioned API and rollout

Keep protocol envelope v1, `snapshot` schema 2 and `capacity` schema 1 with
their existing fields, order, scores and credit meanings. Add opt-in reads
`pace_snapshot` and `pace_capacity`, each with `schema_version: 1` and
`pace_policy_version: 2`. Reuse snapshot/capacity scope, byte limits, safe errors
and one transaction/config revision/evaluation clock per response. Expose via
`agent-quota limits --pace` and `capacity --pace`. Pace consumers validate
required fields, enum values, finite values and timestamps. Unknown versions
and unsupported methods give explicit unavailable pace. Legacy clients keep
their existing reads. A later change to required behavior gets a versioned
contract and compatible rollout.

| Scope | Required pace data |
| --- | --- |
| Result | `source_epoch`, `revision`, `config_revision`, `priority_revision` (0 before manual controls), `evaluated_at`, `coverage`, `reevaluate_at` |
| Window | Exact identity internally, safe window label and scope publicly, `observed_at`, `valid_until`, `reset_at`, `remaining_percent`, `effective_remaining_percent`, `reserve_adjusted`, `capped_by` (snapshot only), `period_seconds`, `period_basis`, `time_share`, `even_remaining_percent`, `pace_ratio`, `surplus_pp`, `burn_percent_per_hour`, `projected_left_pp`, `projection_status`, `pace_state`, `reason_code` |
| Binding/model in snapshot | Exact provider, account and offered/native model identity, all governing window references, `binding_window`, `pace_state`, `eligibility`, `reason_code`, `base_score`, `effective_multiplier`, `effective_score`, `valid_until`, applicable reserve and priority expiry |
| Model/provider in capacity | Same safe decision details from the winning binding, ordered model summaries and provider best eligible model, no account, pool, binding or credential IDs. Include this projection in the full pace snapshot for Hub's single-read view. |

For quota-only capacity, choose the highest effective eligible binding per
model and highest eligible model per provider. Break score ties by exact
identifiers. Nullable values mean unknown or inapplicable per state and reason.
Use stable reasons such as `surplus_before_reset`, `behind_even_pace`,
`projected_runout`, `exhaustion_latched`, `owner_reserve`, `owner_excluded`,
`stale_observation` and `missing_period`. Include raw facts and effective rank
from the same decision. Bound `reevaluate_at` by evidence and override expiry
and the next score/state crossing, or use a shorter refresh cap to cover
time-dependent rank changes. Never show expired data as current. Distinguish the
producer revision tuple from a changing evaluation time.

## Run guide, hook and model-tiers

- Give Run a typed, versioned tier table published from the model-tiers source.
  Each entry contains tier, exact provider/model/effort, skill order and task
  restriction. Encode “default” effort as omit-on-launch. Test table parity. Run
  intersects that table with exact configured models, effort support and
  profile/policy compatibility, then evaluates its eligible bindings and
  existing cooldowns. No tier membership is inferred from configuration prose.
- Keep provider/model/profile filters. Accept a tier filter and task-kind
  selector (`code_or_unspecified` by default, `review_diagnosis_design_no_code`
  for Fable consideration). An unfiltered guide shows sections by tier within
  its existing output budget. Specify filters in the truncation recovery text.
  Use the same candidate eligibility and binding order in the guide and new
  broker starts in pace mode. For each row, use the binding that would be tried
  first, including existing ordered fallbacks and pins when applicable. Check
  that an exact profile is admissible before a start. Output identifies broker
  availability and leaves native host permissions to the model-tiers launch rules.
- In each tier sort usable rows by descending effective score, then skill order.
  Keep unknown fallback rows below scored rows and label blocked rows explicitly.
  Evaluate Fable fallback against the whole tier for the same task/profile before
  provider/model display filtering. Fable cannot leapfrog a fitting ordinary
  row. The exceptional beyond-S Fable max rule stays explicit in the skill.
  If a filter hides the first usable row, label the result as filtered. If a
  table or pace version is incompatible, report the reason and omit a “use now”
  claim based on that data. Use bounded typed views and embedded strict MiniJinja
  for guide MCP text with safe recovery output.
- Example A section with compatible Opus and Codex rows and current Claude authorization.

```text
A · use now codex / gpt-6.2-sol / xhigh — steady 7d, 95% left, reset in 6d 12h
A · next codex / gpt-6.2-astra / medium — steady 7d, same pace, tier order
A · next claude / claude-opus-5-5 / xhigh — conserve 7d, 13% left, reset in 9h, 3 pp above reserve
A · skip claude / claude-fable-5-2 / medium — Fable fallback only, another A row fits
```

The `UserPromptSubmit` hook reads `pace_capacity`. Its provider capacity order
is quota-only. Include exact model IDs where states, reasons or effective order
differ. Group equivalent models and preserve whole-line output bounds and UTC
resets. The digest includes effective order, meaningful evidence/state
transitions, active override values/exclusions and expiry, including activation
or expiry that leaves overall order unchanged. This means the next prompt gets
new context without waiting for collection. If pace is unavailable, emit a
bounded unavailable notice with coverage or legacy data explicitly labeled.

```text
Quota update · provider capacity order by pace (highest first, resets UTC, choose within tier).
glm · 2.136 burn 7d 74% · reset <UTC time> (~2d)
codex · 1.000 steady 7d 95% · reset <UTC time> (~6d 12h)
claude · 0.656 conserve 7d 13% · reset <UTC time> (~9h) · owner reserve 10% (3 pp headroom)
opencode-go · 0.511 conserve monthly 3% · reset <UTC time> (~3w)
```

**Final model-tiers selection text** (retain classification, retry/escalation
and native launch mechanics):

> Classify each subtask independently. Use only a listed provider/model/effort
> row in that tier. Read the current delegation guide for Run launches and use
> its first fitting “use now” row. For native launches use the hook's matching
> model's effective pace score and existing host launch rules. Prefer quota likely to expire
> unused, using listed order only for pace ties or among eligible unknown
> fallbacks. Honor owner exclusions. Start no Claude row at 10% or less in its
> shared weekly allowance, or when that allowance cannot be verified. Use
> `claude-fable-5-2` only for review, diagnosis or design that writes no code
> and only when no other listed row of the tier fits. Preserve the exceptional
> beyond-S rule. If no row fits, work locally or apply the existing escalation
> rule. Report the tier, exact row and reason in the brief.

## Hub Quotas and owner controls

Render the producer's pace state and projection in Quotas, overview and the
shared view model. Burn gets “Приоритет расхода” in a distinct blue/purple
priority color, with the percent, reset, pace marker, surplus and forecast.
Steady is neutral, conserve amber with its reason, exhausted red, stale and
unknown muted with evidence age. Keep warning color for genuine run-out and
show independent owner reserve and exclusion labels. For Claude 13% in 9h
show conserve, ~1.82 pp below spendable even pace, “хватит до сброса” with sufficient history
and 3 pp above owner reserve. Hide the legacy orange “Средний” badge in the
primary pace display. Older services can show balance, freshness and a clearly
labeled legacy forecast. Accessible text and indicators carry every state.

Put effective quota-only order at the top. Expand providers to binding
controls with current factor, expiry, reason, save/reset actions and audit
history. Show the difference between the window's pace and the effective
order after a manual edit. A provider-level edit may target all its current
bindings in one atomic operation. Default factor is ×1. Apply ×0.5–×3 to usable
binding scores, allowing the owner to reorder usable rows across pace states
within a tier. “Do not use” excludes the binding from recommendations and new
Run starts, including pin and fallback paths. It takes precedence over a factor.
For native launches the guide/hook and skill convey the exclusion. The broker
cannot enforce policy on launches made directly with a host's native tool.

Store controls in Quota's existing SQLite state under stable
`(provider, account)` keys. Model aliases resolve to the same binding. Before
enabling enforcement, align managed bindings in Run and Quota, including any
with no observed balance. They can still carry exclusions.
“Until reset” captures the selected current governing window and its exact UTC
reset from fresh evidence, shows that time before saving and ends at the earlier
of that deadline or a confirmed cycle change. One day means 24h from commit.
Forever lasts until replaced or cleared. With no valid reset, offer day/forever.
Read active rules at evaluation time, including after restart. Emit a single
audited expiry per override using the resident maintenance path and record
the effective expiration time even when maintenance runs later.

Move Run's weighted per-binding `priority_multiplier` ownership to Quota.
Preview an explicit migration preserving the maximum over eligible aliases
per exact offered model. Import scoped, separately identified baseline factors
without clamping legacy values. Resolve duplicate Quota source weights before
cutover and apply exactly one baseline per model/binding. New manual factors
multiply that baseline once. Keep old source/provider weight semantics on
legacy reads. Ordered bindings keep their fallback sequence as named Run routing
policy, with eligibility checked against Quota controls. Enable the new
priority authority only once Run, Hub and hooks understand it. Keep prior config
for rollback, and carry active exclusions through any rollback or halt affected
new admissions until restored.

Use bounded protocol-v1 methods `priority_set`, `priority_clear` and paginated
`priority_audit` for the owner. Ordinary reads expose effective decisions.
Default writes off. Quota checks OS peer UID against a dedicated owner grant,
separate from reader, ingest and redemption grants. Hub enables the write
proxy only behind verified owner authentication and explicit same-origin
mutation checks, including on an owner-only local path. Reuse the narrow
transport pattern from Hub redemption. Origin checks alone cannot identify
the owner. Keep writes disabled on a shared ingress without verified identity.
Restrict the proxy to typed methods and verify the Quota server UID.

Use a client request ID and expected priority revision for compare-and-set.
Commit the rule, new revision and append-only application audit entry together.
Log server time, authenticated actor, target, old/new values, expiry, reason and
request ID. Replay the same actor/ID/payload after a lost reply to recover the
original result, even if its expected revision is now stale. A different
payload for the ID conflicts. Hub refreshes the view following a successful write
and invalidates other sessions. Hook and guide read current state each time.
Recheck priority revision/expiry when admitting a new broker start. Once
authoritative controls are enabled, unavailable policy blocks affected new
starts to protect exclusions. Already admitted executions keep their binding.

## Implementation and verification

1. **Quota metric and API.** Implement pure metrics, ingest-side hysteresis
   anchors, window aggregation, reserve and versioned views, then update hook
   and CLI. Test fake-clock threshold edges, cycle changes, 5h/7d/monthly
   binding, stale/no reset, thin burn, overflow, exhausted latches, scoped
   membership, credits isolation, old schemas and hook digest/bounds.
2. **Run guide.** Consume one typed snapshot and test exact compatibility and
   candidate consistency across aliases, cooldowns, pins and ordered fallbacks.
   Cover filters, ties, outage, tier membership, effort, 10% reserve and Fable.
3. **Skill/rules.** Publish the tier artifact and final body text with parity
   tests. Keep the approved C GLM entry and all existing launch constraints.
4. **Hub pace UI.** Wire Quota's read to shared web/TUI projections. Test
   Russian/English copy, stale timers, overview selection, accessibility and
   the 13%/9h render without orange “Средний”.
5. **Manual policy.** Land Quota storage, auth and audit, migrate Run's weights
   and wire Hub controls. Test allowed and denied peer/HTTP operations,
   idempotency, concurrent edits, expiry/reset/restart, legacy import, outage,
   immediate hook/guide changes with the same quota sample and protected native
   path disclosure. Use a single cross-product fixture to compare all views.

Run scoped offline locked nextest, `XTASK_TEST_TMPFS=0 cargo xtask check`, and
the Run and Hub gates. Verify owner and read-only identities in a host smoke test.

## Open questions and recommendations

- **Monthly definition.** Prefer verified provider cycle length/start. Use the
  marked 30-day estimate in v1 until collector metadata can prove the period.
- **Rollout threshold tuning.** Start with the table above. Replay sanitized
  history across full cycles before changing defaults, and track rank churn.
- **Manual write ingress.** Enable the panel first on an owner-authenticated
  route. Keep the shared deployed Hub read-only for priority until its trusted
  owner identity can be verified end to end.
- **Binding migration.** Inventory real aliases, legacy factors and ordered
  providers in a dry run. Prefer preserving routing sequence separately and
  migrating numeric weighted priority only where identities match exactly.

Source review confirms the badge code path. Live values, the examples' other
governing windows, current admission and deployed owner identity remain unverified.
