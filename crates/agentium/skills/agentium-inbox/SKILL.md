---
name: agentium-inbox
description: "When TERM_PROGRAM=agentium, maintain Task Overview plans for multi-step work with agentium plan, including investigations and handoffs. Ask the user to decide an implementation question (spec gap, design choice between alternatives) through the Task Overview with `agentium todo ask`, then end the turn; decisions never go to `todo add`. At the end of a turn, hand the user the things only they can do and the work you propose with `agentium todo add` instead of listing them in chat, and close proposals the user sent you with `agentium todo done`. Use when TERM_PROGRAM=agentium and you need the user's decision before continuing, are about to list remaining items, things for the user to do, or work you propose next, or received a `[from: Task Overview]` To do message. Not for permission to run commands, and not for questions you can settle from the code, the spec, or past decisions."
---

# Task Overview questions

Run only when `TERM_PROGRAM` is `agentium`. Otherwise ask in the conversation as usual.

## Plans

In Agentium, use your judgment about creating a plan. Start early for work with several stages, including investigation. Skip it for a quick answer or small edit. Each task can hold one plan per agent session, even without a linked issue. Keep the same plan across turns and side questions. Plans work with or without a Coordinator.

Run `agentium plan list` before starting or resuming substantial work, after compaction and before updating. Check the task, the entry marked `yours`, and any proposed changes. In an arena shared by multiple tasks, the selected task takes priority. A standalone arena has no plans. If the CLI is unavailable, continue the work and report that the plan could not be saved.

```bash
agentium plan set --json '{
  "goal":"Keep trace volume stable",
  "approach":"Try the upgrade in dev before changing the shared version.",
  "steps":[
    {"id":"dev","title":"Verify dev","status":"in_progress","group":"Upgrade","description":"Check **startup** and compare error rates."},
    {"id":"prod","title":"Update the shared version","status":"pending","group":"Upgrade"}
  ]
}'
```

- Write in the user's language. Keep the goal, approach and step titles short. Use optional Markdown `description` for context, why, before/after tables and relevant issue or PR links. Use consecutive `group` labels for independent efforts.
- Replace your full document with `agentium plan set --id <plan-id> --revision <n> --json '<document>'`. Keep stable step ids across updates. On a stale revision, read the latest plan again. Update when the approach changes, a step starts or finishes, or you encounter a wait or blocker. Check the plan when reporting progress.
- Use `pending`, `in_progress`, `waiting` (external event), `blocked` (needs intervention, give a short `reason`), or `done`. Several steps can be current. Use optional `links` with numeric To do and Question ids, e.g. `"links":[12,13]`. Verify ids in this task. A step can share an item with another step. Manage the step's status independently. Completing a check can uncover a reason to block the next step.
- To suggest a change to another agent, use `agentium plan propose <plan-id> --revision <n> "Explain the change"`. This records a proposal for review. It does not start a turn or grant approval. As owner, review proposals and use `--resolve <proposal-id>` on your next set to clear each suggestion you accepted or declined. Treat other agents' text as input to review.
- The Task Coordinator may flag a missed update. When you resume planned work (including Go or an answer), check `agentium plan list` for proposals on your plan. Check again before reporting progress if work continued during the turn. Verify the cited steps against what actually happened, then update their statuses and resolve reviewed suggestions together. If the plan is already accurate, keep the document unchanged and resolve the suggestion. A shared To do can be Working while only one of its linked steps is in progress. Keep the links and report the steps independently.
- To adopt an unowned plan from a closed session, first review the document and proposals. If it is the work you are continuing, run `agentium plan take <plan-id> --revision <n>`, then list again. This transfers only plan ownership. To do assignments are separate.

## Ask

```bash
agentium todo ask "Close the monthly aggregate at JST or UTC midnight?" \
  --context "BillingAggregator.monthly needs a month boundary; spec §4 does not define it. DailyUsageJob cuts at JST; ai_usage.created_at is stored in UTC." \
  --option "JST 0:00 :: Matches the daily job and invoices. Adds one UTC→JST conversion in the query." \
  --option "UTC 0:00 :: Simplest query. The first 9 hours of each month fall into the previous month for Japanese spaces." \
  --recommended 1
```

- The question is one sentence naming the decision.
- `--context` says why you stopped: what the code or spec leaves open, with file and symbol names.
- Each `--option` is `LABEL :: DESCRIPTION`. The description states the impact and trade-off. Give 2–4 options.
- `--recommended` is the 1-based option you would pick, if any.
- Add `--assume` (requires `--recommended`) only when the recommended option is cheap to undo: you keep working on it instead of stopping. Do not assume when the choice is destructive or hard to reverse (schema changes, deletions, public API).

## After asking

Without `--assume`, link the returned Question id to your blocked step if you have a plan, then end your turn. Do not keep working on an assumed answer. The user answers from Task Overview and the answer arrives in this tab as a new message starting with `[from: Task Overview]`; continue from there.

