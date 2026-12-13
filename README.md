# Agent Quota

AI coding subscriptions come with rolling hourly, weekly, and monthly limits that are easy
to hit mid-task while paid capacity on another provider expires unused. Agent Quota watches
your provider limits in the background and tells both you and your coding agents which
subscription has room to spare right now—without spending model turns just to check limits.

## What you can do

- **Pick the right provider first**: see whether each subscription should be spent before
  reset, used steadily, or conserved so work does not stall.
- **Catch limit and login problems early**: get clear warnings when an account is running
  low, burning faster than its reset cycle, or logged out.
- **Keep credentials and personal plans private**: keep tokens out of configuration files,
  and track personal subscriptions for yourself without offering them to agents.
- **Override when priorities change**: temporarily favor or pause a provider, reserve part
  of a shared Claude plan for your own sessions, and record monthly plan costs.

## Quick start

Prebuilt binaries ship for **Linux x86-64** (macOS arm64 is an unqualified source build; see
[platform support](docs/setup-and-delivery.md#platform-support-and-limits)). Requires `bash`, `curl`, and `sha256sum`/`shasum`:

```bash
curl -fsSL https://github.com/DKotsyuba/agent-quota/releases/download/v0.5.4/install.sh | bash -s -- --version 0.5.4 --repo DKotsyuba/agent-quota
"$HOME/.local/bin/agent-quota" --version
```

The check prints `agent-quota 0.5.4`. Follow the [setup guide](docs/setup-and-delivery.md)
and [configuration guide](docs/configuration.md) to configure accounts and start the service.

## How it fits

Suppose you pay for Claude, Codex, GLM, and OpenCode Go and run several coding agents in
parallel. Mid-week, GLM still has most of its weekly allowance left and resets in two days,
while Claude is down to its last few percent. Agent Quota surfaces that balance automatically—as
a short prompt note in Claude Code or Codex, through read-only MCP tools, or in local
dashboards—so agents spend the spare GLM quota first and leave your Claude headroom untouched.

Agent Quota focuses strictly on tracking limits and advising on capacity. It pairs with Agent Run
for launches, works with Claude Code and Codex via hooks and [the agent skill](skills/agent-quota/SKILL.md), and feeds local dashboards.

## Documentation

- [Documentation index](docs/index.md) — full map of guides, contracts, and runbooks
- [Setup, platform support, and delivery](docs/setup-and-delivery.md) — service setup, Linux/macOS support, packaging, and recovery
- [Configuration](docs/configuration.md) — accounts, credential references, reserves, and renewal options
- [CLI, MCP tools, and host hooks](docs/cli-and-hooks.md) — commands, MCP tools, and Claude Code / Codex hooks
- [Local API](docs/api.md) — local Unix socket contract, pace reads, owner controls, and credit redemption
- [Architecture](docs/architecture.md) and [Agent Run integration](docs/quota-integration.md) — internals and product boundary
- [Linux credential-owner collection](docs/linux-owner-collection.md) — optional multi-user systemd setup
- [Agent instructions](AGENTS.md) and [Security boundary](SECURITY.md) — contributor guide and trust model
