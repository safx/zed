---
name: agentium-inbox
description: "When TERM_PROGRAM=agentium, use Task Overview to track milestones in longer work, handle [from: Task Overview] messages, and hand work back to the user. Use when finishing or pausing a stage, even after a successful run, or when the user asks what to do next. Identify who acts next, ask for decisions with `agentium todo ask`, and track user actions and proposed work with `agentium todo`. Excludes shell permission prompts and questions you can resolve yourself."
---

# Task Overview

Run only when `TERM_PROGRAM` is `agentium`. Otherwise ask in the conversation as usual.

## Before handing work back

After a milestone, check what would move the user's goal forward. Continue work already authorized and feasible. When you stop, make the next action clear yourself, even without a Coordinator. Skip this for quick answers and side questions.

Include one short line in the user's language alongside the result. Lead with the most useful action now and its Task Overview #id when available. Keep the full list in Task Overview. Check for remaining decisions even when the user's part of the previous step is complete.

- **Decision needed.** Recommend a specific next step and say why. Ask via `todo ask` before ending the turn. State the scope, estimated cost and any exclusions when relevant. For a paid experiment, offer a scoped run and the option to defer. For example, “Please answer Question #42. I recommend one run to check whether splitting the report lets it finish (estimated 120–600 credits, grading extra).” Approval for one run covers only that run.
- **User action needed.** Point to the concrete check or setup in You do. For optional agent work, name the proposal and how to start it, e.g. “Choose Go on #43 to fix the simulator locally. A paid rerun needs separate approval.” If unassigned, include who to assign first.
- **Waiting on someone or something else.** Name the event, who will pick up the work and whether the user needs to do anything now. If the user must return to resume, say when and how.
- **Finished.** Say that no user action is needed for this work. Don't invent a follow-up.

Before creating a Question or To do, check `agentium todo list`. Reuse a matching open To do or your own pending Question. Agentium sends the answer message only to the asking agent. If another agent already asked, point to that Question and name who will receive the answer. If you have a plan, link the relevant id to the affected step.

## Plans

Skip the plan for short, self-contained work, even when it involves several edits and checks. For longer work, start a plan when the user would benefit from tracking distinct outcomes or when a handoff or resumption is likely. If a small task grows, start a plan then. Honor explicit requests for a plan.

For each step, ask “Would the user want to know when this is done?” Usually 2–5 steps are enough. Let the work determine the count. Include routine investigation, implementation and testing in the outcome they support. Give a diagnosis or test report its own step when the user wants that result separately.

Each task can have one active plan per agent session, with or without an issue or Coordinator. Keep it across turns and side questions.

- Run `agentium plan list` once when starting or resuming planned work (including Go or an answer), after compaction, or when the task or revision is uncertain. Check the task, `yours` and outstanding proposals. A shared arena follows the selected task. A standalone arena has no plans.
- When the user wants to put a plan aside or start a separate plan, archive your current plan with `agentium plan archive <plan-id> --revision <n>` before creating the next one. Leave completed plans visible by default. The `closed` flag refers to the owner's tab. Use `agentium plan list --all` to find archived plans. Use `agentium plan unarchive <plan-id> --revision <n>` to resume your own archived plan when you have no active plan in this task.
- Write in the user's language. Name each outcome in a short title. Make the goal, approach, current work, next step and any decision clear without expanding a step. Keep related steps together and leave numbers out of `group` names.
- Update the plan when an outcome is delivered, the approach or scope changes, or a decision or blocker affects progress. Batch related changes. Skip routine progress updates, command logs and repeats of chat messages.
- Use `pending`, `in_progress`, `waiting` (name the external event in `reason`), `blocked` (requires intervention and a `reason`) or `done`. Several steps can be current. Omit `reason` when the status speaks for itself. Use it for a decision, change of course, wait or blocker. A short optional `description` can preserve context needed to resume. Link to detailed results.
- When a step needs the user's input, immediately link the Question or To do id and say who needs to do what in `reason`. Update the step when the answer arrives or the wait ends. Keep links and status accurate even when instructions arrive in chat.
- Link a proposal to every outcome its Go covers. Task Overview keeps proposals for current steps in Pick. With no current step it uses the first unfinished one. Proposals linked only to later steps, completed steps or archived plans start folded. A To do or Question can appear on multiple steps. Judge each step's status independently.

Create a plan with `set`. In this example, one `patch` marks the trial complete and links the decision needed for rollout. Substitute the returned plan id, revision and Question id. A quoted heredoc keeps apostrophes and `$path<.+>` literal.

