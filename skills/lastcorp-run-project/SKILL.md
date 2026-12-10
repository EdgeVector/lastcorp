---
name: lastcorp-run-project
description: "Launch a read-only project conversation or an explicitly requested capable Codex agent on a Shipyard project, then inspect its observed result."
---

# Run project

1. Run `lastcorp project list` and match the user's project to a single `yard/slug`. Use `lastcorp project show "$project"` to read the current session and conversation.
2. For advice or review, use `lastcorp project launch "$project" "$brief"`, or `lastcorp project resume "$project" "$brief"` for an existing conversation. These commands use the read-only agent router; a project without a registered lead routes to the CEO. The brief should name the outcome and immediate question.
3. When the user requests execution, use the capable runner with a new agent ID and an existing isolated workspace you own:

   ```bash
   lastcorp project launch "$project" "$brief" \
     --runtime --workspace "$owned_worktree" --agent "$lead_id"
   ```

   This invokes the real Codex CLI with shell/file tools and scoped LastCorp management tools. It requires existing Codex authorization. The agent can create children, message them, manage work and checkpoint/wait; children share its workspace and remaining turn budget. Coordinate edits and honor repository instructions and existing merge/release gates. A workspace is not an operating-system sandbox. Browser control and shared Brain execution are not integrated into this first runner. The skill grants no additional permissions.
4. Read `lastcorp agent inspect "$lead_id"` after runtime execution and `lastcorp project show "$project"` for the project receipt/conversation. Report the project key, agent, actual operation and observation, unfinished work and next decision. Verify tangible changes on the authorized product surface; a model reply, source fix or merged PR alone does not establish a delivered outcome. If the project is awaiting the CEO, follow the project conflict workflow.
5. For management-only operations, `lastcorp agent manage --agent "$lead_id" --workspace "$owned_worktree"` accepts newline JSON requests (`request_id`, `operation`, `arguments`) through the native authenticated transport without calling a model. Its child creation leaves children ready without executing them. The CI operation capture covers management calls and readback, not Codex execution or delegated delivery. After managed records exist, retain LastCorp 0.5.34 or later so legacy loops continue to leave them alone.
