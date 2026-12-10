---
name: agent-quota
description: Agent Quota tells you how much usage limit each AI provider and model has left, when it resets, and which provider to prefer right now. Check it before delegating large work, not to start agents.
---

# Agent Quota

Agent Quota watches the usage limits of the AI providers your owner pays for
(Claude, Codex, GLM, OpenCode and others) and turns them into simple advice:
how much is left, how fast it is being spent and which provider to use next.

## Why use it

- You are about to delegate a lot of work and must not exhaust a provider.
- An agent failed on a limit and you need to know when it comes back.
- Several providers can do the job and you want the one with spare capacity.
- Your owner has asked to save one provider and spend another.

## What you get

- Remaining share of each limit window and when it resets.
- A forecast: whether the limit runs out before reset at the current pace.
- An order of providers from "spend freely" to "save", including owner choices.
- Warnings such as a logged-out account.

## When not to use it

- Starting agents: use Agent Run (it also respects Quota's advice at start).
- Measuring how fast a model answers: that is not quota.

## Start here

`get_capacity` gives the provider order; `get_quota` gives details per account.
A short quota line is often already added to your prompt.
