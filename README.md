# agent-quota

`agent-quota` collects provider quota observations into its own local database,
computes the existing `agent-run` forecasts and advice, and serves them through
a local API, CLI, and stdio MCP. On dobi, an isolated user-systemd service
collected real Codex quota metadata and returned it through the local API, and the
separate root-managed two-UID Linux launcher passed a host PAM/systemd qualification.
Source-level integration with `agent-run` has been exercised with synthetic data;
it has not been deployed. Automatic Agent Bridge notifications are deferred.
Existing quota history is intentionally not imported.

The [integration design](docs/quota-integration.md) records the migration
boundary and remaining work; the implemented wire contract is in [local API](docs/api.md).

Read AGENTS.md and docs/MCP_RESPONSE_STANDARD.md before adding tools.

## Tools

| Tool | Effect | Purpose |
|---|---|---|
| `get_status` | read | product name, version and release qualification |
| `get_capacity` | read | account-free provider/model capacity order with status reasons, quota windows, resets and ranking credits; optional model filter |
| `get_quota` | read | stored per-account quota windows, risk reasons and credit balances; optional account/model filters |

Neither tool contacts a provider. `get_capacity` is the orchestrator view: it
applies the provider and account multipliers from the [configuration](docs/configuration.md)
and never shows account or pool identities. `get_quota` is the operator view
with account labels. Narrow the scope when a result exceeds the text response
budget. Use CLI JSON or the [local API](docs/api.md) for the full
machine-readable response.

### UserPromptSubmit hook

