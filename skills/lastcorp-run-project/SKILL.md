---
name: lastcorp-run-project
description: "Launch or resume a LastCorp agent directly on a Shipyard project and read its conversation, outcome, and next decision."
---

# Run project

1. Run `lastcorp project list` and match the user's project to a single `yard/slug`. Use `lastcorp project show "$project"` to read the current session and conversation.
2. For a new session, use `lastcorp project launch "$project" "$brief"`. For an existing conversation, use `lastcorp project resume "$project" "$brief"` and refer to the last handoff. The brief should name the outcome and immediate question.
3. Check `lastcorp project show "$project"` again. Report who handled the turn, the result, and any next decision with the project key. A project without a registered lead routes to the CEO.
4. A project session uses the read-only agent router. Verify tangible work on the actual product surface when the reply proposes a future change. If the session is awaiting the CEO, follow the project conflict workflow.
