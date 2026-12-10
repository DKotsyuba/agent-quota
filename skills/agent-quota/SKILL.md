---
name: agent-quota
description: Agent Quota collects provider quota observations and serves stored usage windows, forecasts and advice. Use it to check how much capacity a provider account or model has left before delegating, not to start agents.
---

# Agent Quota

## What it is

A resident service with its own local database that collects provider quota
observations, computes forecasts and advice from them and serves the results
through a local API, a CLI and a stdio MCP server.

## What it lets an agent do

- Read stored quota metrics and advice, optionally narrowed to an account or
  model (`get_quota`).
- Check product identity and release qualification (`get_status`).
- Run a doctor that reports the frontend and the service separately.
- For operators: export and verify the bundled collector scripts and wire the
  service to credential references.

## Problems it solves

- Provider windows and resets are visible in one place, so delegation can avoid
  an exhausted account or model.
- Collection and forecasting live in a dedicated service rather than inside the
  agent supervisor.

## Boundaries

- Reading never contacts a provider; results are what the collectors last stored,
  so they can be stale.
- Quota reports capacity; it does not start agents or choose a provider. Agent
  Run reads its snapshots for `limits` and routing advice and still starts agents
  when Quota is unavailable (quota unknown).
- Native quota failures are not reported back to Quota.
- Performance of models (speed, time to first token) is Agent Stats.
- Automatic Bridge notifications are not implemented.

## How to reach it

MCP server `agent-quota` (`agent-quota mcp`) or the `agent-quota` CLI, against a
local socket. Narrow the scope if a result exceeds the text budget. Live details
live in the MCP tool descriptions, the local API document and agent-memory notes.
