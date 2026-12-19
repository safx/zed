> [!IMPORTANT]
> Remove this line to confirm you've reviewed this PR before submitting.

# Agentium

A terminal application for parallel work with AI coding agents, powered by [Zed](https://zed.dev/) and built on [GPUI](../gpui/).

## Features

- **Multiple arenas** — create isolated arenas with independent pane layouts for each agent
- **Terminal** — integrated terminal with shell support
- **LSP** — language server support for Go to Definition, Find All References, etc.
- **Diff view** — view uncommitted changes (powered by `git_ui::ProjectDiff`)
- **Project search** — full-text search across the project
- **Git status** — view changed files grouped by Conflicts/Tracked/Untracked, with staging checkboxes, per-file diff stats (+N/-N lines), and click-to-open
- **Markdown preview** — preview markdown files side-by-side
- **File browser** — navigate project files with expand/collapse, open files for editing
- **Git graph** — visualize git commit history
- **Pane splitting** — split panes in any direction, drag and drop tabs between panes
- **PR tracking** — display every PR of the arena's branch (e.g. one to `develop` and one to `master`) with status icons (draft/open/merged/closed/conflicted) and base branch names, clickable to open in browser. GitHub repositories require the `gh` CLI. Backlog Git repositories (detected from the origin remote) require a Backlog API key registered with `agentium backlog login`; their PRs are discovered through Backlog issues — the issue key in the branch name (e.g. `PROJ-123/fix-thing`) or issues registered on a task containing the arena — and show open/merged/closed states (Backlog has no draft, review, or CI data)
- **CI status** — poll GitHub Actions check status per PR (GitHub PRs only) with adaptive intervals based on commit age (60s/180s/300s), show pass/fail/pending icons with rich tooltip showing individual check results
- **Task board** — the sidebar lists tasks one line each, with agent state dots and a To do count; each task bundles issues (GitHub and Backlog) and arenas (worktrees), so multi-repository work is grouped under one task. Arenas that belong to no task are listed below the tasks. Persisted to `~/Library/Application Support/Agentium/board.json`; closed worktrees reopen as arenas with one click from Task Overview. Issue titles/states are fetched via the `gh` CLI and the Backlog API (both optional)
- **Claude Code integration** — receive notifications when Claude Code finishes a task via hook-based IPC, fork sessions from tab context menu, display rate limit usage in sidebar
- **Session ↔ PR tracking** — persist a many-to-many mapping between Claude Code and Codex session IDs and PR numbers per project (`~/Library/Application Support/Agentium/pr.json`), queryable via CLI. PR numbers are GitHub or Backlog depending on the project's origin remote
- **Codex state** — managed Codex tabs use app server events for running, approval and completion indicators. Ordinary terminals use the Codex title spinner and `Action Required` text.
- **Running-command badge** — sidebar pill (theme-inverted white/black) shows the count of terminals in each arena currently running a command other than a coding agent (e.g. `cargo build`, `sleep 30`)

## Codex and Claude sessions

Choose **Codex** from the pane's **+** menu or press Cmd+T then O. Agentium starts the official Codex TUI and a dedicated `codex app-server` in the arena's terminal environment. Install `codex` on that PATH and sign in through Codex. The [protocol investigation](CODEX_APP_SERVER_PHASE0.md) used Codex 0.177.4. The Unix socket transport, permissions and queue APIs depend on the installed CLI version.

Agentium tracks the conversation selected by the TUI, including `/new`, `/resume` and `/fork`. To do assignments, questions and plans stay with the original conversation. Click a closed assignee to resume it in its recorded worktree. You can also reopen the session from its question number or completion row. Choose **Go** separately to send a request. **Resume Agent Session…** in the **+** menu searches Claude Code and Codex history across worktrees by title, path, provider or ID. An already open session gets focus.

Quit saves the titles and IDs of open Codex conversations and Claude Code sessions reported by hooks to `agent_sessions.json`. Reopening their arena shows sleeping tabs. Selecting a tab or using `tab send-message` starts the agent. **Codex may run its own previously queued messages immediately on resume.** Cmd+W stops the tab and removes it from this list. Saved conversations remain available through history. An empty new Codex tab has no restorable conversation and loses its assignments when closed.

The sidebar shows the percentage remaining in Codex's five-hour and weekly windows when available. Agentium reads limits at startup and processes updates from the TUI. Expired or missing windows show a dash. Purchased credits are separate. Approve or reject Codex requests in the TUI.

Starting `codex` inside a plain shell keeps the terminal title indicators. Use **Codex** or `tab new --type codex` for session tracking and message delivery through the app server.

### Using Agentium commands from Codex

On macOS the Codex sandbox can block access to Agentium's CLI socket. To opt in, create a named permission profile in your Codex configuration that permits the specific socket. This example assumes the network proxy is enabled and the profile inherits `:workspace`. Replace the home path with your own. Review the complete profile, including network rules, before enabling it.

```toml
[features]
network_proxy = true

[permissions.agentium]
extends = ":workspace"

[permissions.agentium.network]
enabled = true

[permissions.agentium.network.unix_sockets]
"/Users/YOUR_NAME/.local/share/agentium/agentium-cli.sock" = "allow"
```

Select the profile in Codex with `/permissions`, or set the following in Agentium's `~/.config/agentium/settings.json` before opening a new tab.

```json
{
  "agentium": {
    "codex_permission_profile": "agentium"
  }
}
```

Agentium checks that Codex allows the named profile for new conversations, including `/new`. Resumes and forks keep their permissions. Agentium leaves the Codex configuration unchanged.

## Experimental Codex ACP tabs

Choose **Codex (ACP)** from a pane's **+** menu to open a Codex conversation in that Arena's working directory. Each tab owns its connection and session. Tabs can move between panes in the same Arena, and closing a tab terminates its adapter process group.

Double-click a Codex (ACP) tab to rename it. Press Enter to save, or Escape to cancel; moving focus away also cancels the edit. Tab names must be nonempty, contain no control characters, and be unique within the Arena. The saved name is also the name used by CLI commands such as `tab send-message --title`.

Install the current adapter separately:

```sh
npm install -g @agentclientprotocol/codex-acp
```

With no configuration, Agentium launches `codex-acp` using the Arena's terminal environment and PATH. If needed, set an explicit command in Agentium's settings, normally `~/.config/agentium/settings.json` on macOS:

```json
{
  "agent_servers": {
    "codex-acp": {
      "type": "custom",
      "command": "/absolute/path/to/codex-acp",
      "args": [],
      "env": {}
    }
  }
}
```

The adapter includes a compatible Codex binary. It offers ChatGPT and API key authentication; `CODEX_API_KEY` or `OPENAI_API_KEY` can be supplied through the environment or the `env` setting. Approval and sandbox options come from the adapter's mode/config controls.

Review file changes in the conversation's edit cards or its review tab, which provides **Keep All** and **Reject All** controls. Editor inline review (`single_file_review`) is not provided in this first version.

Approval notifications can appear while another pane has focus, even when the Codex conversation remains visible.

ACP tabs left open at Quit are restored when you next open that worktree's Arena. Closing a tab with Cmd+W or closing its Arena removes it from automatic restoration; it does not delete the adapter's conversation history. Agentium stores session IDs and fixed tab names in `codex_acp_tabs.json` in its data directory. Pane layouts and other tabs are not restored; every Arena still opens an initial terminal. A failed restore keeps the tab and offers retry. A conversation interrupted by Quit may restore partial history or report a load error.

Choose **Resume Codex (ACP)…** from the same **+** menu (also available with Cmd+T) to search past conversations for the current worktree. The list shows titles and update times, newest first. Select a conversation to restore its history in a new tab; an existing tab in the same Arena is selected instead. Conversations already open in another Arena or reserved in saved restoration records cannot be opened twice. The adapter must support both session listing and history loading. If authentication is required, sign in using a new Codex (ACP) tab, then choose **Retry** in the history dialog.

The history list may include conversations created in Codex CLI. Agentium cannot detect whether another process currently has the same conversation open; avoid using the same conversation simultaneously from multiple processes. Resuming restores the conversation but does not automatically send a message or restart interrupted commands.

Dropping files from Finder onto the tab attaches them to the message: raster images (PNG, JPEG, GIF, WebP, BMP) become image attachments, other files and directories become `@` mentions. Pasting works the same way.

Edit and terminal cards start collapsed, including restored cards. Approval content remains visible. Set `agent.expand_edit_card` or `agent.expand_terminal_card` to `true` in Agentium settings to enable automatic expansion.

This feature is experimental. Automatic ACP Registry installation and remote Arenas are not available. If a directory's environment cannot be loaded, the tab shows a warning and the adapter uses the inherited environment. ACP processes receive `TERM_PROGRAM=agentium` and Agentium's `TERM_PROGRAM_VERSION`.

## Keyboard Shortcuts

| Shortcut | Action |
|---|---|
| `Cmd+1`...`Cmd+9` | Select task 1-9 and show its last active arena |
| `Cmd+↑` / `Cmd+↓` | Move the selected task up / down in the sidebar (in a terminal too, where `Shift+PageUp` / `Shift+PageDown` still scroll; not in an editor) |
| `Ctrl+[` / `Ctrl+]` | Previous / next pane |
| `Cmd+[` / `Cmd+]` | Previous / next tab |
| `Cmd+P` | File finder |
| `Cmd+W` | Close active tab |

## Claude Code Hook Setup

Add the following to your Claude Code `settings.json`:

```json
{
  "hooks": {
    "SessionStart": [{ "hooks": [{ "type": "command", "command": "agentium claude hook session-start" }] }],
    "SessionEnd": [{ "hooks": [{ "type": "command", "command": "agentium claude hook session-end" }] }],
    "Stop": [{ "hooks": [{ "type": "command", "command": "agentium claude hook stop" }] }],
    "Notification": [{ "matcher": "", "hooks": [{ "type": "command", "command": "agentium claude hook notification" }] }],
    "UserPromptSubmit": [{ "hooks": [{ "type": "command", "command": "agentium claude hook user-prompt-submit" }] }],
    "PermissionRequest": [{ "matcher": "*", "hooks": [{ "type": "command", "command": "agentium claude hook permission-request", "timeout": 86400 }] }],
    "PostToolUse": [{ "matcher": "*", "hooks": [{ "type": "command", "command": "agentium claude hook post-tool-use" }] }],
    "PostToolUseFailure": [{ "matcher": "*", "hooks": [{ "type": "command", "command": "agentium claude hook post-tool-use-failure" }] }]
  },
  "statusLine": "agentium claude statusline"
}
```

The `permission-request` hook stays running until the permission is answered, so it can be answered from the agent card’s status popover (Allow / Always allow / Deny) while Claude Code shows its own dialog in the terminal; whichever answer comes first wins. Its `timeout` must be long: when Claude Code cancels the hook (600 seconds by default), the status popover can no longer answer and only the terminal dialog remains.

Terminal tabs show dot indicators based on execution state:

- **Claude terminals**: green dot while a prompt is running, blue dot + blue pane border when completed
- **Unmanaged Codex terminals**: same dots, derived from the terminal title. Busy is reported once the spinner has run for 2 seconds so that the startup spin (MCP servers loading) does not count as a turn
- **Non-Claude task terminals**: green dot while running, blue dot on success, red dot on failure

Pressing any key while focused on a terminal clears its dot (and border). Opening an agent tab from Task Overview also clears its completion indicator.

## Task Overview

Task Overview is the column between the sidebar and the arena. It shows the selected task: its issues, agent plans, the task's coordinator control, arenas (name, branch and directory; click to switch, click the active name to rename, right-click for the arena menu, **+** to open the new-tab menu in that arena), closed worktrees, agent sessions, To do items, questions (above the To do items while one waits for an answer), and pull requests. An arena without a task gets an arena-scoped overview. Selecting a task in the sidebar returns the center to the arena last used for that task; switching arenas selects the task that contains the arena. The refresh button in a task's heading re-fetches its issues and pull requests through `gh` and the Backlog API, the same as `agentium task info --update`; it spins while fetching, and unavailable providers or failed fetches are listed under the heading until dismissed. The chevron in the heading hides the column for the selected task only; each task (and task-less arena) keeps its own shown/hidden state until Agentium quits, and opening an item or a To do badge shows the column again. Drag its right edge to resize it (double-click resets; the width is not persisted). The **+** on an arena row opens the new-tab menu beside the row and switches to that arena, so the tab lands there.

The sidebar shows one line per task. Left of its name, one dot shows the agent state that most needs you: waiting for permission (orange), then failed (red), completed (blue), running (green); its tooltip lists the states it hides. Right of the name are the task's status, a white dot while a non-agent process runs and a teal badge with the pending To do items and questions of that task. Hovering or clicking either dot lists the terminals in that state across all of the task's arenas, naming each one's arena when there are several. Clicking keeps the arena you are on; picking an entry opens it in its arena. There are no per-agent or per-arena rows under a task. Clicking a To do badge shows the task’s overview; there is no standalone To do tab or Inbox tab.

Keyboard shortcuts that create tabs (`Cmd+T`, `Cmd+Shift+T`, `Ctrl+~`) work while the overview column has focus and target the active arena.

A task can have a status, shown in the sidebar and beside the task's name in Task Overview, and chosen from **Status** in the task's right-click menu (**No Status** clears it). The statuses are listed in `board.json` and have no editor; edit them while Agentium is not running, since the app writes `board.json` from memory and would overwrite the change:

```json
"statuses": [
  { "name": "In Progress" },
  { "name": "WfR", "description": "Waiting for release. Propose nothing until it ships." }
],
```

A task names its status with `"status": "WfR"`. A status the list no longer has is cleared from its tasks when Agentium loads the board, so renaming one clears it from its tasks. The menu has no **Status** while the list is empty. The optional `description` is printed by `task info --status-description`, which the hub (*Limited auto*) reads and follows.

**Agents** lists the task's agent tabs, including unassigned ones, with name, model and status. Click the name to open a tab or the status button to see activity and permission responses. The Coordinator has its own tab.

The **To do** section is the task's own list (see *To do items* under *CLI*): choose Done / Go / Skip per item, add a note, and confirm with the button that appears above the list once something is chosen (`Cmd+Enter`): **Send** when only Go is chosen, **Close** when only Done or Skip is, **Apply** when both are. Go items stay listed as Requested until the assigned agent closes them with `todo done`. While the agent that received an item's Go is in a turn (running or asking for permission), the item's `#id` turns blue and it shows **Working**, every item of that Go at once, until the agent closes it or receives its next Go; items an agent added or took for itself never show it. When that agent's turn is cancelled or its session ends first, the item shows **Interrupted** until Go sends it again: Claude Code is seen stopping through its `caffeinate` child on macOS, 5 to 8 seconds late, and a Codex ACP tab at once. **Withdraw Request** on an item's right-click menu returns a requested proposal to Assigned without telling the agent. None of this survives a restart. Done and Skip close them at once and they move to the folded Done history, which is persisted. Choices and note drafts survive switching tasks. A closed assignee is restored from its row before sending. **Assign…** lists the task's open agent tabs and, below them, **New Claude Code** and **New Codex** for the item's arena (reopening it when closed), or one entry per arena of the task when the item has none; the chosen arena becomes the item's default, which "New Claude Code in another arena…" changes. The new tab is assigned as soon as its session is reported; the item shows the wait with Cancel, and an error with Dismiss when the tab closes first or no session arrives within 3 minutes. A Pick item's assignee row carries the session's status button, which opens its activity.

Use a Plan for the sequence of work and a proposal for each outcome the user can independently approve or skip. For example, preparing a PR for merge can be one proposal covering several steps. **Pick** shows proposals linked to any current step (in progress, waiting or blocked). Each active plan with no current step uses its first unfinished step. A shared proposal appears once. **Other proposals** shows unlinked titles when there is an active plan. Expand a title for details. Without an active plan, unlinked proposals keep their full cards.

**Working**, **Upcoming**, **Completed steps** and **Archived plans** start folded. Choosing Go or Skip keeps the card visible even if its group changes. Jumping from a Plan opens the target group. Folding leaves the sidebar count, assignments, and CLI order unchanged. Plan grouping works without a Coordinator and leaves Questions and You do items visible. The existing Stale and Off task groups still take precedence.

Inside **Off task**, working items and items linked to current Plan steps show full cards. Other items show one line with the title and actions. Expand a row, select an action or follow a link to the item to see its details.

The **Questions** section lists the `todo ask` questions of the task's agents, assigned or not, with answered ones folded.

PRs include cached entries for closed arenas and manually linked task PRs.

### Plans

When a task has plans, they appear just below its issues. Each plan shows one agent’s goal, approach and ordered steps, optionally grouped. The count is completed steps out of total steps. Expand a step for its Markdown explanation. Each completed step takes one line by default. Click its right-hand arrow to show the full title, explanation, reason and linked Questions and To do items. Collapse the plan to keep current steps, reasons and requests for your attention in view. **New** and **Updated** compare steps against the last expanded view. Changes use stable step ids. The plan keeps its fold setting across restarts.

Named groups open automatically for work in progress, linked **Working** items and unanswered Questions. When no work is running, the first unfinished step’s group opens too. Group headings show the step count, requests for you and waiting or blocked steps. Expanding the plan keeps the current steps, their reasons and requests for you visible, even in groups that start folded. Click a heading to show or hide the indented steps. Click a step title to see the details and all linked items. **Expand all** opens every group, step and proposal. **Reset view** restores the automatic layout. These choices last until you switch tasks.

A step can link to any number of Questions or To do items in its task. A person marks a You do item, a checklist marks agent work, and a question mark identifies a Question. Icons use the warning color for open user tasks and questions awaiting an answer. Click a link to go to the existing controls, including folded items. The icon beside the item jumps back to the step.

When several steps in one plan share an item, only one step shows its title and status. In progress takes priority, followed by Waiting or Blocked, then Pending, then Done. The first step in plan order wins a tie. Other steps show a clickable number. Hover over the number to see the title and status.

Bold text marks work in progress or ready for action. Waiting and future work uses regular text. Completed items and answered questions use muted text. A You do item stays in regular text while its step is pending and can remain bold after the step finishes. A requested proposal on a future step becomes bold when its agent starts working on it. Completing an item leaves the plan unchanged.

Each task can have one active plan per Claude Code session, Codex conversation or Codex ACP tab, with or without an issue or Coordinator. Plans survive closing the tab and reopening the app. A closed agent’s plan starts folded and another agent can adopt it after review. A resumed session keeps ownership until someone adopts its plan. Proposals from a peer or the Coordinator appear under **Proposed changes** at the bottom of the plan. Expand the heading to read them. Proposals do not send messages or start agent turns. Agentium stores plans, proposals and the last viewed documents in `plans.json` in its data directory. The [agentium-inbox skill](skills/agentium-inbox/SKILL.md) describes when to maintain plans.

Choose **Archive** on a plan card to put it aside. Open **Archived** under Plans to review the history, including plans from closed tabs. **Unarchive** restores a plan to its original owner. If that owner already has an active plan here, archive the active plan first. Both operations preserve steps, links, proposals and To do assignments. Completing all steps and closing an agent tab leave the plan in the active list. The Coordinator checks active plans only.

### Experimental Task Coordinator

Right-click **Coordinator** beside **Overview** to pick a Claude model (Haiku, Sonnet or Opus) and enable the task's coordinator. Disable it to change models. Changing models starts a fresh session. Existing Summary only sessions are disabled on upgrade. Existing Claude Limited auto sessions keep their settings and progress. The Coordinator runs in the shared `coordinator` directory outside the task's arenas, using Claude Code hooks. A first start opens its tab for folder trust. Use the tab to talk to it and respond to permission prompts. Its dot shows running, waiting for permission, error or idle. Use **Retry** after an error or **New Session** to replace the conversation.

The Coordinator receives new Inbox events (questions, finished or failed turns, CI failures) and the latest agent turns. Claude Code hooks send request and response text. Managed Codex tabs and Codex ACP provide messages excluding reasoning and unfinished responses. Codex launched in a plain shell does not provide these turns. A shared arena routes a turn to the selected task if it contains the arena, otherwise the first containing task. A task switch does not duplicate an already delivered turn. The session, latest turn sources and delivery state are saved in `task_coordinators.json`. A version 1 file is backed up as `task_coordinators.v1.json` during conversion.

With each batch, the Coordinator checks the affected agents’ plans for missed progress updates. It uses the plan ID for the session in this task, even when several tabs have the same name. If a working To do spans several steps and the current step is unclear, the Coordinator can propose that the owner clarify it. The owner reviews the suggestion when continuing work. This check runs on incoming events and turns. It has no timer of its own.

The Coordinator may propose plan changes, file, assign and order To do items, and answer questions with `agentium hub answer` when the available information settles them. Answers are labeled **Answered by Task Coordinator** and reach the asker as `[from: Task Coordinator]`. After three consecutive answers to an agent, a user turn is required to reset the count. Go stays with the user. The Coordinator cannot edit or adopt plans, take items, open tabs, send arbitrary messages or implement the work.

The Coordinator acknowledges batches with `agentium hub ack --batch <id>` after its changes are saved. No per-turn summary is required. Batches can be retried after restart. The hub stops on a persistence failure or a batch left unacknowledged for 15 minutes. Batches wait while you compose text or for 10 seconds after typing (30 with focus). Agentium starts and resumes each Coordinator with `claude --permission-mode auto`. Claude Code can still prompt for approval. The Coordinator keeps its command restrictions and the CLI guard checks process ancestry.

The white/black pill (theme-inverted) counts terminals running foreground commands other than `claude` or `codex`, refreshed every 2 seconds. Click it to choose a running process.

Terminals that previously hosted a Claude Code session are excluded from the white/black pill until that session ends. Codex terminals are excluded by process name and, once their title has shown a spinner, until Codex clears the title on exit. The `SessionEnd` hook is the canonical way to release the terminal so it can be counted as non-Claude busy when running other commands afterwards; on macOS, a caffeinate-based monitor is also used as a fallback for hard exits (SIGKILL, terminal close).

The `statusLine` setting enables rate limit display in the sidebar. Claude Code periodically sends session data (including rate limit usage) via stdin to the configured command. Agentium passes it through to stdout (required by the protocol) and extracts rate limit info and the session’s model for display. A "!" indicator appears if no update has been received for over 1 hour.

## CLI

### `agentium arena new <path>`

Open a new arena for the given directory.

### `agentium pane split`

Split the active pane.

```
agentium pane split [--horizontal|--vertical] [--before] [--type <TYPE>] [--keep-focus] [-- <COMMAND>...]
```

- `--horizontal` — split horizontally (new pane to the right, or left with `--before`)
- `--vertical` — split vertically (new pane below, or above with `--before`). This is the default.
- `--before` — place the new pane before the active one
- `--type` — content type: `terminal` (default), `diff`, `branch-diff`, `git-status`, `project-search`, `git-graph`
- `--keep-focus` — keep focus on the current pane instead of switching to the new one

### `agentium tab new`

Add a new tab to the active pane of an arena.

```
agentium tab new [--type <TYPE>] [--resume <THREAD_ID>] [--title <TITLE>] [--arena <PATH>] [-- <COMMAND>...]
```

- `--type` — content type: `terminal` (default), `codex`, `codex-acp`, `diff`, `branch-diff`, `git-status`, `project-search`, `git-graph`
- `--resume` — open a Codex conversation by UUID with `--type codex`
- `--title` — fixed Codex or ACP tab name, or terminal title override when a command is given
- `--arena` — arena worktree to add the tab to; defaults to the arena the command runs in (process ancestry, then current directory). A caller outside every arena, such as a shell in another terminal app, gets the active arena. `terminal` and `codex` tabs can be added to a background arena

For example, `agentium tab new --type codex-acp --title Codex-Review` creates an independent conversation. Its tab name stays fixed when the agent changes the conversation title. Without `--title`, names are allocated as `Codex ACP`, `Codex ACP 2`, and so on. ACP tabs reject a trailing terminal command and do not support `pane split`.

### `agentium tab send-message`

Insert text into the terminal or ACP tab whose title matches and optionally submit it. Fails unless exactly one tab in the target arena matches. For terminal tabs, it also refuses, sending nothing, when the target's foreground process is not a coding agent (`claude` or `codex`): text pasted into a shell, or into any other program that later exits back to the shell (including this CLI, when sending to its own tab), runs as a command outside any agent sandbox. It also refuses when the target is waiting for a permission answer (the text would answer the dialog without the user).

```
agentium tab send-message --title <TITLE> [--arena <PATH>] [--submit | --steer] [--from <SENDER>] <MESSAGE>
```

- `--arena` — arena worktree to search; defaults to the arena the command runs in (process ancestry, then current directory)
- `--submit` — queue a message in managed Codex, send Enter for another terminal or send the ACP message. Codex processes queued messages after the current turn. CLI success means Codex acknowledged the request. Check the TUI before retrying a timeout.
- `--steer` — add input to a running managed Codex turn. Omitting both flags leaves a draft.
- `--from` — sender title to show when the sending tab cannot be verified. Needed when the command runs outside the tab's process tree, such as Codex 0.159+, which runs commands (including `!`) under its shared app-server daemon

Every non-empty message starts with a sender line on its own line, even if the message itself begins with `[from:`. The app identifies the sender from the CLI process's PID as reported by the kernel (`LOCAL_PEERPID`) and its ancestry, not from anything the CLI sends: a verified tab shows as `[from: <tab title>]`, otherwise the line is `[from: <--from value> (unverified)]`, or `[from: unknown (unverified)]` with a warning on stderr. `--from` is ignored, with a warning, when it disagrees with a verified tab. `]` and control characters are removed from names so the line cannot be closed early or split. A verified title is still the sender tab's current title, which a program in that tab may be able to change.

ACP messages go to the root conversation. ACP tabs reject messages while running, awaiting approval or another answer, connecting, restoring, or showing an error. They also reject messages when a draft, attachment, edited message, or queued message already exists. Sending to a hidden Arena does not change focus. CLI success means the input was accepted; a later connection or model error appears in the conversation.

### `agentium tab log`

Print the last lines of the terminal tab whose title matches, as plain text. ACP tabs do not support this command. Fails unless exactly one tab in the target arena matches.

```
agentium tab log --title <TITLE> [--arena <PATH>] [-n|--lines <N>]
```

- `--arena` — arena worktree to search; defaults to the arena the command runs in (process ancestry, then current directory)
- `-n`, `--lines` — number of lines from the end (default 200); `0` prints the whole scrollback, which is capped by `terminal.max_scroll_history_lines`. Wrapped rows are joined into one line, and blank rows below the cursor are dropped. While a full-screen program (alternate screen) is running, only its current screen is available

### `agentium tab self` / `agentium tab list`

```
agentium tab self [--json]
agentium tab list [--arena <PATH>] [--json]
```

`self` resolves a terminal by its shell PID, a managed Codex tab by its app server PID or an ACP tab by its live adapter PID in the caller ancestry. Detached processes may not resolve. `list` prints title, kind (`terminal`, `codex`, `codex-acp`, or `other`), and state. Managed Codex tabs include `thread_id` in JSON when known. Restored tabs show `sleeping` until resumed. ACP states are `idle`, `running`, `permission`, `ready`, and `error`; connecting and restoring tabs also appear as `idle` but reject messages until ready. Other items have a null state. All `agentium tab` subcommands use the CLI socket `~/.local/share/agentium/agentium-cli.sock`; the Claude Code sandbox needs it in `sandbox.network.allowUnixSockets`.

### `agentium plan`

Run these commands in an Agentium agent tab with a task. They use the running app and the same task selection as To do. `list` returns the task id, active plans, owners, revisions, proposals, and whether each plan is yours. `closed` reflects whether the owner's tab is open. `archived` identifies plans put aside with Archive.

```bash
agentium plan list
agentium plan set --json - <<'EOF'
{
  "goal":"Verify the upgrade",
  "approach":"Try dev first",
  "steps":[
    {"id":"dev","title":"Check dev","status":"in_progress","group":"Upgrade"},
    {"id":"rollout","title":"Roll out","status":"pending","group":"Upgrade"}
  ]
}
EOF
agentium plan patch --id "$plan_id" --revision 1 --json - <<'EOF'
{
  "steps":[
    {"id":"dev","status":"done"},
    {"id":"rollout","status":"blocked","reason":"Waiting for your approval to deploy","add_links":[42]}
  ],
  "insert":[
    {"after":"rollout","step":{"id":"verify","title":"Check production","status":"pending"}},
    {"after":"verify","step":{"id":"report","title":"Report results","status":"pending","group":null}}
  ]
}
EOF
agentium plan patch --id "$plan_id" --revision 2 --json - <<'EOF'
{"steps":[{"id":"rollout","status":"in_progress","reason":null}]}
EOF
agentium plan propose <plan-id> --revision 3 "Check alert coverage first"
agentium plan take <plan-id> --revision 3
```

Use `agentium plan archive <plan-id> --revision <n>` to archive your plan and allow a new one in this task. Run `agentium plan list --all` to include archived plans. An archived plan stays read-only until restored with `agentium plan unarchive <plan-id> --revision <n>`. Both commands require the owner and current revision and return the new revision. Task Overview also lets the user archive or restore plans for any agent, including closed tabs.

Use `set` to create a plan. Each step needs a stable `id`, a `title` and a `status` (`pending`, `in_progress`, `waiting`, `blocked` or `done`). A blocked step requires a `reason`. Optional fields include `group`, Markdown `description` and `links` to numeric Question and To do ids in this task. Use unnumbered group names. Agentium strips list prefixes such as `1.` and `2　` from group names in the overview and when you supply a group in `set` or `patch`. In the example, replace `$plan_id` with the returned id and 42 with the actual Question id.

Both `set` and `patch` accept inline JSON or `--json -` for standard input. Quoting the heredoc delimiter preserves apostrophes and literal strings such as `$path<.+>`.

Use `patch` for routine updates. Omitted fields stay unchanged. A patch is atomic and checks the supplied revision even if nothing changes.

- Update `goal`, `approach` or existing `steps` by id. Each step can appear once in `steps`. Use `null` to clear a group, description, reason or links.
- Use `add_links` and `remove_links` on a step to change individual links. Adding an existing link or removing an absent one has no effect. New links must belong to this task. The same id cannot appear in both arrays. To replace all links on a step, supply `links` alone.
- Add complete new steps in `insert`. Omit `after` to append, use `"after":null` to prepend, or specify a step id to insert immediately after it. Agentium processes insertions in array order. When `after` names another new step, put that step earlier in `insert`. A step cannot refer to itself. A new step inherits the named step’s group unless you supply its own `group` or explicitly clear it with `null`. New ids must be unique and cannot also appear in `steps` in the same patch. To remove or reorder steps, use `plan set --id <plan-id> --revision <n> --json -` with the complete document.

A successful patch reports `changed_fields` (any of `goal`, `approach` and `proposals`) and `changed_steps` (updated or inserted ids in final plan order). The revision advances once for any change, including resolving proposals. If both arrays are empty, the revision stays the same.

Whenever a patch adds steps, `inserted_after` maps each new step id to its immediate predecessor in the final plan (`null` for the first step). The first patch above returns `"inserted_after":{"verify":"rollout","report":"verify"}`.

Use `--show-changed` to receive the complete changed steps in `steps`. A patch without insertions always omits `inserted_after`, even with `--show-changed`.

Reuse the id, revision and pending proposals returned by a successful write. Run `list` on resume, after compaction or on a revision conflict before retrying. Resolve reviewed proposals by repeating `--resolve <proposal-id>` on `patch` or `set`. Use `--json '{}'` with `patch` when only resolving proposals. Review a closed plan before using `take`. Its To do assignments are unchanged.

### `agentium task`

Manage the task board. `new` / `add-issue` / `add-arena` / `add-pr` / `done` mutate the board: when an Agentium instance is running, they are handed to it as datagrams over `agentium.sock` (changes appear in the sidebar immediately); otherwise `board.json` is modified directly. `list` / `info` are read-only: when an Agentium instance is running, they are answered over the CLI socket (`~/.local/share/agentium/agentium-cli.sock`; the Claude Code sandbox needs it in `sandbox.network.allowUnixSockets`) from its in-memory board and PR cache, avoiding a race with the app's own background writes to `board.json`; without a running instance, they read `board.json` (and, for `info`, `pr_cache.json`) directly.

```
agentium task new <TITLE> [--issue <ISSUE>]... [--arena <PATH>]...
agentium task list [--json]
agentium task info [--task <TASK>] [--update] [--json] [--status-description]
agentium task add-issue <ISSUE> [--task <TASK>]
agentium task add-arena [<PATH>] [--task <TASK>]
agentium task add-pr <PR> [--task <TASK>]
agentium task done <TASK>
```

- `<ISSUE>` accepts a GitHub issue URL, `owner/repo#123`, a Backlog issue URL (`https://<space>/view/PROJ-123`), or a Backlog issue key (`PROJ-123`)
- `<PR>` accepts a GitHub PR URL, `owner/repo#123`, a Backlog PR URL (`https://<space>/git/<project>/<repo>/pullRequests/<n>`), or a bare number resolved against the current repo's origin. The PR's repository must be the origin of one of the task's arenas; otherwise `add-pr` errors and lists the task's origins
- `<TASK>` accepts the 1-based index shown by `task list`, a task UUID prefix, or a unique title substring
- When `--task` is omitted, the task is resolved from the current directory: the innermost worktree that is the current directory or one of its ancestors decides, and archived tasks are not considered. If no task, or more than one, has that worktree, the command errors and lists the id and title of every active task, not only the matching ones
- `task add-arena` defaults to the current directory; paths are canonicalized; it refuses a path that is already inside a worktree linked to the task
- `task list --json` includes archived tasks and task ids; the plain listing hides archived tasks
- `task info` prints the task's status, if any, its issues and its arenas with their PR state; PRs linked via `add-pr` are marked `(linked)`, and linked PRs whose repository matches none of the task's arenas are listed under `unlinked:`. Branch/commit/origin are always read locally via `git`. Arena PR data comes from the running app's PR cache (or, with no app running, `pr_cache.json` on disk), so values for arenas that were not recently active can be stale
- `task info --update` re-fetches PRs and issue metadata via `gh` and the Backlog API. This requires a running Agentium: the app performs the fetch and applies the result through the same path as PR polling, so `board.json` / `pr_cache.json` are updated and the Tasks sidebar reflects the refreshed values immediately. Without a running instance, `--update` errors instead of fetching. A fetch failure for one worktree or issue (provider unavailable, `gh` or Backlog API error) is printed to stderr as a warning and leaves that worktree's/issue's cached value untouched
- `task list --json` prints the array of tasks (the app's reply's `tasks` field, or, with no app running, `board.json`'s tasks). `task info --json` prints the whole reply object (`ok`, `index`, `task`, `prs`, `warnings`) as JSON, whether or not an app is running
- `task info --status-description` also prints the status's `description` from `board.json`, indented under the `status:` line (as `status_description` with `--json`). It is left out otherwise because it is written for the hub, not for every agent reading `task info`

Issue metadata (title, state, URL) is fetched by the running app via `gh issue view` for GitHub and the Backlog API for Backlog. Backlog integration requires the API key of one Backlog space, registered with `agentium backlog login` (see below); without it, issues are shown by key only.

Task Overview lists a task's PRs under "Pull requests": first the ones linked to the task, in the order they were linked, then the ones only found from an arena's branch. A PR you opened (its author is the user `gh` is authenticated as, or the owner of the Backlog API key) that is found from the branch of a task's arena is linked to the task automatically, as `add-pr` would, so it stays listed after the worktree moves to another branch. When several tasks share the worktree, only those whose Backlog issue key appears in the branch name or the PR title get it. Another author's PR, such as one checked out for review, is shown but not linked. Linked PRs are fetched in every arena of the task whose origin is their repository (status icon, CI, reviews, tooltip), and their last values are kept in `pr_refs.json` for when no arena fetches them; merged ones are not fetched again until the task's refresh button is pressed. A PR whose head branch is checked out in one of the task's arenas shows that arena's directory. Right-click a PR pill for "Open in Browser"; a linked PR also offers "Remove from Task", except while its branch is checked out, because the next fetch would link it again. Backlog PRs carry a `b` badge.

### `agentium backlog login` / `agentium backlog logout`

```sh
agentium backlog login --space example.backlog.jp   # prompts for the API key
pbpaste | agentium backlog login --space example.backlog.jp
agentium backlog logout
```

`login` reads the API key from stdin (without echo on a terminal) and sends it to the running Agentium, which checks it against the space and keeps it in the macOS Keychain; Backlog issues and PRs are fetched with it right away and on later launches. Logging in again replaces the key. Agentium keeps one key: Backlog issues are looked up in its space, and arenas whose origin is in another space get no PR data. `logout` removes the key. Both require a running Agentium. An unsigned development build may be asked for Keychain access after each rebuild; a build signed with a Team ID is not.

### `agentium claude hook <event>`

Claude Code hook integration. Events: `session-start`, `session-end`, `stop`, `notification`, `user-prompt-submit`, `permission-request`, `post-tool-use`, `post-tool-use-failure`.

### `agentium claude statusline`

Claude Code statusline pass-through. Reads JSON from stdin, writes it back to stdout unchanged, and sends rate limit data and the session’s model to the running Agentium instance via IPC. Task Overview displays the latest reported Claude model and the selected Codex ACP model for each agent. Claude model changes appear on the next statusline update.

### `agentium claude sessions`

List Claude Code sessions linked to PRs for the current project (GitHub or Backlog Git, per the project's origin remote). The project is detected via `git rev-parse --show-toplevel` (canonicalized).

```
agentium claude sessions [--pr <NUMBER>] [--all-worktrees|-a]
```

- No flags: list all `<pr>\t<session_id>` rows for the current project, sorted by PR number
- `--pr <NUMBER>` — filter to sessions linked to that PR only
- `--all-worktrees` / `-a` — walk all worktrees of this repo (`git worktree list --porcelain`) and print a `worktree <path>` header before each group

The mapping is populated automatically: when a Claude Code session submits a user prompt (`user-prompt-submit` hook), the arena is marked dirty; when PRs are subsequently fetched for that arena, all sessions in the arena are linked to those whose head is the arena's current branch (not to the task's PRs from earlier branches). Branch switches reset the dirty flag so stale associations aren't written after checkout. Data is stored at `~/Library/Application Support/Agentium/pr.json`.

### `agentium codex grep` and `agentium codex sessions`

```sh
agentium codex grep -i 'retry.*timeout'
agentium codex grep -c 'deploy'
agentium codex sessions --pr 42 --all-worktrees
```

Search uses Codex history without resuming a thread. It matches a regular expression against user and assistant messages across the repository's worktrees. Use `-c` for the current worktree and `-i` for case-insensitive search. Output contains the conversation ID, turn number, role, timestamp and first matching line of each message. Exit codes are 0 for matches, 1 for no match and 2 for errors. The sessions command lists recorded PR associations using the same filters as `agentium claude sessions`.

### `agentium claude grep`

Search user and assistant messages across Claude Code session transcripts under `~/.claude/projects/` belonging to the current repository.

```
agentium claude grep [--only-current-worktree|-c] [--ignore-case|-i] <PATTERN>
```

- `<PATTERN>` — Rust regex (the [`regex` crate](https://docs.rs/regex/) syntax).
- `-c` / `--only-current-worktree` — search only the current worktree's project directory (default: every worktree returned by `git worktree list --porcelain`).
- `-i` / `--ignore-case` — case-insensitive matching.

Only message content authored by the user or assistant is searched. Reasoning blocks (`thinking`), tool calls (`tool_use`, `server_tool_use`), and tool results (`tool_result`) are excluded, as are `progress`, `file-history-snapshot`, and other non-conversation entries. When a message spans multiple lines, only the first matching line is printed.

Output is ripgrep-like when stdout is a TTY (file headers in red, `<line>:<role>:<timestamp>:` prefix in yellow, matches highlighted with a yellow background), and machine-readable when piped:

```
<file>:<line>:<role>:<timestamp>:<content>
```

Exit codes: `0` on match, `1` on no match, `2` on invalid regex.

## Building

```
cargo run -p agentium
```

Requires Metal Toolchain on macOS:

```
xcodebuild -downloadComponent MetalToolchain
```

## macOS App Bundle

To build `Agentium.app`:

```
./script/bundle-agentium
```

Options:
- `-d` — debug build
- `-o` — open the app after building

The bundle is output to `target/<triple>/release/bundle/osx/Agentium.app`.

Replace the placeholder icons at `crates/agentium/resources/app-icon{,@2x}.png` with real Agentium icons (512x512 and 1024x1024).

## Completion

#### zsh
```
if command -v agentium >/dev/null 2>&1; then eval "$(command agentium completions zsh)"; fi
```

### Questions in To do

Use `agentium todo ask "Question" --option "Choice::Explanation" --recommended 1` to request a decision. Omit options for a free-text answer. `--assume` continues with the recommended option; confirming it without a note does not send a message. The former `agentium inbox` command has been removed.

Task Overview lists questions under **Questions** as one list in the order they were asked, those awaiting an answer before those the agent went on assuming, each ending with **Asked by** and the agent's tab (click it to open the tab; a closed tab is named like a closed To do assignee). Each question starts with its number, `#id`, from the same counter as To do items; while the asking tab is open, clicking the number opens it too. In Task Overview, a question's title, context and options can be selected with the mouse and copied with `Cmd+C`, each on its own; a drag that selects an option's text does not choose the option. Answered ones are folded under **Answered**, newest first, each starting with its number. Choose an option, add an optional note, then press **Go**; delivery failures remain pending. **Skip** closes the question without an answer only after you pick **Skip without answering** in the menu it opens, since nothing reopens a skipped question. Questions contribute to the sidebar’s To do count.

`todo list` includes pending questions in the current arena. Saved questions from earlier versions are retained, and answers are persisted.

### To do items

The To do list belongs to the task, not to a tab. `agentium todo add --proposal "TITLE :: DETAIL"` or `--user-task` adds one item; from an agent tab it is assigned to that agent and requested, `--unassigned` leaves it open, and from a plain shell it is the user's own item. `todo take <id>` assigns the calling agent and requests the item; `todo assign <id> --to self | --to "<tab title>" [--arena <path>] | --unassign` changes assignees (anyone may); `todo done <id> [--note]` and `todo update <id>` are accepted only from an assigned agent, which is a guard against accidents rather than a permission boundary. `todo list [--all]` prints the task's items with ids, states and assignees, open items in the order used within each Task Overview group, marking `off task` and `stale` ones. `todo sort <id>... [--aside <id>...]` sets that order: it must name every open item of the task once, Pick and You do each keep the order given, and the `--aside` items move under Off task. Only the Task Coordinator and a plain shell may run it, so agents do not reorder the list for their own work. `todo set` and `todo clear` have been removed.

Task Overview lists the task's open items, Pick (proposals) before You do (user tasks), each with its assignees and their agent state; Unassigned Pick items get an Assign… menu of the task's open agent tabs, and a closed assignee is restored with a click. A You do item is never sent to an agent, so it has no Assign… menu: its assignee, the agent that added it, is shown as **Asked by**, and neither its request nor the agent's state is shown. Only you close or edit it: `todo done` and `todo update` refuse a You do item from an agent. Under a proposal, **Still open** lists the numbers of open You do items and unanswered questions from the proposing agent in this task. It omits questions the agent proceeded on by assumption. Hover over a number to read the request. Click it to jump to the question or You do item, even if the item is folded under **Off task**. Go sends the full requests as `Still open:` lines and reminds the agent that Go and its note leave them unanswered. While a question waits for an answer, the Questions section is shown above To do instead of below it. Go sends one `[from: Task Overview]` message per assigned agent naming the items by id, keeps the item as Requested with the note as its condition, and the agent closes it with `todo done`. Done and Skip close the item directly. Each group is in `todo sort` order, with items added since the last sort at its end, in the order they were added. Items not needed to finish the task are listed under **Off task**, folded by default and left out of the sidebar's To do count; right-click an item to move it there or back. A proposal nobody touched for 3 days (no Go, assignment, edit, or move by the user) is listed under **Stale**, folded by default and left out of the sidebar's To do count and the Inbox To do lane; it can still be chosen, and right-click → **Back to Pick** returns it for another 3 days. `todo sort` does not count as a touch, so the Task Coordinator's ordering does not keep items fresh. You do items never go stale: they are what the user promised to do. Done items stay folded under the list for 30 days. An item's title and detail can be selected with the mouse and copied with `Cmd+C`, each on its own. A detail longer than three lines at the column's width is folded to three, with a chevron at its top right to unfold it. Items are stored in `todo.json`; per-tab lists written by earlier versions are migrated once, with the tab as the assignee.
