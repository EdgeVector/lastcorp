---
name: lastcorp-inspect-company
description: "Find out what LastCorp teammates are doing, inspect company health, and review verified work and merged pull requests."
---

# Inspect company

Run `lastcorp status` to see live company state and `lastcorp agents` to identify a teammate. Use `lastcorp shipped` for the chronological merge and audit feed. When the user needs the CEO's judgment, `lastcorp ask CEO "$question" --llm` requests a provider turn.

Distinguish a teammate's advice from observed facts. For a claim about a project, open the project history with `lastcorp project show "$project"`. For a claim that a defect is fixed on a deployed app, use the observed app behavior or its qualification record. A merged PR or green CI does not by itself verify the original symptom.

Inspect configured model tiers with `lastcorp router models`. Use model changes only for an explicit request and check the effective configuration afterwards.
