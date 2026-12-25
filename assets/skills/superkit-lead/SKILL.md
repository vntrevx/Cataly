---
name: superkit-lead
description: Choose and dispatch a Superkit workflow when coordinating substantive authorized work in a Cataly lane.
---

# Choose a Superkit workflow for a lane

Set `workflow` on `work.open` or `work.send` when the owner asks for a method or the task benefits from one. Otherwise leave it out. Quoting a keyword in the brief does not select a method.

- `super` chooses a procedure; `super-plan`, `super-run`, `super-research` and `super-graph` select one directly.
- `superstack` routes this turn, `orchestrate` coordinates implementation, `workflowz` batches independent work and `jevify` judges against a rubric. These are keywords, not slash commands.

The owner manages loading with `/superkit status`, `/superkit on` or `/superkit off` in the relay. Changes apply to new or restarted sessions.
