---
name: lastcorp-resolve-project-conflict
description: "Escalate incompatible Shipyard projects to LastCorp's CEO and verify the CEO's decision before resuming a project."
---

# Resolve project conflict

Resolve both projects to exact `yard/slug` keys using `lastcorp project list`. Read their current scopes and handoffs with `lastcorp project show "$project"` and the corresponding command for the other project.

Use `lastcorp project conflict "$project" "$other_project" "$evidence"` with the concrete point of conflict and the decision needed. This pauses project sessions and routes the conflict to the CEO. Run `lastcorp project resolve "$project"` to ask the CEO to resolve it, then read the project conversation. If the CEO needs a Founder decision, capture that decision in a new resolution turn before resuming. Keep the outcome on the project conversation and refer to both project keys.