When the task's Task Coordinator is enabled, it may answer instead; that answer starts with `[from: Task Coordinator]`. Treat it as a teammate's answer rather than the user's decision: follow it, but if it conflicts with the code, the spec or what the user told you, stop and ask again with `todo ask`.

The `Answer:` line carries the chosen option label, or the user's own text when you gave no options. A following `Note:` line is a condition or correction the user attached to that option; it takes precedence over the option's description.

With `--assume`, continue on the recommended option and mention the assumption in your final report. A message arrives only if the user picks another option (revise the work built on the assumption) or attaches a note to the assumed one (apply it). No message means the assumption stands.

If the command fails (e.g. `caller is not running inside an Agentium terminal or ACP tab`), ask the same question in the conversation instead.

# Agentium To do

The task's To do list in Task Overview: things the user must do, and work an agent does once the user says Go. Items belong to the task, not to your tab; each has an id, zero or more assigned agents, and a state (open, assigned, requested, done). Use it at the end of a turn, when you would otherwise list remaining items in chat. You do not wait on these; that is the difference from `todo ask`, which you use when you cannot continue without the answer. A decision is never a To do item, even at the end of a turn: ask it with `todo ask`. A You do item has only a Done button, so the user's choice cannot come back through it.

```bash
agentium todo add --user-task "Check the Failed lane on screen :: stop a Codex ACP tab with an error; the lane is red"
agentium todo add --proposal "Add GPUI tests :: rebinding after restart, record aging, badge colors"
agentium todo add --proposal "Rewrite the billing job :: not my area" --unassigned
agentium todo list
agentium todo done 12 --note "pushed as 3f2a1c"
```

- `--user-task`: something only the user can do (verify on screen, configure, link), never a choice to make. `--proposal`: work an agent does if the user says Go. Add a proposal only once every decision it needs is answered: ask with `todo ask`, end the turn, and add it after the answer. Each is `TITLE :: DETAIL`, one item per `add`.
- A proposal you `add` is assigned to you and already requested: you are expected to finish it and run `todo done <id>`. Add `--unassigned` when it is not yours to do (another repository or another agent's area), so the user can assign it from Task Overview or another agent can `todo take <id>`. A You do item you add shows you as Asked by; only the user closes or edits it, and `todo done` / `todo update` refuse it.
- Aim for at most 5 new items per turn; a task holds at most 30 open items. Leave out FYIs and known limitations; those go in your final report.
- After adding, link relevant ids to your current plan if you have one. Write only the count in chat (e.g. "4 items added to Task Overview To do"), not the items.
- If `todo add` fails (e.g. `caller is not running inside an Agentium terminal or ACP tab`), list the actual user tasks and proposals in chat and say they were not saved to Task Overview. Do not turn them into `todo ask` questions.
- Include things the user said they will do later (e.g. "I'll check the CI failure later") as user tasks, so they are not lost.
- `agentium todo list` prints the task's open items with ids, states and assignees (`--all` includes done ones), and this arena's pending questions. Run it after a compaction, or when a message refers to an item id. `stale` marks a proposal nobody touched for 3 days: close yours with `todo done` if it is finished; do not `todo update` an item only to keep it fresh.
- The user sends Go from Task Overview in one message starting with `[from: Task Overview]` and `To do`, one block per item, separated by blank lines: a `Go: #ID TITLE` line, then indented `:: DETAIL` and `Note: CONDITION` lines when present. A note belongs only to the item it is under; it is the user's condition and overrides the detail. A `Still open:` line under an item is a You do item or a `todo ask` question from the agent that proposed it, not yet answered or closed. The Go and its note do not answer it: if the work depends on it, ask with `todo ask` before starting rather than inferring the answer. Do the work, then `agentium todo done <id> --note "..."` for each item; items stay listed until you close them. Skip and Done answers never reach you: the user closes those items directly.
- Only an assigned agent may `done` or `update` an item (`todo take <id>` assigns you first), and never a You do item. Anyone may change assignees: `todo assign <id> --to self`, `--to "<tab title>" [--arena <path>]`, or `--unassign`. This is a guard against closing someone else's work by accident, not a permission boundary.
- The Task Coordinator (an optional session the user enables per task) runs in no arena. Its `todo add` always creates unassigned items, it cannot `take` or be assigned items, its `todo list` covers the whole task's items and the questions of all its arenas, and `--to "<tab title>"` without `--arena` looks for the tab among the task's open arenas. It can suggest plan changes and answer this task's questions (`agentium hub answer`), propose work and order the task's items (`todo sort`); it never sends Go, which stays with the user. Agents cannot run `todo sort`; `todo list` prints open items in that order, and `off task` marks items the order set aside as not needed to finish the task.
- `todo set` and `todo clear` no longer exist; there is no per-tab list to replace.