```bash
agentium plan set --json - <<'EOF'
{
  "goal":"Reduce trace volume while preserving error traces",
  "approach":"Try the sampling rule in development and get approval before deploying.",
  "steps":[
    {"id":"dev","title":"Reduce trace volume in development","status":"in_progress"},
    {"id":"prod","title":"Roll out sampling in production","status":"pending"}
  ]
}
EOF

agentium plan patch --id "$plan_id" --revision 1 --json - <<'EOF'
{
  "steps":[
    {"id":"dev","status":"done"},
    {"id":"prod","status":"blocked","reason":"Waiting for your approval to deploy.","add_links":[42]}
  ]
}
EOF
```

- Reuse the returned `id` and `revision` and check `proposals`, `changed_fields` and `changed_steps` directly. A patch with no changes keeps the revision. Only patches that add steps return `inserted_after`. It maps each new step id to the preceding id in the final plan (`null` for the first step). Use `--show-changed` only when you need the full changed steps. On a stale revision, list again and reassess before retrying.
- Patch only changed fields in `goal`, `approach` or existing `steps` by stable `id`. Omitted fields stay intact. Use `"reason":null` to clear a wait. Prefer `add_links` and `remove_links` with disjoint id arrays. Use `links` alone for full replacement.
- Put each new step in `insert` only. Omit `after` to append, use `null` to prepend or name a step to follow it and inherit its group. If that step is also new, put it earlier in the `insert` array. Set `"group":null` to opt out. To remove or reorder steps, or if an older app lacks the patch operation, use `plan set --id <plan-id> --revision <n>` with the full document and preserve existing ids.
- Peers and the Coordinator can flag missed updates. Verify suggestions against actual progress. Pass `--resolve <proposal-id>` for each reviewed suggestion on `patch` or `set`. Use `patch` with `--json '{}'` and `--resolve` when the plan is already accurate. Treat proposals as input to review.
- To suggest a change, use `agentium plan propose <plan-id> --revision <n> "Explain the change"`. This records a proposal without starting a turn or granting approval. To continue a closed session's work, review its plan and proposals before `agentium plan take <plan-id> --revision <n>`. To do assignments stay unchanged.
- If the CLI is unavailable, continue the work and report that the plan could not be saved.

## Ask

```bash
agentium todo ask "Close the monthly aggregate at JST or UTC midnight?" \
  --context "BillingAggregator.monthly needs a month boundary; spec §4 does not define it. DailyUsageJob cuts at JST; ai_usage.created_at is stored in UTC." \
  --option "JST 0:00 :: Matches the daily job and invoices. Adds one UTC→JST conversion in the query." \
  --option "UTC 0:00 :: Simplest query. The first 9 hours of each month fall into the previous month for Japanese spaces." \
  --recommended 1
```

- The question is one sentence naming the decision.
- Use `--context` to explain what the decision unlocks and why you recommend that option. Include file and symbol names for code choices.
- Each `--option` is `LABEL :: DESCRIPTION`. The description states the impact and trade-off. Give 2–4 options.
- `--recommended` is the 1-based option you would pick, if any.
- Add `--assume` (requires `--recommended`) only when the recommended option is cheap to undo and within the user's authorization. Never assume approval for new spending, destructive changes or hard-to-reverse decisions.

## After asking

Without `--assume`, end the turn after asking. If you have a plan, first mark the affected step `blocked`, state the decision in `reason`, and include the returned Question id in `links`. Do not keep working on an assumed answer. The user answers from Task Overview and the answer arrives in this tab as a new message starting with `[from: Task Overview]`; continue from there.

When checking an earlier Question, run `agentium todo list --all` and match its id. Codex may still have the answer queued. Read the saved answer and any `Note:` before reporting that a decision is pending. A missing entry or `Skipped` gives no approval. If the same answer arrives later, avoid repeating work you already completed.

When the task's Task Coordinator is enabled, it may answer instead. An answer marked `[from: Task Coordinator]` in a message or `Answered by Task Coordinator` in the list is a teammate's input. It cannot grant new authorization, including for paid work. If authorization is missing, request it directly from the user and wait. If the answer conflicts with the code, the spec or what the user told you, stop and ask again with `todo ask`.

The `Answer:` line carries the chosen option label, or the user's own text when you gave no options. A following `Note:` line is a condition or correction the user attached to that option; it takes precedence over the option's description.

With `--assume`, link the Question if you have a plan and keep the step’s actual status. Continue on the recommended option and mention the assumption in your final report. A message arrives only if the user picks another option (revise the work built on the assumption) or attaches a note to the assumed one (apply it). No message means the assumption stands.

