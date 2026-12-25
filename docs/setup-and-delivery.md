# Setup, platform support, and delivery

This guide covers supported vs. untested platforms and features, installing release `0.5.4`, exporting embedded assets, local packaging, existing-installation recovery, and release/template tooling.

## Platform support and limits

Agent Quota distinguishes **qualified** targets (tested in CI and qualified on a Linux host, recorded in `family.toml` and [CHANGELOG.md](../CHANGELOG.md)) from **unqualified candidates** and **untested** paths:

| Area | Status | Notes and limits |
|---|---|---|
| **Linux x86-64** (`x86_64-unknown-linux-gnu`) | **Qualified** | CI runs on Ubuntu 24.04 x86-64; release workflow builds, verifies, and publishes `agent-quota-x86_64-unknown-linux-gnu`. Same-UID user-systemd and two-UID PAM/systemd launcher paths are supported (see [Linux owner collection](linux-owner-collection.md)). |
| **macOS arm64** (`aarch64-apple-darwin`) | **Unqualified candidate (untested)** | Listed in `family.toml` `candidate_targets` and recognized by `install.sh` / `self-install`, with code paths for Darwin process identity and macOS login Keychain lookups (`security find-generic-password`). No macOS CI job runs, no macOS binary is published by the release workflow, and live macOS Keychain behavior is **untested**. |
| **Windows / Linux arm64 / other targets** | **Unsupported** | Unix domain sockets, POSIX peer-UID checks, and `install.sh` target checks do not support other platforms. |
| **Codex and Claude collectors** | **Qualified on Linux (metadata read)** | Exercised with synthetic test suites and Linux metadata collection without starting model turns. |
| **GLM and OpenCode Go collectors** | **Synthetic-tested only (live untested)** | Covered by synthetic fixture tests; real GLM and OpenCode Go logins have not been live-qualified. OpenCode Go reads an undocumented usage endpoint and reports account-level approximations. |
| **Claude OAuth renewal (`refresh_oauth`)** | **Opt-in, native Linux only (live untested)** | Off by default. Requires native Linux (macOS and WSL return `credential_refresh_unsupported_host`), official Claude Code `2.1.322` or later (later major versions included) whose `--help` lists the options of the renewal turn ([details](configuration.md#claude-oauth-renewal)), and an unmanaged Pro, Max, or Team OAuth login. Covered by synthetic tests; live OAuth renewal has not been exercised. |
| **Reset-credit redemption** | **Opt-in, external Linux launcher** | Off by default (`--allow-redeem-uid` empty). Covered by synthetic and launcher tests; requires explicit operator configuration and systemd units. |
| **Automatic Agent Bridge warnings** | **Not implemented** | Not part of release `0.5.4`. |

### Runtime prerequisites

- **Bundled collectors** (`scripts/collectors/`): require `bash` and `jq`; the HTTP collectors (`claude.sh`, `glm.sh`, `opencode-go.sh`, `claude-redeem.sh`, `glm-redeem.sh`) also require `curl`. The Codex collector and redemption script require the configured Codex CLI executable.
- **Bootstrap installer** (`install.sh`): requires `bash`, `awk`, `sha256sum` or `shasum`, and either authenticated `gh` or `curl` (HTTPS only).
- **Building from source**: requires the pinned Rust toolchain (`1.101.0`, defined in `rust-toolchain.toml` and `Cargo.toml`). Running `cargo xtask check` also requires `cargo-nextest`.

## Installing release 0.5.4

### Prebuilt release (Linux x86-64)

`install.sh` downloads `SHA256SUMS`, `release-manifest.json`, and the platform binary for an explicit version, verifies SHA-256 checksums before executing anything, and delegates installation to the downloaded binary's `self-install`:

```bash
./install.sh --version 0.5.4 \
  [--repo DKotsyuba/agent-quota] \
  [--home "$HOME/.agent-quota"] \
  [--bin-dir "$HOME/.local/bin"]
```

When `gh` is authenticated against `github.com`, `install.sh` uses `gh release download`; otherwise it fetches directly via `curl` over HTTPS. Checksums verify integrity against the GitHub release origin (they are not cryptographic signatures).

Installation places immutable versions under `<home>/standalone/releases/<version>/`, updates `<home>/standalone/current`, and writes a managed launcher (`# agent-quota managed launcher v1`) into `<bin-dir>`. It never restarts running services, never edits MCP host configs, and never prunes user data.

### Building from source (Linux or macOS candidate)

```bash
cargo fetch --locked
cargo build --release --locked --bin agent-quota
```

To run directly from a checkout during development:

```bash
cargo run --locked -- doctor --json
cargo run --locked -- mcp
```

### Exporting and verifying embedded assets

All 21 collector scripts and optional Linux systemd templates (`scripts/collectors/` and `scripts/systemd/`) are embedded into the `agent-quota` binary at compile time. Export them into a new directory under an existing owner-private (`0700`) parent:

```bash
install -d -m 700 "$HOME/.agent-quota"
agent-quota export-assets --directory "$HOME/.agent-quota/assets"
agent-quota verify-assets --directory "$HOME/.agent-quota/assets"
```

- `export-assets` never overwrites an existing destination; on upgrade, export to a fresh versioned directory before updating paths in `config.toml` and systemd units.
- If an export is interrupted or fails with `assets_output_uncertain`, inspect the target directory before retrying. If it fails with `assets_export_succeeded_output_failed` (exit `3`), run `verify-assets` on the same directory rather than re-exporting.
- Point `[sources.collector]` (and optional `[sources.redeem]`) paths at the exported `collectors/` directory. When deploying a new release that updates collectors or the Linux owner launcher (for example `0.5.2` or `0.5.4`), deploy the new binary together with its freshly exported scripts.

### macOS notes

No macOS release is published or qualified. On macOS arm64, you can compile from source with Rust `1.101.0` and run `serve`, CLI commands, hooks, and `mcp` under your own user account:

- Use an absolute `0700` service home (avoid paths with symlinks in untrusted directories; note that macOS `/var` and `/tmp` symlink aliases are tolerated by Quota's local socket/ledger directory checks).
- `native:claude-code` and `keychain:<service>:<account>` support reading the executing user's login Keychain (`~/Library/Keychains/login.keychain-db` via `/usr/bin/security`), but live Keychain collection is untested.
- `refresh_oauth = true` is unsupported on macOS (`credential_refresh_unsupported_host`).
- The embedded `systemd/` units are Linux-only; on macOS, manage `agent-quota serve` manually or with your own `launchd` user agent.

## Local packaging and delivery

Commit source changes first; no remote repository is required for local packaging:

```bash
cargo xtask package
cargo xtask package verify dist/agent-quota-0.5.4-x86_64-unknown-linux-gnu
```

Install a local bundle explicitly or roll back to a retained compatible version:

```bash
mkdir -p "$HOME/.local/bin"
dist/agent-quota-0.5.4-x86_64-unknown-linux-gnu/agent-quota-x86_64-unknown-linux-gnu \
  self-install \
  --bundle dist/agent-quota-0.5.4-x86_64-unknown-linux-gnu \
  --home "$HOME/.agent-quota" \
  --bin-dir "$HOME/.local/bin"

agent-quota releases use 0.5.3 --home "$HOME/.agent-quota" --bin-dir "$HOME/.local/bin"
```

Delivery is implemented by the shared `agent-mcp-delivery` crate (`DKotsyuba/agent-mcp-libs`, pinned by commit). `self-install` and `releases use` accept only a bundle matching `agent-quota`, the running binary's target (`x86_64-unknown-linux-gnu` or `aarch64-apple-darwin`), and compatible `CURRENT_STATE_SCHEMA` (`1`); set executables to exact mode `0755`; and never recreate a missing lock automatically. Quota state lives outside `standalone/`, so binary rollback does not undo external effects or delete quota data.

## Existing installation: preflight and recovery

Installations created by earlier `agent-quota` releases continue to upgrade and roll back unchanged. `agent-mcp-delivery` refuses layout drift under `<home>/standalone/` instead of repairing it silently. Run delivery commands as the installation owner after stopping other installers:

- **`installation directory must be private (0700)`**: `<home>`, `standalone`, and `standalone/releases` must be owned by the installer with exact mode `0700`. Run `chmod 700` on the named directory and retry.
- **`existing installation lock missing`**: `standalone/install.lock` was deleted while releases remain. Verify no installer holds the old lock inode, then create a regular `0600` file at that path (legacy `0644` and `0600` locks are accepted and keep their inode). Never delete `install.lock` while an installation is in use.
- **`existing installation is missing current`**: the `current` symlink is missing while releases exist. Restore `current` as a relative symlink to the trusted last active release (`ln -sfn releases/VERSION standalone/current`) from deployment/state records, then retry.
- **`retained executable lacks owner read or execute permission`**: verify the retained binary against its trusted manifest, then restore `chmod 755` on it.
- **`current path does not match its release manifest`**, **`incompatible previous installation`**, or **`bundle does not match this product and installation target`**: the layout or bundle belongs to a different product, target, or incompatible schema. Use a separate home for a genuine identity change, or restore trusted release data if the inventory was altered.
- Interrupted installs may leave uniquely named temporary directories under `standalone/` or `<bin-dir>`. Inspect and remove them once installers have stopped. No launcher in `<bin-dir>` is replaced unless it carries `# agent-quota managed launcher v1`.

## CI, releases, notices, and family metadata

- **CI (`.github/workflows/ci.yml`)**: runs on Ubuntu 24.04 x86-64 only (`check` with `cargo-nextest 0.9.149`, `dependencies` with `cargo-deny 0.20.2`, and `package` on `main` pushes or manual dispatch archiving a 7-day candidate artifact without publishing).
- **Releases (`.github/workflows/release.yml`)**: triggered by `v*.*.*` tags on Ubuntu 24.04 x86-64. Source checks and payload build run in parallel; `publish` requires both, environment approval, `cargo-deny`, `THIRD_PARTY_NOTICES` parity, zero incomplete tool stubs, and acceptance tests (`protocol::`, `assets::`, `collectors::`, `service::`) executed against the exact shipped binary bytes. Version preparation uses `cargo xtask release prepare VERSION --apply` (dry-run by default; never commits, tags, or pushes).
- **Third-party notices**: `LICENSE` is this repository's MIT license. `THIRD_PARTY_NOTICES` is generated deterministically from the locked dependency set (`cargo xtask notices`; `cargo xtask notices --check` and `cargo xtask check` fail on drift, missing license text, or non-registry crates outside policy). Both files ship alongside the strict two-file bundle in GitHub Releases and are listed in `SHA256SUMS`.
- **Family manifest and template updates**: root `family.toml` records product identity, standard/profile versions, supported MCP protocol revisions, target/host qualification, and `release.enabled`; `.family/origin.json` and `.family/baseline/` retain template provenance and unmodified baseline files for read-only three-way update plans (`cargo xtask template diff --from <checkout>` and `cargo xtask template upgrade --dry-run --from <checkout>`). Apply template updates through normal Git review; builds have no live dependency on the template repository.