`agent-quota hook context [--host claude|codex] [--socket PATH] [--server-uid UID] [--max-chars N]`
reads the [pace capacity order](docs/api.md#pace-reads) and prints a compact
**Quota update** with one line per provider, highest quota-pace score first.
Each line shows the effective score, pace state, binding window and balance,
its UTC reset and approximate time left, and for Claude the 10% owner reserve
headroom. Models are named only where their decision differs:

```text
Quota update · provider capacity order by pace (highest first, resets UTC, choose within tier).
claude · 2.350 burn 7d 13% · reset 21:00 (~9h) · owner reserve 10% (3 pp headroom)
glm · 2.136 burn 7d 74% · reset 04.12 12:00 (~2d)
codex · 1.000 steady 5h 100% · reset 17:00 (~5h)
opencode-go · 0.511 conserve monthly 3% · reset 23.12 12:00 (~3w)
```

A provider whose credential-owner probe keeps failing says so instead of showing
stale data, for example
`claude · LOGGED OUT since 07:46 — run /login for account Claude Max (work)`; the
source's optional `login_hint` and `title` supply that text (see
[probe failures](docs/api.md#probe-failures)).

An older service without the pace read gets a labeled legacy capacity block;
an unusable pace result gets a one-line unavailable notice. The
`UserPromptSubmit` context envelope defaults to 1899 characters and caps at 2500.

Merge these entries into the `hooks` object in Claude Code settings.json
(for example, `~/.claude/settings.json`).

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

For Codex, merge these entries into `~/.codex/config.toml` (or the
corresponding file in `CODEX_HOME`). Approve the managed hooks in Codex if
the host prompts for trust.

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

Use the same socket and service UID options as your existing hook if needed.
`SessionStart` invalidates the caller's quota digest so the next prompt refreshes quota
context. On each prompt the hook reads the service within 750 ms, once, or
twice for an older service that needs the legacy read. It
emits on a session's first prompt or a change in provider or model order, pace
state, reason, eligibility, owner reserve status, binding window, window reset,
10-point remaining quota bucket, priority revision or owner rule expiry. Score
drift alone does not re-emit. An active [owner priority](docs/api.md#owner-priority)
rule shows as `×2 owner` after the score or `excluded by owner`. An
unreachable service yields one `Quota unavailable since HH:MMZ` context line
for a tracked session that received quota context, followed by silence until
recovery. The first successful block after recovery is delivered even if quota
is unchanged. All hook outcomes exit 0. Missing or invalid
hook input falls back to emitting on each successful read.

The hook keeps only session hashes with quota digests or delivery markers under
`${XDG_STATE_HOME:-$HOME/.local/state}/agent-quota/hook` (directory mode `0700`,
file mode `0600`). The most recent 256 injected sessions share the ledger,
with separate keys for Claude Code and Codex. See the host references for
[Claude Code hooks](https://code.claude.com/docs/en/hooks) and
[Codex hooks](https://developers.openai.com/codex/hooks).

## Run locally

Copy [examples/config.toml](examples/config.toml) to an operator-controlled
location and replace its placeholder paths and model IDs. Configure only
credential references; do not put token values in the file. The service home
must be an absolute owner-private directory; if absent, its parent must exist.
See [configuration](docs/configuration.md) for account and credential options.

```bash
agent-quota serve --home /absolute/private-home --config /absolute/config.toml
agent-quota service-status --socket /absolute/private-home/quota.sock
agent-quota limits --socket /absolute/private-home/quota.sock --account account-example
agent-quota capacity --socket /absolute/private-home/quota.sock
agent-quota capacity --pace --socket /absolute/private-home/quota.sock
agent-quota hook context --socket /absolute/private-home/quota.sock
agent-quota mcp --socket /absolute/private-home/quota.sock
```

When paths are omitted, the home defaults to `AGENT_QUOTA_HOME` or
`$HOME/.agent-quota`, and the socket to `AGENT_QUOTA_SOCKET` or `quota.sock`
in that home. A service running as another UID must be selected explicitly with
`--server-uid`; cross-UID readers also require a prepared shared socket directory
and the service's `--allow-uid`. The API validates both socket owner and peer.
The supplied collector scripts need Bash and jq; the HTTP collectors also need
curl. Their exact bytes and the optional Linux launcher are embedded in the
binary; export them to a new directory under an existing owner-private parent:

```bash
agent-quota export-assets --directory /absolute/private-parent/quota-assets
agent-quota verify-assets --directory /absolute/private-parent/quota-assets
```

Configure collector paths under the exported `collectors/` directory. Exports
never overwrite an existing directory; an interrupted export may leave a partial
directory to inspect. A separate credential owner can use the external-probe
path or review the [optional Linux launcher](docs/linux-owner-collection.md).
An owner UID named by `serve --allow-redeem-uid` can spend a banked reset credit
with `agent-quota redeem`; see the [redemption API](docs/api.md#reset-credit-redemption).
`doctor --json` reports the frontend and service separately and exits nonzero
when the service cannot be reached; it does not query providers.

## Development

```bash
cargo fetch --locked
cargo xtask check
cargo xtask add-tool NAME --effect read --response page
cargo xtask test protocol
cargo xtask test presentation
cargo xtask test delivery
cargo run --locked -- doctor --json
cargo run --locked -- mcp
```

Product source is in src/, the authoritative tool registry and embedded tool
templates are in src/tools/mod.rs, and the exported discovery snapshot is in
schemas/tools.json. `cargo xtask contract update` is an explicit reviewed
snapshot change. Generated tool stubs do not perform effects or return fake
success; finish their contract and tests.

Cargo.lock must be reviewed and committed.

For a short edit loop, fetch the locked dependencies once, run formatting
directly, then check the changed crate or run its relevant test target:

```bash
cargo fmt --all --check
cargo check --frozen -p agent-quota --all-targets --all-features
cargo nextest run --frozen -p agent-quota --all-features -E 'test(/^protocol::/)'
```

Select the changed workspace crate and test filter as appropriate. These focused
commands give early feedback; finish a coherent change with `cargo xtask check` (requires cargo-nextest)
and its applicable protocol/presentation/delivery checks before a PR. Changes to
embedded templates or other compile-time assets require the same checks as code.
Optimized packaging belongs to delivery, not every edit iteration.

## Local delivery

Commit your source first. No remote repository is required to build a local package.

```bash
cargo xtask package
cargo xtask package verify dist/agent-quota-0.1.0-x86_64-unknown-linux-gnu
```

The bundle executable accepts `self-install --bundle PATH --home ABS_PATH --bin-dir ABS_PATH`.
Create the bin directory explicitly. Installation preserves immutable versions, never restarts
services and does not edit MCP host configuration. `releases use VERSION` verifies and selects
a retained compatible version. Quota data are stored outside `standalone/`; external effects are
not undone by a binary rollback. No automatic pruning or removal of user data.
The single-binary bundle contains the collector and launcher bytes. Exporting or
installing those files remains an explicit operator action, separate from binary
installation and service registration.

Delivery is the shared library `agent-mcp-delivery` (github.com/DKotsyuba/agent-mcp-libs,
pinned by commit). `self-install` and `releases use` accept only a bundle for this product and
the running binary's target (macOS arm64 or Linux x86_64), set executables to exactly 0755 and
never recreate a missing lock on their own. Delivery checks are consumer-owned:
`cargo xtask test delivery` runs `tests/delivery.rs`, including an upgrade and rollback over an
installation laid out by the retired private delivery code.

### Existing installation: preflight and recovery

An installation made by an earlier agent-quota keeps upgrading and rolling back unchanged.
The shared library is stricter about drift in `<home>/standalone/` and refuses instead of
repairing. Run delivery as the installation owner and stop other installers first.

- **`installation directory must be private (0700)`**: the home, `standalone` and
  `standalone/releases` must be owned by the installer with exact mode 0700. Earlier code
  reset the mode itself; now run `chmod 700` on the named directory and retry.
- **`existing installation lock missing`**: `standalone/install.lock` was removed while
  releases remain. Confirm no installer still holds the old lock inode, then either create a
  regular `0600` file at that path or treat it as a deliberate recovery. A legacy `0644` or
  `0600` lock is accepted and keeps its inode. The lock is not a file to delete while
  the installation is in use.
- **`existing installation is missing current`**: the `current` symlink is gone but releases
  exist. Rollback and upgrade are blocked because on-disk state may already be newer.
  Restore `current` as a relative link to the trusted last active release
  (`ln -sfn releases/VERSION standalone/current`) from deployment and state records, then retry.
- **`retained executable lacks owner read or execute permission`**: after verifying the
  retained binary against a trusted manifest, restore `chmod 755` on it.
- **`current path does not match its release manifest`**, **`incompatible previous installation`**
  or **`bundle does not match this product and installation target`**: the layout or bundle
  belongs to another identity or target. Use a separate home for a genuine change; restore the
  trusted release data if an inventory was altered.
- An interrupted install may leave uniquely named temporary directories under `standalone/`
  or the bin directory. Inspect them once installers are stopped, then remove them. No
  launcher in the bin directory is ever replaced unless it carries the
  `# agent-quota managed launcher v1` marker.

CI restores Cargo dependency builds and a versioned cargo-deny tool cache. Successful
main check jobs warm the check cache; an independent package job (main pushes and manual
runs only) builds, verifies and archives a 7-day Linux candidate artifact without
publishing a release. This adds an optimized build to main CI, which runs alongside
checks and costs extra compute on cold inputs. PRs use the check cache without the
package producer. CI is Linux x86-64 only; no macOS job is required.
Release jobs restore both workloads without writing competing cache snapshots.
Cache misses run the normal commands. The gate still
runs on cache hits: workspaces without features need one all-features Clippy/test
pass; workspaces with features retain default and all-features passes. Platform,
compiler, dependency and build-setting changes invalidate the relevant cache.
Release packages and their integrity/acceptance evidence remain separate artifacts.

The release workflow targets Linux x86-64 on Ubuntu 24.04; macOS remains an
unqualified candidate and no macOS support is claimed. The release source check and exact payload build run in
parallel. Publication waits for both to succeed, then preserves environment approval and tests the
downloaded payload's exact bytes. Packaging alone does not enable release publication
or establish native host qualification; both are recorded in family.toml.

Third-party licenses: `LICENSE` is the MIT license of this source. `THIRD_PARTY_NOTICES` is
generated from the locked dependency set and the crate sources Cargo unpacked
(`cargo xtask notices`; `cargo xtask notices --check` and the full gate fail on drift, on a
dependency without a license text, or on a non-registry source). Both files are published as
separate release assets beside the binary, manifest and installer and are listed in
`SHA256SUMS`; they are not part of the strict two-file bundle, which still rejects extras.

The release workflow is guarded by release.enabled and the qualification settings in family.toml
(`verified`, `x86_64-unknown-linux-gnu`, and the dobi host). Evidence for `x86_64-unknown-linux-gnu` on dobi (Ubuntu 24.04.5 LTS x86-64) comes from earlier candidates of the same source line, not the exact release bytes: a real Codex quota metadata read through an isolated same-UID user-systemd service (candidate `3a704d5`), a real Claude quota metadata read by the executing user's own native login (candidate binary SHA-256 `2d3c142b`, 2026-11-09), and a privileged two-UID PAM/systemd launcher qualification of that same candidate (run `9e478e83da01`, all observations passed). No model turn was started. Real GLM logins and macOS were not tested.
Version preparation is `cargo xtask release prepare VERSION --apply`; inspect/commit the changes,
then create and push an annotated tag yourself. Publishing tests the exact shipped executable.

## Template updates

`cargo xtask template diff --from /trusted/template/checkout` compares original managed bytes,
local changes and the next template. `template upgrade --dry-run` writes nothing.
Apply the reviewed plan through Git; conflicting local changes and Cargo dependencies need review.
The build has no live dependency on the private template repository.

## Agent skill

[`skills/agent-quota/SKILL.md`](skills/agent-quota/SKILL.md) tells a coding agent what this service is, what it enables and where its boundary lies.