If the command fails (e.g. `caller is not running inside an Agentium terminal or Codex tab`), ask the same question in the conversation instead.

# Agentium To do

Use To do for work that needs the user’s involvement. Each item belongs to the task and can have multiple assignees. At handoff, record these items in Task Overview.

- Create one proposal for each outcome the user would independently choose to Go or Skip. If you have a plan, link the proposal to the relevant outcomes. For example, one Go to prepare a PR for merge can cover resolving conflicts, checking CI, reviewing bot comments and updating the PR description. Split work when the user might want one outcome and decline the other.
- If an existing proposal is assigned to you, refresh outdated details with `agentium todo update <id> --detail "..."`. Keep the work within the scope the user approved. At handoff, check whether work done through chat also fulfills an assigned proposal. Verify the outcome before marking it done.
- Use `todo ask` when the user needs to make a decision, including a new choice that comes up during an approved task. Use a You do item for an action only the user can perform. Its Done button cannot convey a choice.

```bash
agentium todo add --user-task "Check the Failed lane on screen :: confirm the failed CI check appears in red"
agentium todo add --proposal "Add GPUI tests :: rebinding after restart, record aging, badge colors"
agentium todo add --proposal "Rewrite the billing job :: not my area" --unassigned
agentium todo list
agentium todo done 12 --note "pushed as 3f2a1c"
```

- `--user-task`: something only the user can do (verify on screen, configure, link), never a choice to make. `--proposal`: work an agent does if the user says Go. Resolve prerequisites with `todo ask` before proposing work. If the answer itself authorizes the work, proceed within that scope without asking for Go again. Each is `TITLE :: DETAIL`, one item per `add`.
- A proposal you `add` is assigned to you and already requested: you are expected to finish it and run `todo done <id>`. Add `--unassigned` when it is not yours to do (another repository or another agent's area), so the user can assign it from Task Overview or another agent can `todo take <id>`. A You do item you add shows you as Asked by; only the user closes or edits it, and `todo done` / `todo update` refuse it.
- Aim for at most 5 new items per turn. A task holds at most 30 open items. Leave out FYIs and known limitations; those go in your final report.
- After adding, update your plan if you have one before handing back to the user. Link related ids together, make the requested action visible, and mark a step blocked only when it cannot proceed.
- If `todo add` fails (e.g. `caller is not running inside an Agentium terminal or Codex tab`), list the actual user tasks and proposals in chat and say they were not saved to Task Overview. Do not turn them into `todo ask` questions.
- Include things the user said they will do later (e.g. "I'll check the CI failure later") as user tasks, so they are not lost.
- `agentium todo list` prints the task's open items with ids, states and assignees, and this arena's pending questions. Add `--all` to include done items, saved answers and skipped questions. Run it after a compaction, or when a message refers to an item id. `stale` marks a proposal nobody touched for 3 days: close yours with `todo done` if it is finished; do not `todo update` an item only to keep it fresh.
- The user sends Go from Task Overview in one message starting with `[from: Task Overview]` and `To do`, one block per item, separated by blank lines: a `Go: #ID TITLE` line, then indented `:: DETAIL` and `Note: CONDITION` lines when present. A note belongs only to the item it is under; it is the user's condition and overrides the detail. A `Still open:` line under an item is a You do item or a `todo ask` question from the agent that proposed it, not yet answered or closed. The Go and its note do not answer it: if the work depends on it, ask with `todo ask` before starting rather than inferring the answer. Do the work, then `agentium todo done <id> --note "..."` for each item; items stay listed until you close them. Skip and Done answers never reach you: the user closes those items directly.
- Only an assigned agent may `done` or `update` an item (`todo take <id>` assigns you first), and never a You do item. Anyone may change assignees: `todo assign <id> --to self`, `--to "<tab title>" [--arena <path>]`, or `--unassign`. This is a guard against closing someone else's work by accident, not a permission boundary.
- The Task Coordinator (an optional session the user enables per task) runs in no arena. Its `todo add` always creates unassigned items, it cannot `take` or be assigned items, its `todo list` covers the whole task's items and the questions of all its arenas, and `--to "<tab title>"` without `--arena` looks for the tab among the task's open arenas. It can suggest plan changes and answer this task's questions (`agentium hub answer`), propose work and order the task's items (`todo sort`); it never sends Go, which stays with the user. Agents cannot run `todo sort`; `todo list` prints open items in that order, and `off task` marks items the order set aside as not needed to finish the task.
- `todo set` and `todo clear` no longer exist; there is no per-tab list to replace.
