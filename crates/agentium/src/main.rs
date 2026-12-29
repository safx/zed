use std::collections::HashMap;
use std::io::{Read as _, Write as _};
use std::os::unix::net::{UnixDatagram, UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;

use clap::{CommandFactory, Parser};
use futures::{FutureExt as _, StreamExt as _};
use gpui::*;
use settings::{
    ActivePaneModifiers, InactiveOpacity, KeymapFile, SettingsStore, ThemeName, ThemeSelection,
    watch_config_file, DEFAULT_KEYMAP_PATH,
};
use ui::ActiveTheme;
use util::ResultExt as _;
use workspace::SplitDirection;

actions!(agentium, [Quit]);

fn quit(_: &Quit, cx: &mut App) {
    // Give PTY children (Claude Code in particular) a chance to run their
    // graceful-shutdown paths before we tear the app down. The poll loop
    // inside `broadcast_sigterm_and_wait` exits early once every signaled
    // process group is empty, so this is typically ~1 s in practice.
    #[cfg(unix)]
    terminal::active_terminals::broadcast_sigterm_and_wait(
        std::env::var("AGENTIUM_QUIT_SIGTERM_TIMEOUT")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map(std::time::Duration::from_secs)
            .unwrap_or(std::time::Duration::from_secs(5)),
    );
    cx.quit();
}

#[derive(Parser)]
#[command(name = "agentium")]
struct Args {
    /// Theme name (e.g. "One Dark", "Ayu Dark", "Gruvbox Dark")
    #[arg(long)]
    theme: Option<String>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(clap::Subcommand)]
enum Command {
    /// Task Coordinator in limited auto mode: answer agents and acknowledge batches
    Hub {
        #[command(subcommand)]
        action: HubAction,
    },
    Arena {
        #[command(subcommand)]
        action: ArenaAction,
    },
    /// Pane operations
    Pane {
        #[command(subcommand)]
        action: PaneAction,
    },
    /// Tab operations
    Tab {
        #[command(subcommand)]
        action: TabAction,
    },
    /// Task plans owned by the agents in this task
    Plan {
        #[command(subcommand)]
        action: PlanAction,
    },
    /// Task board operations
    Task {
        #[command(subcommand)]
        action: TaskAction,
    },
    /// Task Overview questions, requests and proposals for the user
    Todo {
        #[command(subcommand)]
        action: TodoAction,
    },
    /// Backlog OAuth sign-in for issues and PRs
    Backlog {
        #[command(subcommand)]
        action: BacklogAction,
    },
    /// Generate shell completions
    Completions {
        /// The shell to generate completions for
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
    /// Codex conversation history
    Codex {
        #[command(subcommand)]
        action: CodexAction,
    },
    /// Claude Code hook integration
    Claude {
        #[command(subcommand)]
        action: ClaudeAction,
    },
    /// Change the theme of the running instance
    Theme {
        /// Theme name (e.g. "One Dark", "Ayu Dark", "Gruvbox Dark")
        name: String,
    },
    /// Wait until the running Agentium instance is ready to accept IPC commands
    Ready {
        /// Timeout in seconds (default: 30)
        #[arg(long, short, default_value = "30")]
        timeout: u64,
    },
}

#[derive(clap::Subcommand)]
enum BacklogAction {
    /// Sign in through your browser with a personal Backlog OAuth app.
    /// Register http://127.0.0.1:5034/callback and supply the Client ID
    /// and Client Secret on separate lines of stdin. Requires a running Agentium.
    Login {
        /// The space host, e.g. example.backlog.jp
        #[arg(long)]
        space: String,
    },
    /// Remove the local Backlog OAuth credentials from the Keychain
    Logout,
}

#[derive(clap::Subcommand)]
enum PlanAction {
    /// Show this task's active plans, revisions and change proposals
    List {
        /// Include archived plans
        #[arg(long)]
        all: bool,
    },
    /// Archive your plan and free its slot for a new plan in this task
    Archive {
        id: String,
        #[arg(long)]
        revision: u64,
    },
    /// Restore your archived plan when you have no active plan in this task
    Unarchive {
        id: String,
        #[arg(long)]
        revision: u64,
    },
    /// Create or replace your plan. Use stable step ids across updates.
    Set {
        /// The plan id from list, required for updates
        #[arg(long, requires = "revision")]
        id: Option<String>,
        #[arg(long, requires = "id")]
        revision: Option<u64>,
        /// A document with goal, approach, and steps [{id,title,status,group?,description?,reason?,links?}].
        /// Pass - to read JSON from standard input.
        #[arg(long)]
        json: String,
        /// Resolve a reviewed proposal. Repeat for several proposals.
        #[arg(long, requires = "id")]
        resolve: Vec<String>,
    },
    /// Update your plan's goal, approach or steps and insert new steps in one revision.
    Patch {
        /// The plan id returned by list or set
        #[arg(long)]
        id: String,
        /// The last revision returned by list, set or patch
        #[arg(long)]
        revision: u64,
        /// Supply changed fields only, e.g. {"steps":[{"id":"dev","status":"done"}]}.
        /// Use null to clear optional fields. Use add_links and remove_links for individual ids
        /// or links for full replacement. Add steps with insert [{after,step}] in array order.
        /// Omit after to append, use null to prepend or name a step to insert after it.
        /// Pass - to read JSON from standard input.
        #[arg(long)]
        json: String,
        /// Include the full changed steps. Insertions always report their positions in inserted_after.
        #[arg(long)]
        show_changed: bool,
        /// Resolve a reviewed proposal. Repeat for several proposals.
        #[arg(long)]
        resolve: Vec<String>,
    },
    /// Suggest a change without editing another agent's plan
    Propose {
        id: String,
        #[arg(long)]
        revision: u64,
        message: String,
    },
    /// Adopt a closed agent's plan after reviewing its current revision
    Take {
        id: String,
        #[arg(long)]
        revision: u64,
    },
}

impl PlanAction {
    fn request(self, stdin: impl std::io::Read) -> anyhow::Result<serde_json::Value> {
        use serde_json::json;
        let read_json = |input: String| -> anyhow::Result<serde_json::Value> {
            let contents = if input == "-" {
                std::io::read_to_string(stdin)?
            } else {
                input
            };
            Ok(serde_json::from_str(&contents)?)
        };
        Ok(match self {
            Self::List { all } => json!({"type": "plan_list", "all": all}),
            Self::Archive { id, revision } => {
                json!({"type": "plan_archive", "id": id, "revision": revision})
            }
            Self::Unarchive { id, revision } => {
                json!({"type": "plan_unarchive", "id": id, "revision": revision})
            }
            Self::Set { id, revision, json, resolve } => {
                let document = read_json(json)?;
                json!({
                    "type": "plan_set", "id": id, "revision": revision,
                    "document": document, "resolve": resolve
                })
            }
            Self::Patch { id, revision, json, show_changed, resolve } => {
                let patch = read_json(json)?;
                json!({
                    "type": "plan_patch", "id": id, "revision": revision,
                    "patch": patch, "show_changed": show_changed, "resolve": resolve
                })
            }
            Self::Propose { id, revision, message } => {
                json!({"type": "plan_propose", "id": id, "revision": revision, "message": message})
            }
            Self::Take { id, revision } => json!({"type": "plan_take", "id": id, "revision": revision}),
        })
    }
}

#[derive(clap::Subcommand)]
enum HubAction {
    /// Answer an agent's `todo ask` question; the answer goes only to the agent that asked
    Answer {
        /// The question id from the batch
        #[arg(long)]
        question: u64,
        /// 1-based number of the chosen option
        #[arg(long, conflicts_with = "text", required_unless_present = "text")]
        choice: Option<usize>,
        /// A condition or correction attached to the chosen option
        #[arg(long, conflicts_with = "text")]
        note: Option<String>,
        /// The answer to a question without options
        #[arg(long)]
        text: Option<String>,
    },
    /// Mark a batch as handled, after registering its summaries
    Ack {
        /// The `batch_id` of the batch
        #[arg(long)]
        batch: String,
    },
}

#[derive(clap::Subcommand)]
enum PaneAction {
    /// Split the active pane
    Split {
        /// Split horizontally (new pane to the right, or left with --before)
        #[arg(long, conflicts_with = "vertical")]
        horizontal: bool,
        /// Split vertically (new pane below, or above with --before). This is the default.
        #[arg(long, conflicts_with = "horizontal")]
        vertical: bool,
        /// Place the new pane before (left for horizontal, above for vertical)
        #[arg(long)]
        before: bool,
        #[arg(long, default_value = "terminal")]
        r#type: PaneContentType,
        #[arg(long)]
        keep_focus: bool,
        #[arg(last = true)]
        command: Vec<String>,
    },
}

#[derive(clap::Subcommand)]
enum TabAction {
    /// Add a new tab to the active pane of the arena this command runs in
    New {
        #[arg(long, default_value = "terminal")]
        r#type: PaneContentType,
        /// Resume a Codex thread by its UUID (with --type codex)
        #[arg(long)]
        resume: Option<uuid::Uuid>,
        /// Set the agent tab name or override a terminal command title
        #[arg(long)]
        title: Option<String>,
        /// Arena worktree to add the tab to; defaults to the arena this command runs in
        /// (by process ancestry, then by current directory), else to the active arena
        #[arg(long)]
        arena: Option<PathBuf>,
        #[arg(last = true)]
        command: Vec<String>,
    },
    /// Send text to one terminal or Codex tab identified by its exact title
    #[command(alias = "sendMessage")]
    SendMessage {
        /// Tab title to match exactly (errors on zero or multiple matches)
        #[arg(long)]
        title: String,
        /// Arena worktree to search; defaults to the arena this command runs in
        /// (by process ancestry, then by current directory)
        #[arg(long)]
        arena: Option<PathBuf>,
        /// Add input to the running turn of a managed Codex tab
        #[arg(long, conflicts_with = "submit")]
        steer: bool,
        /// Submit the message, queuing it if managed Codex is busy
        #[arg(long)]
        submit: bool,
        /// Sender title for the `[from: ...]` line when the tab this command runs
        /// in cannot be verified (e.g. under Codex's app-server daemon, outside
        /// the tab's process tree); shown marked `(unverified)`
        #[arg(long)]
        from: Option<String>,
        message: String,
    },
    /// Print the last lines of the terminal tab whose title matches; fails unless exactly one tab matches
    Log {
        /// Tab title to match exactly (errors on zero or multiple matches)
        #[arg(long)]
        title: String,
        /// Arena worktree to search; defaults to the arena this command runs in
        /// (by process ancestry, then by current directory)
        #[arg(long)]
        arena: Option<PathBuf>,
        /// Number of lines to print from the end; 0 prints the whole scrollback
        #[arg(long, short = 'n', default_value_t = 200)]
        lines: usize,
    },
    /// Print the title of the terminal or Codex tab this command runs in
    #[command(name = "self")]
    SelfTab {
        #[arg(long)]
        json: bool,
    },
    /// List the tabs of the arena this command runs in
    List {
        /// Arena worktree to list instead of the caller's
        #[arg(long)]
        arena: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(clap::Subcommand)]
enum TodoAction {
    /// Ask the user to decide an implementation question from the Task Overview.
    /// Returns immediately; end your turn afterwards. The answer arrives in this
    /// tab as a new user message.
    Ask {
        /// The decision to make, as one sentence
        #[arg(allow_hyphen_values = true)]
        question: String,
        /// Why you stopped: what the code or spec leaves open
        #[arg(long, allow_hyphen_values = true)]
        context: Option<String>,
        /// A choice, as `LABEL` or `LABEL::DESCRIPTION` (impact and trade-offs); repeatable
        #[arg(long = "option", allow_hyphen_values = true)]
        options: Vec<String>,
        /// 1-based number of the option you recommend
        #[arg(long)]
        recommended: Option<usize>,
        /// Keep working on the recommended option instead of ending your turn;
        /// a message arrives only if the user picks differently or adds a note
        #[arg(long, requires = "recommended")]
        assume: bool,
    },
    /// Add one item to this task's To do. From an agent tab the item is
    /// assigned to that agent and already requested; `--unassigned` leaves it
    /// open for someone else. From a plain shell it is the user's own item.
    Add {
        /// Something the user does (verify, configure), as `TITLE` or
        /// `TITLE :: DETAIL`. Not for a decision: ask that with `todo ask`,
        /// as a You do item has only Done and cannot carry the choice back.
        /// Only the user closes it
        #[arg(long = "user-task", allow_hyphen_values = true, conflicts_with = "proposal")]
        user_task: Option<String>,
        /// Work an agent does once the user says Go, as `TITLE` or
        /// `TITLE :: DETAIL`. Add it only once the decisions it needs are
        /// answered
        #[arg(long, allow_hyphen_values = true)]
        proposal: Option<String>,
        /// Leave the item unassigned: it is not yours to do
        #[arg(long)]
        unassigned: bool,
    },
    /// Assign the item to this tab's agent and start on it
    Take {
        /// The item id from `todo list`
        id: u64,
    },
    /// Change who works on the item. Anyone may do this; only assigned
    /// agents may `done` or `update` it.
    Assign {
        /// The item id from `todo list`
        id: u64,
        /// `self`, or the title of a tab (`agentium tab list`)
        #[arg(long = "to", conflicts_with = "unassign")]
        to: Option<String>,
        /// The arena of the `--to` tab, when it is not this one
        #[arg(long, requires = "to")]
        arena: Option<PathBuf>,
        /// Remove this tab's agent from the item
        #[arg(long)]
        unassign: bool,
    },
    /// Close the item once it is finished (assigned agents only; a You do
    /// item is closed by the user)
    Done {
        /// The item id from `todo list`
        id: u64,
        /// What was done, or why it needed no change
        #[arg(long, allow_hyphen_values = true)]
        note: Option<String>,
    },
    /// Edit the item's title or detail (assigned agents only; not a You do
    /// item)
    Update {
        /// The item id from `todo list`
        id: u64,
        #[arg(long, allow_hyphen_values = true)]
        title: Option<String>,
        #[arg(long, allow_hyphen_values = true)]
        detail: Option<String>,
    },
    /// Order this task's open items, most important first. For the Task
    /// Coordinator and your own shell, not agents. Name every open item
    /// once, from `todo list`: `todo sort 12 9 4 --aside 7 3`
    Sort {
        /// Item ids in the order to show them; Pick and You do each keep it
        ids: Vec<u64>,
        /// Items not needed to finish this task, shown apart under Off task
        #[arg(long, num_args = 1..)]
        aside: Vec<u64>,
    },
    /// Print this task's open items and this arena's pending questions
    List {
        /// Include done items, answered questions with their answers, and skipped questions
        #[arg(long)]
        all: bool,
    },
}

#[derive(clap::ValueEnum, Clone)]
enum PaneContentType {
    Codex,
    Terminal,
    Diff,
    BranchDiff,
    GitStatus,
    ProjectSearch,
    GitGraph,
}

#[derive(clap::Subcommand)]
enum ArenaAction {
    New { path: PathBuf },
}

#[derive(clap::Subcommand)]
enum TaskAction {
    /// Create a new task
    New {
        title: String,
        /// Issue to link (URL, owner/repo#123, or PROJ-198); repeatable
        #[arg(long)]
        issue: Vec<String>,
        /// Worktree path to link; repeatable
        #[arg(long)]
        arena: Vec<PathBuf>,
    },
    /// List tasks
    List {
        /// Output as JSON (includes archived tasks and task ids)
        #[arg(long)]
        json: bool,
    },
    /// Show the task containing the current directory: arenas, PRs, issues
    Info {
        /// Task selector: index from `task list`, UUID prefix, or title substring.
        /// Defaults to the task containing the current directory.
        #[arg(long)]
        task: Option<String>,
        /// Re-fetch PR and issue metadata before printing. Requires a running Agentium.
        #[arg(long)]
        update: bool,
        /// Output as JSON
        #[arg(long)]
        json: bool,
        /// Also print the description board.json gives the task's status
        #[arg(long)]
        status_description: bool,
    },
    /// Add an issue to a task
    AddIssue {
        /// Issue reference (URL, owner/repo#123, or PROJ-198)
        issue: String,
        /// Task selector: index from `task list`, UUID prefix, or title substring.
        /// Defaults to the task containing the current directory.
        #[arg(long)]
        task: Option<String>,
    },
    /// Link a worktree to a task
    AddArena {
        /// Worktree path (defaults to the current directory)
        path: Option<PathBuf>,
        /// Task selector: index from `task list`, UUID prefix, or title substring.
        /// Defaults to the task containing the current directory.
        #[arg(long)]
        task: Option<String>,
    },
    /// Link a pull request to a task
    AddPr {
        /// PR reference (URL, owner/repo#123, or a bare number resolved against the current repo's origin)
        pr: String,
        /// Task selector: index from `task list`, UUID prefix, or title substring.
        /// Defaults to the task containing the current directory.
        #[arg(long)]
        task: Option<String>,
    },
    /// Archive a task
    Done {
        /// Task selector: index from `task list`, UUID prefix, or title substring
        task: String,
    },
}

#[derive(clap::Subcommand)]
enum CodexAction {
    /// List Codex sessions linked to pull requests
    Sessions {
        #[arg(long)]
        pr: Option<u32>,
        #[arg(long, short = 'a')]
        all_worktrees: bool,
    },
    /// Search user and assistant messages with a regular expression
    Grep {
        pattern: String,
        #[arg(long, short = 'c')]
        only_current_worktree: bool,
        #[arg(long, short = 'i')]
        ignore_case: bool,
    },
}

#[derive(clap::Subcommand)]
enum ClaudeAction {
    Hook {
        #[command(subcommand)]
        event: ClaudeHookEvent,
    },
    /// Claude Code statusline pass-through (extracts rate limits)
    Statusline,
    /// List Claude Code sessions (optionally filtered by PR number)
    Sessions {
        /// Filter by PR number
        #[arg(long)]
        pr: Option<u32>,
        /// Show sessions from all worktrees in this repository
        #[arg(long, short = 'a')]
        all_worktrees: bool,
    },
    /// Grep Claude Code session transcripts (user / assistant messages)
    Grep {
        /// Regular expression pattern
        pattern: String,
        /// Only search the current worktree (default: search all worktrees of the repository)
        #[arg(long, short = 'c')]
        only_current_worktree: bool,
        /// Case-insensitive matching
        #[arg(long, short = 'i')]
        ignore_case: bool,
    },
}

#[derive(clap::Subcommand)]
enum ClaudeHookEvent {
    SessionStart,
    SessionEnd,
    Stop,
    Notification,
    UserPromptSubmit,
    PermissionRequest,
    PostToolUse,
    PostToolUseFailure,
}

fn percent_decode(input: &str) -> String {
    let mut output = Vec::with_capacity(input.len());
    let mut bytes = input.as_bytes().iter();
    while let Some(&byte) = bytes.next() {
        if byte == b'%' {
            let hi = bytes.next().copied().unwrap_or(0);
            let lo = bytes.next().copied().unwrap_or(0);
            if let (Some(h), Some(l)) = (hex_val(hi), hex_val(lo)) {
                output.push(h << 4 | l);
                continue;
            }
            output.push(b'%');
            output.push(hi);
            output.push(lo);
        } else {
            output.push(byte);
        }
    }
    String::from_utf8(output).unwrap_or_else(|_| input.to_string())
}

fn hex_val(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn truncate_string(s: &str, max_chars: usize) -> String {
    match s.char_indices().nth(max_chars) {
        Some((byte_index, _)) => s[..byte_index].to_string(),
        None => s.to_string(),
    }
}

fn coordinator_turn_message(event: &ClaudeHookEvent, input: &serde_json::Value) -> Option<serde_json::Value> {
    let mut message = serde_json::json!({ "type": "coordinator_claude_turn", "session_id": input["session_id"] });
    match event {
        ClaudeHookEvent::UserPromptSubmit => message["request"] = input["prompt"].clone(),
        ClaudeHookEvent::Stop => message["response"] = input["last_assistant_message"].clone(),
        _ => return None,
    }
    Some(message)
}

fn claude_stop_title(message: &str) -> Option<String> {
    let line = message.lines().find_map(|line| {
        let line = line.trim().trim_start_matches(['#', '>', '-', '*', ' ']);
        let line = line.replace(['`', '*'], "");
        let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
        (!line.is_empty()).then_some(line)
    })?;
    let mut title = truncate_string(&line, 120);
    if line.chars().count() > 120 {
        title.push('…');
    }
    Some(title)
}

#[cfg(test)]
mod claude_stop_title_tests {
    #[test]
    fn coordinator_hook_keeps_full_unicode_source() {
        let text = "長い依頼と結果。\n".repeat(10000);
        let input = serde_json::json!({"session_id":"session", "prompt":text, "last_assistant_message":text});
        let request = super::coordinator_turn_message(&super::ClaudeHookEvent::UserPromptSubmit, &input).expect("request");
        let response = super::coordinator_turn_message(&super::ClaudeHookEvent::Stop, &input).expect("response");
        assert_eq!(request["request"], input["prompt"]);
        assert_eq!(response["response"], input["last_assistant_message"]);
        assert!(super::coordinator_turn_message(&super::ClaudeHookEvent::SessionStart, &input).is_none());
    }

    #[test]
    fn plan_cli_requires_revision_for_an_existing_plan() -> anyhow::Result<()> {
        use clap::Parser as _;
        let parse = |args: &[&str]| super::Args::try_parse_from(args).map(|args| args.command);
        assert!(parse(&["agentium", "plan", "list"]).is_ok());
        assert!(parse(&["agentium", "plan", "set", "--id", "plan", "--json", "{}"]).is_err());
        assert!(parse(&["agentium", "plan", "take", "plan"]).is_err());
        assert!(parse(&["agentium", "plan", "propose", "plan", "--revision", "1", "add a check"]).is_ok());
        let command = parse(&["agentium", "plan", "set", "--id", "plan", "--revision", "7", "--json", "{}", "--resolve", "proposal"]).expect("valid update");
        let Some(super::Command::Plan { action }) = command else {
            anyhow::bail!("expected the plan command");
        };
        let request = action.request(std::io::empty())?;
        assert_eq!(request["type"], "plan_set");
        assert_eq!(request["revision"], 7);
        assert_eq!(request["resolve"], serde_json::json!(["proposal"]));
        Ok(())
    }

    #[test]
    fn plan_history_is_opt_in_and_archive_commands_require_a_revision() -> anyhow::Result<()> {
        use clap::Parser as _;
        let request = |args: &[&str]| -> anyhow::Result<serde_json::Value> {
            let Some(super::Command::Plan { action }) = super::Args::try_parse_from(args)?.command else {
                anyhow::bail!("expected the plan command");
            };
            action.request(std::io::empty())
        };
        assert_eq!(request(&["agentium", "plan", "list"])?["all"], false);
        assert_eq!(request(&["agentium", "plan", "list", "--all"])?["all"], true);
        for action in ["archive", "unarchive"] {
            assert!(request(&["agentium", "plan", action, "plan"]).is_err());
            assert!(request(&["agentium", "plan", action, "--revision", "7"]).is_err());
            assert_eq!(
                request(&["agentium", "plan", action, "plan", "--revision", "7"])?,
                serde_json::json!({"type":format!("plan_{action}"),"id":"plan","revision":7})
            );
        }
        Ok(())
    }

    #[test]
    fn plan_patch_requires_a_target_and_forwards_partial_fields_and_reviews() -> anyhow::Result<()> {
        use clap::Parser as _;
        let parse = |args: &[&str]| super::Args::try_parse_from(args).map(|args| args.command);
        assert!(parse(&["agentium", "plan", "patch", "--revision", "2", "--json", "{}"]).is_err());
        assert!(parse(&["agentium", "plan", "patch", "--id", "plan", "--json", "{}"]).is_err());
        let changes = serde_json::json!({"steps":[{"id":"dev","status":"done","reason":null}]});
        let command = parse(&[
            "agentium", "plan", "patch", "--id", "plan", "--revision", "2",
            "--json", &changes.to_string(), "--resolve", "first", "--resolve", "second",
        ])?;
        let Some(super::Command::Plan { action }) = command else {
            anyhow::bail!("expected the plan command");
        };
        assert_eq!(action.request(std::io::empty())?, serde_json::json!({
            "type":"plan_patch","id":"plan","revision":2,"patch":changes,
            "show_changed":false,"resolve":["first","second"]
        }));
        Ok(())
    }

    #[test]
    fn plan_commands_read_json_from_stdin_only_for_a_dash() -> anyhow::Result<()> {
        use clap::Parser as _;
        let request = |args: &[&str], input: &str| -> anyhow::Result<serde_json::Value> {
            let Some(super::Command::Plan { action }) = super::Args::try_parse_from(args)?.command else {
                anyhow::bail!("expected the plan command");
            };
            action.request(input.as_bytes())
        };
        let set = ["agentium", "plan", "set", "--json", "-"];
        let patch = [
            "agentium", "plan", "patch", "--id", "plan", "--revision", "2",
            "--json", "-", "--show-changed",
        ];
        let input = r#"{"goal":"Don't expand $path<.+>"}"#;
        assert_eq!(request(&set, input)?["document"]["goal"], "Don't expand $path<.+>");
        let result = request(&patch, input)?;
        assert_eq!(result["patch"]["goal"], "Don't expand $path<.+>");
        assert_eq!(result["show_changed"], true);
        assert!(request(&set, "").is_err());
        assert!(request(&patch, "{} {}").is_err());
        assert!(request(&["agentium", "plan", "set", "--json", "{}", "--show-changed"], "").is_err());
        Ok(())
    }

    #[test]
    fn removed_summary_command_is_rejected() {
        use clap::Parser as _;
        assert!(super::Args::try_parse_from(["agentium", "coordinator", "summary", "set"]).is_err());
    }

    #[test]
    fn hub_answers_take_a_choice_with_a_note_or_a_text() {
        use clap::Parser as _;
        let parse = |args: &[&str]| super::Args::try_parse_from(args).map(|args| args.command);
        assert!(matches!(
            parse(&["agentium", "hub", "answer", "--question", "41", "--choice", "2", "--note", "after lunch"]),
            Ok(Some(super::Command::Hub {
                action: super::HubAction::Answer { question: 41, choice: Some(2), .. }
            }))
        ));
        assert!(parse(&["agentium", "hub", "answer", "--question", "41", "--text", "UTC"]).is_ok());
        assert!(parse(&["agentium", "hub", "answer", "--question", "41"]).is_err());
        assert!(parse(&["agentium", "hub", "answer", "--question", "41", "--choice", "1", "--text", "x"]).is_err());
        assert!(parse(&["agentium", "hub", "answer", "--question", "41", "--text", "x", "--note", "y"]).is_err());
        assert!(matches!(
            parse(&["agentium", "hub", "ack", "--batch", "b"]),
            Ok(Some(super::Command::Hub { action: super::HubAction::Ack { .. } }))
        ));
        assert!(parse(&["agentium", "task", "info", "--task", "1f2e"]).is_ok());
    }

    use super::claude_stop_title;

    #[test]
    fn uses_response_without_splitting_file_names() {
        assert_eq!(
            claude_stop_title("\n- Added `fib_memo` to **fib.py**.\nTests pass."),
            Some("Added fib_memo to fib.py.".into())
        );
    }

    #[test]
    fn skips_empty_markdown_lines() {
        assert_eq!(
            claude_stop_title("\n### \n> 完了しました。"),
            Some("完了しました。".into())
        );
        assert_eq!(claude_stop_title(" \n***\n"), None);
    }

    #[test]
    fn truncates_unicode_without_breaking_characters() {
        assert_eq!(
            claude_stop_title(&"あ".repeat(121)),
            Some(format!("{}…", "あ".repeat(120)))
        );
        assert_eq!(claude_stop_title(&"あ".repeat(120)), Some("あ".repeat(120)));
    }
}

/// Extract the plain user-authored text from a `type: "user"` entry's
/// `message.content`. Returns `None` if there is no text to search.
///
/// `content` is either a string (legacy) or an array of parts. Array parts
/// with `type == "tool_result"` are excluded per the grep spec; we only keep
/// `type == "text"` parts.
fn extract_user_text(content: &serde_json::Value) -> Option<String> {
    if let Some(s) = content.as_str() {
        return Some(s.to_string());
    }
    let arr = content.as_array()?;
    let mut buf = String::new();
    for part in arr {
        if part.get("type").and_then(|v| v.as_str()) == Some("text")
            && let Some(text) = part.get("text").and_then(|v| v.as_str())
        {
            if !buf.is_empty() {
                buf.push('\n');
            }
            buf.push_str(text);
        }
    }
    if buf.is_empty() { None } else { Some(buf) }
}

/// Extract the plain text authored by the assistant from a `type: "assistant"`
/// entry's `message.content`. Skips reasoning (`thinking`) and tool calls
/// (`tool_use`, `server_tool_use`) per the grep spec.
fn extract_assistant_text(content: &serde_json::Value) -> Option<String> {
    let arr = content.as_array()?;
    let mut buf = String::new();
    for part in arr {
        if part.get("type").and_then(|v| v.as_str()) == Some("text")
            && let Some(text) = part.get("text").and_then(|v| v.as_str())
        {
            if !buf.is_empty() {
                buf.push('\n');
            }
            buf.push_str(text);
        }
    }
    if buf.is_empty() { None } else { Some(buf) }
}

/// Render a line with all regex matches highlighted using ANSI
/// "yellow background + black foreground" — matches ripgrep's default.
fn highlight_matches(line: &str, regex: &regex::Regex) -> String {
    let mut out = String::with_capacity(line.len() + 16);
    let mut cursor = 0;
    for m in regex.find_iter(line) {
        if m.start() < cursor {
            // zero-width or overlapping match safety; stop to avoid infinite writes
            continue;
        }
        out.push_str(&line[cursor..m.start()]);
        out.push_str("\x1b[30;43m");
        out.push_str(&line[m.start()..m.end()]);
        out.push_str("\x1b[0m");
        cursor = m.end();
        if m.start() == m.end() {
            // zero-width match: advance by one char to avoid looping
            if let Some((next_idx, _)) = line[cursor..].char_indices().nth(1) {
                out.push_str(&line[cursor..cursor + next_idx]);
                cursor += next_idx;
            } else {
                break;
            }
        }
    }
    out.push_str(&line[cursor..]);
    out
}

async fn run_codex_grep(
    pattern: &str,
    only_current: bool,
    ignore_case: bool,
) -> anyhow::Result<bool> {
    use std::io::IsTerminal as _;
    let regex = regex::RegexBuilder::new(pattern)
        .case_insensitive(ignore_case)
        .build()?;
    let paths = resolve_worktree_paths(only_current)?;
    let mut client =
        agentium::codex_native::Client::connect(&std::env::current_dir()?, Default::default())
            .await?;
    let color = std::io::stdout().is_terminal();
    let mut found = false;
    for session in client.sessions().await? {
        let cwd = session.cwd.canonicalize().unwrap_or(session.cwd);
        if !paths.iter().any(|path| cwd == std::path::Path::new(path)) {
            continue;
        }
        let messages = client.messages(session.id).await?;
        let mut output = std::io::stdout().lock();
        for message in messages {
            let Some(line) = message.text.lines().find(|line| regex.is_match(line)) else {
                continue;
            };
            let timestamp = message
                .timestamp
                .and_then(|time| chrono::DateTime::from_timestamp(time, 0))
                .map(|time| time.to_rfc3339())
                .unwrap_or_default();
            let prefix = format!(
                "{}:{}:{}:{timestamp}",
                session.id, message.turn, message.role
            );
            if color {
                writeln!(
                    output,
                    "\x1b[33m{prefix}:\x1b[0m{}",
                    highlight_matches(line, &regex)
                )?;
            } else {
                writeln!(output, "{prefix}:{line}")?;
            }
            found = true;
        }
    }
    Ok(found)
}

fn run_claude_grep(pattern: &str, only_current_worktree: bool, ignore_case: bool) {
    use std::io::{IsTerminal, Write};

    let regex = match regex::RegexBuilder::new(pattern)
        .case_insensitive(ignore_case)
        .build()
    {
        Ok(r) => r,
        Err(err) => {
            eprintln!("error: invalid regex '{pattern}': {err}");
            std::process::exit(2);
        }
    };

    let worktree_paths = match resolve_worktree_paths(only_current_worktree) {
        Ok(paths) => paths,
        Err(err) => {
            eprintln!("Error: {err}");
            std::process::exit(1);
        }
    };

    let projects_root = util::paths::home_dir().join(".claude").join("projects");
    let use_color = std::io::stdout().is_terminal();

    let stdout = std::io::stdout();
    let mut out = std::io::BufWriter::new(stdout.lock());

    let mut any_match = false;
    let mut any_file_printed = false;

    for worktree_path in &worktree_paths {
        let dir_name = claude_project_dir_name(worktree_path);
        let project_dir = projects_root.join(&dir_name);

        let entries = match std::fs::read_dir(&project_dir) {
            Ok(e) => e,
            Err(_) => continue,
        };

        let mut jsonl_files: Vec<PathBuf> = entries
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("jsonl"))
            .collect();
        jsonl_files.sort();

        for file_path in &jsonl_files {
            let content = match std::fs::read_to_string(file_path) {
                Ok(c) => c,
                Err(_) => continue,
            };
            let file_str = file_path.to_string_lossy();
            let mut file_header_printed = false;

            for (line_index, raw_line) in content.lines().enumerate() {
                let line_no = line_index + 1;
                if raw_line.is_empty() {
                    continue;
                }
                let json: serde_json::Value = match serde_json::from_str(raw_line) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                let entry_type = json.get("type").and_then(|v| v.as_str()).unwrap_or("");
                let text = match entry_type {
                    "user" => extract_user_text(&json["message"]["content"]),
                    "assistant" => extract_assistant_text(&json["message"]["content"]),
                    _ => continue,
                };
                let Some(text) = text else { continue };

                // Per spec: show the first matching line only.
                let Some(matched_line) = text.lines().find(|l| regex.is_match(l)) else {
                    continue;
                };

                let timestamp = json
                    .get("timestamp")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let role = entry_type;

                any_match = true;

                if use_color {
                    if !file_header_printed {
                        if any_file_printed {
                            let _ = writeln!(out);
                        }
                        let _ = writeln!(out, "\x1b[31m{}\x1b[0m", file_str);
                        file_header_printed = true;
                        any_file_printed = true;
                    }
                    let highlighted = highlight_matches(matched_line, &regex);
                    let _ = writeln!(
                        out,
                        "\x1b[33m{}:{}:{}:\x1b[0m{}",
                        line_no, role, timestamp, highlighted
                    );
                } else {
                    let _ = writeln!(
                        out,
                        "{}:{}:{}:{}:{}",
                        file_str, line_no, role, timestamp, matched_line
                    );
                }
            }
        }
    }

    let _ = out.flush();

    if !any_match {
        std::process::exit(1);
    }
}

/// Resolve canonical paths to search in `~/.claude/projects/`.
///
/// With `only_current: true`, returns only the current worktree. Otherwise
/// returns every worktree of the current git repository via
/// `git worktree list --porcelain`.
fn resolve_worktree_paths(only_current: bool) -> anyhow::Result<Vec<String>> {
    if only_current {
        let current = std::env::current_dir()?;
        let canonical = std::fs::canonicalize(&current)?;
        return Ok(vec![canonical.to_string_lossy().into_owned()]);
    }

    // Blocking is fine here: this runs in the synchronous CLI path, not in the app.
    #[allow(clippy::disallowed_methods)]
    let output = std::process::Command::new("git")
        .args(["worktree", "list", "--porcelain"])
        .output()?;
    if !output.status.success() {
        return Err(anyhow::anyhow!(
            "`git worktree list` failed (not inside a git repository?)"
        ));
    }
    let paths: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .filter_map(|p| std::fs::canonicalize(p).ok())
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    if paths.is_empty() {
        return Err(anyhow::anyhow!(
            "not inside a git repository or no worktrees found"
        ));
    }
    Ok(paths)
}

/// Convert a filesystem path to the corresponding directory name under
/// `~/.claude/projects/`. Claude Code replaces every character outside
/// `[A-Za-z0-9]` with `-`.
fn claude_project_dir_name(path: &str) -> String {
    path.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

fn agentium_socket_path() -> PathBuf {
    util::paths::home_dir()
        .join(".local")
        .join("share")
        .join("agentium")
        .join("agentium.sock")
}

/// Stream socket for CLI requests that need a reply (`tab self`, `tab list`, `tab send-message`).
fn agentium_cli_socket_path() -> PathBuf {
    util::paths::home_dir()
        .join(".local")
        .join("share")
        .join("agentium")
        .join("agentium-cli.sock")
}

/// Sends one request over the CLI socket. Returns `None` when no Agentium
/// instance is listening (`NotFound` / `ConnectionRefused`, the same check
/// `dispatch_task_commands` uses) so callers can fall back to reading state
/// directly. Any other connect failure, or an `ok: false` reply, is an error
/// with no fallback: a second writer must never race the running app.
fn cli_request_if_running(
    mut request: serde_json::Value,
) -> anyhow::Result<Option<serde_json::Value>> {
    use anyhow::Context as _;
    request["ancestor_pids"] = serde_json::json!(get_ancestor_pids());
    if let Ok(thread_id) = std::env::var("CODEX_THREAD_ID") {
        request["codex_thread_id"] = serde_json::json!(thread_id);
    }
    if let Ok(cwd) = std::env::current_dir().and_then(std::fs::canonicalize) {
        request["cwd"] = serde_json::json!(cwd);
    }
    let socket_path = agentium_cli_socket_path();
    let mut stream = match UnixStream::connect(&socket_path) {
        Ok(stream) => stream,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Ok(None);
        }
        Err(error) => {
            return Err(anyhow::Error::from(error)
                .context(format!("cannot reach Agentium at {}", socket_path.display())));
        }
    };
    if request["type"].as_str() == Some("coordinator_claude_turn") {
        let timeout = Some(std::time::Duration::from_secs(3));
        stream.set_read_timeout(timeout)?;
        stream.set_write_timeout(timeout)?;
    }
    stream.write_all(request.to_string().as_bytes())?;
    stream.shutdown(std::net::Shutdown::Write)?;
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    let response: serde_json::Value =
        serde_json::from_str(&response).context("malformed reply from Agentium")?;
    if response["ok"].as_bool() == Some(true) {
        Ok(Some(response))
    } else {
        anyhow::bail!(
            "{}",
            response["error"].as_str().unwrap_or("request failed")
        )
    }
}

/// Sends one request that always requires a running Agentium (the `tab_*`
/// commands have no direct-file fallback, unlike `task info` / `task list`).
fn cli_request(request: serde_json::Value) -> anyhow::Result<serde_json::Value> {
    cli_request_if_running(request)?.ok_or_else(|| {
        anyhow::anyhow!(
            "cannot reach Agentium at {}",
            agentium_cli_socket_path().display()
        )
    })
}

fn run_backlog_action(action: BacklogAction) -> anyhow::Result<()> {
    match action {
        BacklogAction::Login { space } => {
            let space = agentium::backlog::normalize_space_host(&space)?;
            eprintln!(
                "Register a personal OAuth app at https://backlog.com/ja/developer/\nRedirect URI: {}",
                agentium::backlog::REDIRECT_URI
            );
            let client_id = read_backlog_field("Client ID")?;
            let client_secret = read_backlog_field("Client Secret")?;
            eprintln!("Authorize Agentium in your browser to sign in to {space}.");
            let response = cli_request(serde_json::json!({
                "type": "backlog_oauth_login",
                "space": space,
                "client_id": client_id,
                "client_secret": client_secret,
            }))?;
            println!(
                "Signed in to {space} as {}",
                response["user"].as_str().unwrap_or_default()
            );
        }
        BacklogAction::Logout => {
            cli_request(serde_json::json!({ "type": "backlog_logout" }))?;
            println!("Removed local Backlog OAuth credentials");
        }
    }
    Ok(())
}

fn read_backlog_field(label: &str) -> anyhow::Result<String> {
    let stdin = std::io::stdin();
    let mut line = String::new();
    if std::io::IsTerminal::is_terminal(&stdin) {
        eprint!("{label}: ");
        let _echo_off = TerminalEchoOff::new()?;
        stdin.read_line(&mut line)?;
        eprintln!();
    } else {
        stdin.read_line(&mut line)?;
    }
    let value = line.trim().to_string();
    anyhow::ensure!(!value.is_empty(), "no {label} was given on stdin");
    Ok(value)
}

/// Turns off echo on the terminal at stdin until dropped.
struct TerminalEchoOff {
    original: libc::termios,
}

impl TerminalEchoOff {
    fn new() -> anyhow::Result<Self> {
        let mut original = std::mem::MaybeUninit::<libc::termios>::uninit();
        // SAFETY: `tcgetattr` fills `original` when it returns 0.
        if unsafe { libc::tcgetattr(libc::STDIN_FILENO, original.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        // SAFETY: initialized by the successful `tcgetattr` above.
        let original = unsafe { original.assume_init() };
        let mut silent = original;
        silent.c_lflag &= !libc::ECHO;
        // SAFETY: `silent` is a valid `termios` copied from the terminal's own.
        if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &silent) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(Self { original })
    }
}

impl Drop for TerminalEchoOff {
    fn drop(&mut self) {
        // SAFETY: restores the attributes `new` read from this terminal.
        if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.original) } != 0 {
            eprintln!(
                "warning: could not turn terminal echo back on: {}",
                std::io::Error::last_os_error()
            );
        }
    }
}

fn run_tab_action(action: TabAction) -> anyhow::Result<()> {
    match action {
        TabAction::New {
            r#type,
            resume,
            title,
            arena,
            command,
        } => {
            anyhow::ensure!(
                resume.is_none() || matches!(r#type, PaneContentType::Codex),
                "--resume requires --type codex"
            );
            let content_type_str = match r#type {
                PaneContentType::Codex => "codex",
                PaneContentType::Terminal => "terminal",
                PaneContentType::Diff => "diff",
                PaneContentType::BranchDiff => "branch-diff",
                PaneContentType::GitStatus => "git-status",
                PaneContentType::ProjectSearch => "project-search",
                PaneContentType::GitGraph => "git-graph",
            };
            let arena = arena
                .map(|path| canonicalize_existing_path(&path))
                .transpose()?;
            cli_request(serde_json::json!({
                "type": "tab_new",
                "resume": resume,
                "content_type": content_type_str,
                "title": title,
                "arena": arena,
                "command": command,
            }))?;
            Ok(())
        }
        TabAction::SendMessage {
            steer,
            title,
            arena,
            submit,
            from,
            message,
        } => {
            let arena = arena
                .map(|path| canonicalize_existing_path(&path))
                .transpose()?;
            let response = cli_request(serde_json::json!({
                "type": "tab_send_message",
                "steer": steer,
                "title": title,
                "arena": arena,
                "submit": submit,
                "from": from,
                "text": message,
            }))?;
            if let Some(warning) = response["warning"].as_str() {
                eprintln!("warning: {warning}");
            }
            Ok(())
        }
        TabAction::Log {
            title,
            arena,
            lines,
        } => {
            let arena = arena
                .map(|path| canonicalize_existing_path(&path))
                .transpose()?;
            let response = cli_request(serde_json::json!({
                "type": "tab_log",
                "title": title,
                "arena": arena,
                "lines": lines,
            }))?;
            print!("{}", response["text"].as_str().unwrap_or_default());
            Ok(())
        }
        TabAction::SelfTab { json } => {
            let response = cli_request(serde_json::json!({ "type": "tab_self" }))?;
            if json {
                println!("{}", response["tab"]);
            } else {
                println!("{}", response["tab"]["title"].as_str().unwrap_or_default());
            }
            Ok(())
        }
        TabAction::List { arena, json } => {
            let arena = arena
                .map(|path| canonicalize_existing_path(&path))
                .transpose()?;
            let response =
                cli_request(serde_json::json!({ "type": "tab_list", "arena": arena }))?;
            if json {
                println!("{}", response["tabs"]);
            } else if let Some(tabs) = response["tabs"].as_array() {
                for tab in tabs {
                    println!(
                        "{}\t{}\t{}",
                        tab["title"].as_str().unwrap_or_default(),
                        tab["kind"].as_str().unwrap_or_default(),
                        tab["state"].as_str().unwrap_or("-"),
                    );
                }
            }
            Ok(())
        }
    }
}

/// Holds the PermissionRequest hook open until the user answers in the Inbox,
/// then prints the decision for Claude Code. Claude keeps its own dialog up
/// meanwhile and takes whichever answer comes first, so printing nothing (no
/// Agentium, the request was dropped, or the user answered in the terminal)
/// leaves the dialog in charge.
fn print_inbox_permission_decision(hook_input: &serde_json::Value) {
    // Questions are answered through the Inbox's decision lane, and allowing
    // one without `answers` would submit it empty.
    if hook_input["tool_name"].as_str() == Some("AskUserQuestion") {
        return;
    }
    let response = cli_request_if_running(serde_json::json!({
        "type": "permission_request",
        "session_id": hook_input["session_id"],
        "tool_name": hook_input["tool_name"],
        "tool_input": hook_input["tool_input"],
        "permission_suggestions": hook_input["permission_suggestions"],
    }));
    let decision = match response {
        Ok(Some(response)) => response["decision"].clone(),
        Ok(None) => return,
        Err(error) => {
            eprintln!("agentium: permission request not answered from the Inbox: {error:#}");
            return;
        }
    };
    if decision.is_object() {
        println!(
            "{}",
            serde_json::json!({
                "hookSpecificOutput": {
                    "hookEventName": "PermissionRequest",
                    "decision": decision,
                }
            })
        );
    }
}

fn inbox_option_json(option: &str) -> serde_json::Value {
    match option.split_once("::") {
        Some((label, description)) => serde_json::json!({
            "label": label.trim(),
            "description": description.trim(),
        }),
        None => serde_json::json!({ "label": option.trim() }),
    }
}

/// `TITLE :: DETAIL` into a `todo_add` request; the split is the one
/// `todo ask --option` uses.
fn todo_add_request(
    kind: agentium::InboxTodoKind,
    text: &str,
    unassigned: bool,
) -> serde_json::Value {
    let option = inbox_option_json(text);
    serde_json::json!({
        "type": "todo_add",
        "kind": kind,
        "title": option["label"],
        "detail": option["description"],
        "unassigned": unassigned,
    })
}

fn print_todo_entries(items: &[agentium::TodoListEntry]) {
    for item in items {
        let kind = match item.kind {
            agentium::InboxTodoKind::UserTask => "user task",
            agentium::InboxTodoKind::Proposal => "proposal",
        };
        let state = match item.state {
            agentium::TodoState::Open => "open",
            agentium::TodoState::Assigned => "assigned",
            agentium::TodoState::Requested => "requested",
            agentium::TodoState::Done => "done",
        };
        let assignees = if item.assignees.is_empty() {
            "unassigned".to_string()
        } else {
            item.assignees.join(", ")
        };
        let mine = if item.mine { " (yours)" } else { "" };
        let state = if item.aside {
            format!("{state}, off task")
        } else if item.stale {
            format!("{state}, stale")
        } else {
            state.to_string()
        };
        match &item.detail {
            Some(detail) => println!(
                "#{} [{kind}, {state}] {} :: {detail} — {assignees}{mine}",
                item.id, item.title
            ),
            None => println!(
                "#{} [{kind}, {state}] {} — {assignees}{mine}",
                item.id, item.title
            ),
        }
        if let Some(condition) = &item.condition {
            println!("    Condition: {condition}");
        }
    }
}

fn write_todo_questions(
    output: &mut impl std::io::Write,
    response: &serde_json::Value,
) -> std::io::Result<()> {
    for field in ["questions", "resolved_questions"] {
        let Some(questions) = response[field].as_array() else {
            continue;
        };
        for question in questions {
            let owner = question["owner"].as_str().unwrap_or("Agent");
            let access = if question["own"].as_bool() == Some(true) {
                "this tab"
            } else {
                "read-only"
            };
            writeln!(
                output,
                "Question #{} · {owner} ({access}): {}",
                question["id"],
                question["question"].as_str().unwrap_or_default()
            )?;
            if let Some(resolution) = question["resolution"].as_str() {
                for line in resolution.lines() {
                    writeln!(output, "  {line}")?;
                }
                continue;
            }
            if let Some(context) = question["context"].as_str() {
                writeln!(output, "  {context}")?;
            }
            if let Some(options) = question["options"].as_array() {
                for (index, option) in options.iter().enumerate() {
                    let recommended = if question["recommended"].as_u64() == Some(index as u64) {
                        " (recommended)"
                    } else {
                        ""
                    };
                    writeln!(
                        output,
                        "  {}. {}{recommended}",
                        index + 1,
                        option["label"].as_str().unwrap_or_default()
                    )?;
                }
            }
            if question["assumed"].as_bool() == Some(true) {
                writeln!(output, "  Continuing with the recommended option")?;
            }
        }
    }
    Ok(())
}

fn run_todo_action(action: TodoAction) -> anyhow::Result<()> {
    match action {
        TodoAction::Ask {
            question,
            context,
            options,
            recommended,
            assume,
        } => {
            let options: Vec<serde_json::Value> =
                options.iter().map(|option| inbox_option_json(option)).collect();
            if recommended == Some(0) {
                anyhow::bail!("--recommended is 1-based");
            }
            let response = cli_request(serde_json::json!({
                "type": "todo_ask",
                "question": question,
                "context": context,
                "options": options,
                "recommended": recommended.map(|number| number - 1),
                "assume": assume,
            }))?;
            if assume {
                println!(
                    "Asked in the Task Overview (question {}). Continue with the option you assumed; if the user picks another or adds a note, the answer will arrive as a new message.",
                    response["id"]
                );
            } else {
                println!(
                    "Asked in Task Overview (question {}). If you have a plan, link this question to the blocked step. End your turn and wait for the answer.",
                    response["id"]
                );
            }
            Ok(())
        }
        TodoAction::Add {
            user_task,
            proposal,
            unassigned,
        } => {
            let (kind, text) = match (user_task, proposal) {
                (Some(text), None) => (agentium::InboxTodoKind::UserTask, text),
                (None, Some(text)) => (agentium::InboxTodoKind::Proposal, text),
                _ => anyhow::bail!("give exactly one of --user-task or --proposal"),
            };
            agentium::validate_todo_title(inbox_option_json(&text)["label"].as_str().unwrap_or_default())?;
            let response = cli_request(todo_add_request(kind, &text, unassigned))?;
            println!(
                "To do #{} added{}.",
                response["id"],
                if unassigned { " (unassigned)" } else { "" }
            );
            Ok(())
        }
        TodoAction::Take { id } => {
            cli_request(serde_json::json!({ "type": "todo_take", "id": id }))?;
            println!("To do #{id} is yours; run `agentium todo done {id}` when finished.");
            Ok(())
        }
        TodoAction::Assign {
            id,
            to,
            arena,
            unassign,
        } => {
            if to.is_none() && !unassign {
                anyhow::bail!("give --to self, --to <tab title>, or --unassign");
            }
            cli_request(serde_json::json!({
                "type": "todo_assign",
                "id": id,
                "to": to,
                "arena": arena,
                "unassign": unassign,
            }))?;
            if unassign {
                println!("To do #{id}: this tab's agent is no longer assigned.");
            } else {
                println!("To do #{id} assigned.");
            }
            Ok(())
        }
        TodoAction::Done { id, note } => {
            cli_request(serde_json::json!({ "type": "todo_done", "id": id, "note": note }))?;
            println!("To do #{id} done.");
            Ok(())
        }
        TodoAction::Update { id, title, detail } => {
            if title.is_none() && detail.is_none() {
                anyhow::bail!("give --title and/or --detail");
            }
            cli_request(serde_json::json!({
                "type": "todo_update",
                "id": id,
                "title": title,
                "detail": detail,
            }))?;
            println!("To do #{id} updated.");
            Ok(())
        }
        TodoAction::Sort { ids, aside } => {
            if ids.is_empty() && aside.is_empty() {
                anyhow::bail!("give the id of every open item, from `agentium todo list`");
            }
            cli_request(serde_json::json!({
                "type": "todo_sort",
                "ids": ids,
                "aside": aside,
            }))?;
            println!("To do order saved.");
            Ok(())
        }
        TodoAction::List { all } => {
            let response = cli_request(serde_json::json!({ "type": "todo_list", "all": all }))?;
            let items: Vec<agentium::TodoListEntry> =
                serde_json::from_value(response["items"].clone())?;
            if items.is_empty() {
                println!("This task: no To do items.");
            } else {
                println!("This task:");
                print_todo_entries(&items);
            }
            write_todo_questions(&mut std::io::stdout().lock(), &response)?;
            Ok(())
        }
    }
}


enum IpcMessage {
    WorkspacePath(PathBuf),
    ClaudeSessionStart { session_id: String, ancestor_pids: Vec<u32> },
    ClaudeSessionEnd { session_id: String },
    ClaudeStop { session_id: String, ancestor_pids: Vec<u32>, title: String },
    ClaudeNotification { session_id: String, ancestor_pids: Vec<u32>, title: String },
    ClaudeUserPromptSubmit { session_id: String, ancestor_pids: Vec<u32>, prompt: String },
    ClaudePermissionRequest { session_id: String, ancestor_pids: Vec<u32> },
    ClaudePostToolUse { session_id: String, ancestor_pids: Vec<u32> },
    PaneSplit {
        direction: SplitDirection,
        content_type: agentium::PaneContentType,
        keep_focus: bool,
        command: Vec<String>,
    },
    /// A request from the CLI stream socket; the reply is written back on that connection.
    CliRequest {
        request: serde_json::Value,
        /// The connecting process's ancestry as seen by the kernel, unlike the
        /// request's self-reported `ancestor_pids`.
        peer_ancestor_pids: Vec<u32>,
        reply: std::sync::mpsc::Sender<serde_json::Value>,
    },
    ChangeTheme {
        name: String,
    },
    TaskCommand(agentium::board::TaskCommand),
    ClaudeStatusline {
        session_id: Option<String>,
        model: Option<String>,
        has_rate_limits: bool,
        five_hour_used_pct: f32,
        five_hour_resets_at: i64,
        seven_day_used_pct: f32,
        seven_day_resets_at: i64,
    },
}

fn claude_statusline_model(json: &serde_json::Value) -> Option<String> {
    ["display_name", "id"].into_iter().find_map(|key| {
        json["model"][key]
            .as_str()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(String::from)
    })
}

#[cfg(test)]
mod statusline_tests {
    #[test]
    fn model_prefers_display_name_and_falls_back_to_id() {
        let data = serde_json::json!({"model": {"id": "claude-model", "display_name": "Haiku"}});
        assert_eq!(super::claude_statusline_model(&data).as_deref(), Some("Haiku"));
        let data = serde_json::json!({"model": {"id": "claude-model", "display_name": " "}});
        assert_eq!(super::claude_statusline_model(&data).as_deref(), Some("claude-model"));
        assert_eq!(super::claude_statusline_model(&serde_json::json!({})), None);
    }
}

fn try_send_path_to_running_instance(
    socket_path: &PathBuf,
    workspace_path: &PathBuf,
) -> anyhow::Result<()> {
    let socket = UnixDatagram::unbound()?;
    socket.connect(socket_path)?;
    let path_bytes = workspace_path
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("path is not valid UTF-8"))?;
    socket.send(path_bytes.as_bytes())?;
    Ok(())
}

// Keep envelopes safely under the macOS unix datagram cap
// (`net.local.dgram.maxdgram` = 2048).
const MAX_TASK_DATAGRAM_BYTES: usize = 1900;

fn run_task_action(action: TaskAction) -> anyhow::Result<()> {
    use agentium::board::{self, TaskCommand};
    use anyhow::Context as _;

    match action {
        TaskAction::List { json } => {
            // A running Agentium's in-memory board is authoritative; without
            // one, board.json is the only copy there is.
            let tasks: Vec<board::BoardTask> =
                match cli_request_if_running(serde_json::json!({ "type": "task_list" }))? {
                    Some(response) => serde_json::from_value(response["tasks"].clone())
                        .context("malformed tasks in Agentium's reply")?,
                    None => board::load_board().tasks,
                };
            if json {
                println!("{}", serde_json::to_string_pretty(&tasks)?);
            } else {
                let active: Vec<&board::BoardTask> =
                    tasks.iter().filter(|task| !task.archived).collect();
                if active.is_empty() {
                    println!("(no tasks)");
                }
                for (index, task) in active.iter().enumerate() {
                    let mut line = format!("[{}] {}", index + 1, task.title);
                    if !task.issues.is_empty() {
                        let issues = task
                            .issues
                            .iter()
                            .map(|issue| issue.reference.short_label())
                            .collect::<Vec<_>>()
                            .join(", ");
                        line.push_str(&format!("  issues: {issues}"));
                    }
                    if !task.worktrees.is_empty() {
                        line.push_str(&format!("  worktrees: {}", task.worktrees.len()));
                    }
                    println!("{line}");
                }
            }
            Ok(())
        }
        TaskAction::Info {
            task,
            update,
            json,
            status_description,
        } => run_task_info(task.as_deref(), update, json, status_description),
        TaskAction::New {
            title,
            issue,
            arena,
        } => {
            let issues = issue
                .iter()
                .map(|input| board::parse_issue_ref(input))
                .collect::<anyhow::Result<Vec<_>>>()?;
            let worktrees = arena
                .iter()
                .map(|path| canonicalize_existing_path(path))
                .collect::<anyhow::Result<Vec<_>>>()?;
            let id = uuid::Uuid::new_v4();
            dispatch_task_commands(vec![TaskCommand::New {
                id,
                title: title.clone(),
                issues,
                worktrees,
            }])?;
            println!("created task {id}  {title}");
            Ok(())
        }
        TaskAction::AddIssue { issue, task } => {
            let board = board::load_board();
            let task_id = resolve_target_task(&board, task.as_deref())?;
            let issue = board::parse_issue_ref(&issue)?;
            let label = issue.reference.short_label();
            dispatch_task_commands(vec![TaskCommand::AddIssue { task_id, issue }])?;
            println!("added {label} to task {task_id}");
            Ok(())
        }
        TaskAction::AddArena { path, task } => {
            let board = board::load_board();
            let task_id = resolve_target_task(&board, task.as_deref())?;
            let path = match path {
                Some(path) => path,
                None => std::env::current_dir().context("cannot determine current directory")?,
            };
            let path = canonicalize_existing_path(&path)?;
            if let Some(task) = board.tasks.iter().find(|task| task.id == task_id) {
                if path_is_inside_task_worktrees(task, &path) {
                    let worktree = task
                        .worktrees
                        .iter()
                        .find(|worktree| path.starts_with(worktree))
                        .map(|worktree| worktree.display().to_string())
                        .unwrap_or_default();
                    anyhow::bail!(
                        "{} is inside worktree {worktree} which is already linked to this task",
                        path.display()
                    );
                }
            }
            dispatch_task_commands(vec![TaskCommand::AddArena {
                task_id,
                path: path.clone(),
            }])?;
            println!("linked {} to task {task_id}", path.display());
            Ok(())
        }
        TaskAction::AddPr { pr, task } => {
            let board = board::load_board();
            let task_id = resolve_target_task(&board, task.as_deref())?;
            let task = board
                .tasks
                .iter()
                .find(|candidate| candidate.id == task_id)
                .context("resolved task id not found in board")?;
            let reference = resolve_pr_reference(&pr)?;
            let label = reference.short_label();
            // A linked PR is shown inside the arena row of its repository, so
            // a repository no arena of the task points at would never be seen.
            let origins = worktree_origins(task);
            anyhow::ensure!(
                !origins.is_empty(),
                "task {:?} has no existing worktree to match {label} against",
                task.title
            );
            anyhow::ensure!(
                origins
                    .iter()
                    .any(|origin| agentium::pr_ref_matches_remote(&reference, origin)),
                "{label} belongs to a repository that is not linked to task {:?}; linked origins:\n{}",
                task.title,
                origins
                    .iter()
                    .map(|origin| format!("  {origin}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            );
            dispatch_task_commands(vec![TaskCommand::AddPr {
                task_id,
                pr: reference,
            }])?;
            println!("added {label} to task {task_id}");
            Ok(())
        }
        TaskAction::Done { task } => {
            let board = board::load_board();
            let task_id = board.resolve_task(&task)?;
            dispatch_task_commands(vec![TaskCommand::Archive { task_id }])?;
            println!("archived task {task_id}");
            Ok(())
        }
    }
}

fn canonicalize_existing_path(path: &std::path::Path) -> anyhow::Result<PathBuf> {
    use anyhow::Context as _;
    std::fs::canonicalize(path).with_context(|| format!("cannot resolve path '{}'", path.display()))
}

/// Thin wrapper around `Board::resolve_target` that supplies the CLI
/// process's own current directory when no selector is given. Only computes
/// `cwd` in that case, so a resolution by selector alone still works when the
/// current directory cannot be determined.
fn resolve_target_task(
    board: &agentium::board::Board,
    selector: Option<&str>,
) -> anyhow::Result<uuid::Uuid> {
    let cwd = match selector {
        Some(_) => None,
        None => {
            let cwd = std::env::current_dir()?;
            Some(std::fs::canonicalize(&cwd).unwrap_or(cwd))
        }
    };
    board.resolve_target(selector, cwd.as_deref())
}

/// True when `path` is the same as, or a subdirectory of, one of `task`'s
/// linked worktrees. Used to reject `add-arena` for a path already covered
/// by an existing worktree link.
fn path_is_inside_task_worktrees(task: &agentium::board::BoardTask, path: &std::path::Path) -> bool {
    task.worktrees.iter().any(|worktree| path.starts_with(worktree))
}

/// Resolve an `add-pr` CLI argument to a `PrRef`. A bare number is resolved
/// against the current directory's origin remote; anything else goes through
/// `board::parse_pr_ref`.
fn resolve_pr_reference(input: &str) -> anyhow::Result<agentium::board::PrRef> {
    use agentium::board;
    use anyhow::Context as _;

    let Ok(number) = input.trim().parse::<u32>() else {
        return board::parse_pr_ref(input);
    };

    let cwd = std::env::current_dir().context("cannot determine current directory")?;
    let origin = smol::block_on(agentium::git_remote_url(&cwd))
        .with_context(|| format!("no origin remote found in {}", cwd.display()))?;

    if let Some(remote) = agentium::parse_backlog_remote(&origin) {
        return Ok(board::PrRef::Backlog {
            web_host: remote.web_host,
            project: remote.project,
            repo: remote.repo,
            number,
        });
    }

    let browser_url = agentium::remote_url_to_browser_url(&origin);
    let owner_repo = browser_url.as_deref().and_then(github_owner_repo_from_browser_url);
    match owner_repo {
        Some(repo) => Ok(board::PrRef::GitHub { repo, number }),
        None => anyhow::bail!(
            "cannot infer the PR provider from origin {origin}; pass a URL or owner/repo#N"
        ),
    }
}

/// Extract `owner/repo` from a GitHub browser URL, requiring the host to be
/// exactly `github.com` and the path to have exactly two segments — a
/// same-shaped URL on another host (GitLab, a GitHub Enterprise instance)
/// must not be mistaken for a GitHub.com repository.
fn github_owner_repo_from_browser_url(url: &str) -> Option<String> {
    let rest = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://"))?;
    let (host, path) = rest.split_once('/')?;
    if host != "github.com" {
        return None;
    }
    let mut segments = path.trim_matches('/').split('/').filter(|segment| !segment.is_empty());
    let owner = segments.next()?;
    let repo = segments.next()?;
    if segments.next().is_some() {
        return None;
    }
    Some(format!("{owner}/{repo}"))
}

/// Extract the host portion of an `https://host/...` or `http://host/...` URL.
fn url_host(url: &str) -> Option<String> {
    let rest = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://"))?;
    let host = rest.split('/').next()?;
    (!host.is_empty()).then(|| host.to_string())
}

fn provider_label(provider: agentium::board::PrProvider) -> &'static str {
    match provider {
        agentium::board::PrProvider::GitHub => "github",
        agentium::board::PrProvider::Backlog => "backlog",
    }
}

fn pr_status_label(status: agentium::board::PrStatus) -> &'static str {
    match status {
        agentium::board::PrStatus::Draft => "draft",
        agentium::board::PrStatus::Open => "open",
        agentium::board::PrStatus::Merged => "merged",
        agentium::board::PrStatus::Closed => "closed",
        agentium::board::PrStatus::Conflicted => "conflicted",
    }
}

/// Origin URLs of the task's worktrees that exist on disk.
fn worktree_origins(task: &agentium::board::BoardTask) -> Vec<String> {
    task.worktrees
        .iter()
        .filter(|path| path.exists())
        .filter_map(|path| git_output(path, &["remote", "get-url", "origin"]))
        .collect()
}

fn cached_prs_for_path(
    cache: &HashMap<String, Vec<agentium::PrInfo>>,
    path: &std::path::Path,
) -> Vec<agentium::PrInfo> {
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    cache
        .get(&canonical.to_string_lossy().to_string())
        .cloned()
        .unwrap_or_default()
}

/// Run one synchronous git subprocess in `path` and return trimmed stdout on
/// success, or `None` on any failure (missing repo, no such remote, etc).
fn git_output(path: &std::path::Path, args: &[&str]) -> Option<String> {
    // Blocking is fine here: this runs in the synchronous CLI path, not in the app.
    #[allow(clippy::disallowed_methods)]
    let output = std::process::Command::new("git")
        .current_dir(path)
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!text.is_empty()).then_some(text)
}

fn short_uuid(id: uuid::Uuid) -> String {
    id.to_string().chars().take(8).collect()
}

/// Show the task containing the current directory (or `--task`): its issues
/// and its arenas with their PR state, marking PRs linked via `add-pr`. With a
/// running Agentium, the request (and any `--update` fetch) is handled by the
/// app over the CLI socket, which also writes the fetch results into its
/// normal state (board.json / pr_cache.json), same as PR polling. Without a
/// running instance, falls back to reading board.json / pr_cache.json
/// directly; `--update` has no such fallback (there is nothing to write the
/// fetch result's state into) and errors instead.
/// The status description is left out unless asked for: it is written for
/// the Task Coordinator, not for every agent that reads `task info`.
fn run_task_info(
    task: Option<&str>,
    update: bool,
    json: bool,
    with_status_description: bool,
) -> anyhow::Result<()> {
    use agentium::board;
    use anyhow::Context as _;

    let request = serde_json::json!({
        "type": "task_info",
        "task": task,
        "update": update,
    });

    match cli_request_if_running(request)? {
        Some(mut response) => {
            let index: Option<usize> = serde_json::from_value(response["index"].clone())
                .context("malformed index in Agentium's reply")?;
            let task: board::BoardTask = serde_json::from_value(response["task"].clone())
                .context("malformed task in Agentium's reply")?;
            let prs: HashMap<String, Vec<agentium::PrInfo>> =
                serde_json::from_value(response["prs"].clone())
                    .context("malformed prs in Agentium's reply")?;
            let warnings: Vec<String> = serde_json::from_value(response["warnings"].clone())
                .context("malformed warnings in Agentium's reply")?;
            // Printed before the `--json`/plain branch so both output modes
            // surface fetch warnings, not just the plain-text one.
            for warning in &warnings {
                eprintln!("{warning}");
            }
            let status_description: Option<String> =
                serde_json::from_value(response["status_description"].clone())
                    .context("malformed status description in Agentium's reply")?;
            if json {
                if !with_status_description
                    && let Some(object) = response.as_object_mut()
                {
                    object.remove("status_description");
                }
                println!("{}", serde_json::to_string_pretty(&response)?);
                return Ok(());
            }
            let status_description = status_description.filter(|_| with_status_description);
            print_task_info(index, &task, status_description.as_deref(), &prs, update);
            Ok(())
        }
        None => {
            anyhow::ensure!(!update, "task info --update requires a running Agentium");
            let board = board::load_board();
            let task_id = resolve_target_task(&board, task)?;
            let task = board
                .tasks
                .iter()
                .find(|candidate| candidate.id == task_id)
                .context("resolved task id not found in board")?;
            // 1-based, matching `task list` output and the `--task <N>` selector.
            let index = board
                .active_tasks()
                .position(|candidate| candidate.id == task_id)
                .map(|index| index + 1);
            let pr_cache = agentium::load_pr_cache();
            let prs: HashMap<String, Vec<agentium::PrInfo>> = task
                .worktrees
                .iter()
                .map(|worktree| {
                    let key = worktree.to_string_lossy().to_string();
                    (key, cached_prs_for_path(&pr_cache, worktree))
                })
                .collect();
            let status_description = task
                .status
                .as_deref()
                .and_then(|name| board.status(name))
                .and_then(|status| status.description.clone())
                .filter(|_| with_status_description);
            if json {
                let mut value = serde_json::json!({
                    "ok": true,
                    "index": index,
                    "task": task,
                    "prs": prs,
                    "warnings": Vec::<String>::new(),
                });
                if let Some(description) = &status_description {
                    value["status_description"] = serde_json::json!(description);
                }
                println!("{}", serde_json::to_string_pretty(&value)?);
                return Ok(());
            }
            print_task_info(index, task, status_description.as_deref(), &prs, update);
            Ok(())
        }
    }
}

fn task_status_text(status: Option<&str>, description: Option<&str>) -> Option<String> {
    let mut text = format!("status: {}", status?);
    for line in description.into_iter().flat_map(str::lines) {
        text.push('\n');
        if !line.is_empty() {
            text.push_str("  ");
            text.push_str(line);
        }
    }
    Some(text)
}

/// Prints one `task_info` result: header, issues (already merged with fresh
/// metadata when `update` fetched them — a running Agentium wrote that
/// straight into the `BoardTask` before replying), arenas with their PR
/// state, and unlinked PRs. Any fetch warnings are printed by the caller
/// before this runs, so they surface for `--json` too. Branch/sha/origin come
/// from a local git subprocess even with a running Agentium: bringing that
/// into the app would mean either blocking its foreground thread on a
/// subprocess or adding a whole new async round trip for no benefit.
fn print_task_info(
    index: Option<usize>,
    task: &agentium::board::BoardTask,
    status_description: Option<&str>,
    prs: &HashMap<String, Vec<agentium::PrInfo>>,
    update: bool,
) {
    match index {
        Some(index) => println!("[{}] {}  ({})", index, task.title, short_uuid(task.id)),
        None => println!("{}  ({})", task.title, short_uuid(task.id)),
    }
    if let Some(status) = task_status_text(task.status.as_deref(), status_description) {
        println!("{status}");
    }

    println!("issues:");
    if task.issues.is_empty() {
        println!("  (none)");
    } else {
        for issue in &task.issues {
            let label = issue.reference.short_label();
            let state = issue.state.as_deref().unwrap_or("?");
            let title = issue.title.as_deref().unwrap_or("");
            let url = issue.url.as_deref().unwrap_or("");
            println!("  {label}  {state}  {title}  {url}");
        }
    }

    println!("arenas:");
    if task.worktrees.is_empty() {
        println!("  (none)");
    } else {
        for path in &task.worktrees {
            if !path.exists() {
                println!("  {}  (missing)", path.display());
                continue;
            }

            let branch = git_output(path, &["rev-parse", "--abbrev-ref", "HEAD"]);
            let short_sha = git_output(path, &["rev-parse", "--short", "HEAD"]);
            let origin = git_output(path, &["remote", "get-url", "origin"]);
            let (host, provider) = match origin.as_deref() {
                Some(origin_url) => {
                    if let Some(remote) = agentium::parse_backlog_remote(origin_url) {
                        (remote.web_host, "backlog")
                    } else if let Some(browser_url) = agentium::remote_url_to_browser_url(origin_url) {
                        let host = url_host(&browser_url).unwrap_or_else(|| browser_url.clone());
                        let provider = if host == "github.com" { "github" } else { "unknown" };
                        (host, provider)
                    } else {
                        (origin_url.to_string(), "unknown")
                    }
                }
                None => ("?".to_string(), "unknown"),
            };
            println!(
                "  {}   {} @ {}   origin: {} ({})",
                path.display(),
                branch.as_deref().unwrap_or("?"),
                short_sha.as_deref().unwrap_or("?"),
                host,
                provider,
            );

            for pr in cached_prs_for_path(prs, path) {
                let linked = task.prs.iter().any(|reference| pr.is_reference(reference));
                println!(
                    "    {}  #{}  {}  {}  {}{}",
                    provider_label(pr.provider),
                    pr.number,
                    pr_status_label(pr.status),
                    pr.base_ref,
                    pr.title,
                    if linked { "  (linked)" } else { "" },
                );
            }
        }
    }

    // Linked PRs whose repository no existing worktree points at would never
    // surface in an arena row, so list them explicitly.
    let origins = worktree_origins(task);
    let unlinked: Vec<&agentium::board::PrRef> = task
        .prs
        .iter()
        .filter(|reference| {
            !origins
                .iter()
                .any(|origin| agentium::pr_ref_matches_remote(reference, origin))
        })
        .collect();
    if !unlinked.is_empty() {
        println!("unlinked:");
        for reference in unlinked {
            println!(
                "  {}  {}  {}",
                provider_label(reference.provider()),
                reference.short_label(),
                reference.html_url(),
            );
        }
    }

    if !update {
        println!("(PR/issue values are from the last fetch; pass --update to refresh)");
    }
}

#[cfg(all(test, target_os = "macos"))]
mod peer_pid_tests {
    use std::os::unix::net::{UnixListener, UnixStream};

    #[test]
    fn peer_pid_is_the_connecting_process() -> anyhow::Result<()> {
        let socket_path =
            std::env::temp_dir().join(format!("agentium-peer-pid-{}.sock", std::process::id()));
        let listener = UnixListener::bind(&socket_path)?;
        let _client = UnixStream::connect(&socket_path)?;
        let (server, _) = listener.accept()?;
        std::fs::remove_file(&socket_path)?;
        assert_eq!(super::peer_pid(&server)?, std::process::id());
        Ok(())
    }
}

#[cfg(test)]
mod inbox_cli_tests {
    use super::{Args, Command, TodoAction, inbox_option_json, todo_add_request};
    use clap::Parser as _;

    #[test]
    fn inbox_command_is_removed() {
        assert!(Args::try_parse_from(["agentium", "inbox", "ask", "Question?"]).is_err());
        assert!(Args::try_parse_from(["agentium", "todo", "ask", "Question?"]).is_ok());
    }

    #[test]
    fn inbox_ask_options_split_label_from_description() {
        let args = Args::try_parse_from([
            "agentium",
            "todo",
            "ask",
            "Close the month in JST or UTC?",
            "--option",
            "JST 0:00 :: matches the daily job",
            "--option",
            "UTC 0:00",
            "--option",
            "--assume :: keep going on the recommended answer",
            "--recommended",
            "1",
        ])
        .expect("todo ask arguments");
        let Some(Command::Todo {
            action: TodoAction::Ask { options, recommended, .. },
        }) = args.command
        else {
            panic!("expected todo ask");
        };
        assert_eq!(recommended, Some(1));
        assert_eq!(
            inbox_option_json(&options[0]),
            serde_json::json!({ "label": "JST 0:00", "description": "matches the daily job" })
        );
        assert_eq!(inbox_option_json(&options[1]), serde_json::json!({ "label": "UTC 0:00" }));
        assert_eq!(inbox_option_json(&options[2])["label"], "--assume");
    }

    #[test]
    fn todo_list_prints_saved_decisions_after_pending_questions() -> anyhow::Result<()> {
        let mut response = serde_json::json!({
            "questions": [{
                "id": 4, "question": "Time zone?", "owner": "agent", "own": false,
                "options": [{"label": "JST"}], "recommended": 0, "assumed": true,
            }],
        });
        let mut output = Vec::new();
        super::write_todo_questions(&mut output, &response)?;
        let pending = "Question #4 · agent (read-only): Time zone?\n  1. JST (recommended)\n  Continuing with the recommended option\n";
        assert_eq!(output, pending.as_bytes());

        response["resolved_questions"] = serde_json::json!([
            {"id": 3, "question": "Allow?", "owner": "inspector", "own": true,
             "resolution": "Answered: 承認\nNote: GET 200 only"},
            {"id": 2, "question": "When?", "owner": "agent", "own": false,
             "resolution": "Answered by Task Coordinator: Friday"},
            {"id": 1, "question": "Retry?", "owner": "agent", "own": false,
             "resolution": "Skipped · no answer sent"},
        ]);
        output.clear();
        super::write_todo_questions(&mut output, &response)?;
        assert_eq!(
            String::from_utf8(output)?,
            format!(
                "{pending}Question #3 · inspector (this tab): Allow?\n  Answered: 承認\n  Note: GET 200 only\n\
                 Question #2 · agent (read-only): When?\n  Answered by Task Coordinator: Friday\n\
                 Question #1 · agent (read-only): Retry?\n  Skipped · no answer sent\n"
            )
        );
        Ok(())
    }

    #[test]
    fn todo_set_and_clear_are_gone() {
        assert!(Args::try_parse_from(["agentium", "todo", "set", "--proposal", "x"]).is_err());
        assert!(Args::try_parse_from(["agentium", "todo", "clear"]).is_err());
    }

    #[test]
    fn todo_add_splits_title_from_detail_and_takes_one_kind() {
        let args = Args::try_parse_from([
            "agentium",
            "todo",
            "add",
            "--proposal",
            "Add GPUI tests :: rebinding, aging, badge",
            "--unassigned",
        ])
        .expect("todo add arguments");
        let Some(Command::Todo {
            action: TodoAction::Add { user_task, proposal, unassigned },
        }) = args.command
        else {
            panic!("expected todo add");
        };
        assert!(user_task.is_none() && unassigned);
        let request = todo_add_request(
            agentium::InboxTodoKind::Proposal,
            proposal.as_deref().unwrap_or_default(),
            unassigned,
        );
        assert_eq!(request["type"], "todo_add");
        assert_eq!(request["kind"], "proposal");
        assert_eq!(request["title"], "Add GPUI tests");
        assert_eq!(request["detail"], "rebinding, aging, badge");
        assert_eq!(request["unassigned"], true);
        let request = todo_add_request(agentium::InboxTodoKind::UserTask, "--assume support", false);
        assert_eq!(request["title"], "--assume support");
        assert!(request["detail"].is_null());

        assert!(Args::try_parse_from([
            "agentium", "todo", "add", "--proposal", "a", "--user-task", "b",
        ])
        .is_err());
    }

    #[test]
    fn todo_assign_names_a_target_or_unassigns() {
        let args = Args::try_parse_from([
            "agentium", "todo", "assign", "7", "--to", "Codex", "--arena", "/src/zed",
        ])
        .expect("todo assign arguments");
        assert!(matches!(
            args.command,
            Some(Command::Todo {
                action: TodoAction::Assign { id: 7, to: Some(_), arena: Some(_), unassign: false }
            })
        ));
        assert!(Args::try_parse_from(["agentium", "todo", "assign", "7", "--to", "self", "--unassign"]).is_err());
        assert!(Args::try_parse_from(["agentium", "todo", "assign", "7", "--arena", "/src/zed"]).is_err());
        assert!(Args::try_parse_from(["agentium", "todo", "done", "7", "--note", "pushed"]).is_ok());
        assert!(Args::try_parse_from(["agentium", "todo", "list", "--all"]).is_ok());
        assert!(Args::try_parse_from(["agentium", "todo", "sort", "12", "9", "--aside", "7", "3"]).is_ok());
        assert!(Args::try_parse_from(["agentium", "todo", "sort", "--aside", "7"]).is_ok());
    }

    #[test]
    fn inbox_ask_assume_requires_a_recommended_option() {
        assert!(Args::try_parse_from(["agentium", "todo", "ask", "Q?", "--assume"]).is_err());
        let args = Args::try_parse_from([
            "agentium", "todo", "ask", "Q?", "--option", "A", "--recommended", "1", "--assume",
        ])
        .expect("todo ask --assume arguments");
        assert!(matches!(
            args.command,
            Some(Command::Todo {
                action: TodoAction::Ask { assume: true, .. }
            })
        ));
    }
}

#[cfg(test)]
mod codex_cli_tests {
    use super::{Args, Command, PaneContentType, TabAction, parse_content_type};
    use clap::Parser as _;

    #[test]
    fn new_codex_and_steer_require_the_right_arguments() -> anyhow::Result<()> {
        let thread = uuid::Uuid::new_v4();
        let args = Args::try_parse_from([
            "agentium",
            "tab",
            "new",
            "--type",
            "codex",
            "--resume",
            &thread.to_string(),
        ])?;
        assert!(
            matches!(args.command, Some(Command::Tab { action: TabAction::New {
            r#type: PaneContentType::Codex, resume: Some(id), ..
        } }) if id == thread)
        );
        assert!(matches!(
            parse_content_type(Some("codex")),
            Some(agentium::PaneContentType::Codex { resume: None })
        ));
        let send = [
            "agentium",
            "tab",
            "send-message",
            "--title",
            "Reviewer",
            "hello",
            "--steer",
        ];
        assert!(Args::try_parse_from(send).is_ok());
        assert!(Args::try_parse_from(send.into_iter().chain(["--submit"])).is_err());
        assert!(Args::try_parse_from(["agentium", "codex", "grep", "-ci", "test"]).is_ok());
        Ok(())
    }
}

#[cfg(test)]
mod task_action_tests {
    use agentium::board::BoardTask;
    use clap::Parser as _;
    use std::path::PathBuf;

    use super::{Args, Command, TaskAction, path_is_inside_task_worktrees, task_status_text};

    #[test]
    fn task_info_prints_the_status_description_only_when_asked() {
        let parse = |args: &[&str]| match Args::try_parse_from(args) {
            Ok(Args {
                command:
                    Some(Command::Task {
                        action: TaskAction::Info { status_description, .. },
                    }),
                ..
            }) => status_description,
            _ => panic!("task info did not parse"),
        };
        assert!(!parse(&["agentium", "task", "info"]));
        assert!(parse(&["agentium", "task", "info", "--task", "1", "--status-description"]));

        assert_eq!(task_status_text(None, Some("Waiting for release")), None);
        assert_eq!(task_status_text(Some("WfR"), None).as_deref(), Some("status: WfR"));
        assert_eq!(
            task_status_text(Some("WfR"), Some("Waiting for release.\n\nPropose nothing.")).as_deref(),
            Some("status: WfR\n  Waiting for release.\n\n  Propose nothing.")
        );
    }

    fn task_with_worktrees(worktrees: Vec<PathBuf>) -> BoardTask {
        BoardTask {
            id: uuid::Uuid::new_v4(),
            title: "test task".to_string(),
            issues: Vec::new(),
            worktrees,
            archived: false,
            collapsed: false,
            status: None,
            prs: Vec::new(),
        }
    }

    #[test]
    fn detects_subdirectory_of_worktree() {
        let task = task_with_worktrees(vec![PathBuf::from("/repo/worktree")]);
        assert!(path_is_inside_task_worktrees(
            &task,
            &PathBuf::from("/repo/worktree/subdir")
        ));
    }

    #[test]
    fn detects_worktree_root_itself() {
        let task = task_with_worktrees(vec![PathBuf::from("/repo/worktree")]);
        assert!(path_is_inside_task_worktrees(&task, &PathBuf::from("/repo/worktree")));
    }

    #[test]
    fn rejects_unrelated_path() {
        let task = task_with_worktrees(vec![PathBuf::from("/repo/worktree")]);
        assert!(!path_is_inside_task_worktrees(&task, &PathBuf::from("/repo/other")));
    }
}

/// Send the commands to a running Agentium instance, or apply them to
/// board.json directly when no instance is listening. The file is never
/// written while an app instance is reachable, so there is always exactly
/// one writer.
fn dispatch_task_commands(commands: Vec<agentium::board::TaskCommand>) -> anyhow::Result<()> {
    use agentium::board::{self, TaskCommand};

    let mut queue = Vec::new();
    for command in commands {
        if task_command_envelope(&command)?.len() <= MAX_TASK_DATAGRAM_BYTES {
            queue.push(command);
            continue;
        }
        match command {
            // An oversized New is split into its parts so each datagram stays
            // under the size cap.
            TaskCommand::New {
                id,
                title,
                issues,
                worktrees,
            } => {
                queue.push(TaskCommand::New {
                    id,
                    title,
                    issues: Vec::new(),
                    worktrees: Vec::new(),
                });
                queue.extend(
                    issues
                        .into_iter()
                        .map(|issue| TaskCommand::AddIssue { task_id: id, issue }),
                );
                queue.extend(
                    worktrees
                        .into_iter()
                        .map(|path| TaskCommand::AddArena { task_id: id, path }),
                );
            }
            // Only `New` can be split; anything else oversized is caught by
            // the size check in the send branch (the direct-write path has no
            // size limit).
            other => queue.push(other),
        }
    }

    let socket = UnixDatagram::unbound()?;
    match socket.connect(agentium_socket_path()) {
        Ok(()) => {
            // The datagram cap only applies when handing off to a running app.
            for command in &queue {
                let size = task_command_envelope(command)?.len();
                anyhow::ensure!(
                    size <= MAX_TASK_DATAGRAM_BYTES,
                    "task command is too large to send ({size} bytes)"
                );
            }
            let total = queue.len();
            for (index, command) in queue.iter().enumerate() {
                let payload = task_command_envelope(command)?;
                socket.send(payload.as_bytes()).map_err(|error| {
                    anyhow::anyhow!(
                        "failed to send command {}/{total} to the running Agentium: {error}\
                         {}",
                        index + 1,
                        if index > 0 {
                            format!("\nnote: the first {index} command(s) were already sent and may have been applied")
                        } else {
                            String::new()
                        }
                    )
                })?;
            }
            Ok(())
        }
        // Fall back to writing the file only when no app can be listening
        // (missing or stale socket). Any other connect failure must not
        // create a second writer while an app may be running.
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            let mut board = board::load_board();
            for command in queue {
                board.apply(command)?;
            }
            board::write_board(&board)?;
            Ok(())
        }
        Err(error) => Err(anyhow::Error::from(error)
            .context("cannot reach the running Agentium over its IPC socket")),
    }
}

fn task_command_envelope(command: &agentium::board::TaskCommand) -> anyhow::Result<String> {
    Ok(serde_json::json!({
        "type": "task_command",
        "command": serde_json::to_value(command)?,
    })
    .to_string())
}

fn get_ancestor_pids() -> Vec<u32> {
    ancestor_pids_from(std::os::unix::process::parent_id())
}

/// `start` and its ancestors, at most 32 PIDs, stopping before launchd/init.
/// Deep enough that a Task Coordinator's subprocesses are still recognized as
/// its own: a caller identified as no one escapes the coordinator's limits.
fn ancestor_pids_from(start: u32) -> Vec<u32> {
    let mut pids = Vec::new();
    let mut current = start;
    for _ in 0..32 {
        if current <= 1 {
            break;
        }
        pids.push(current);
        match parent_pid(current) {
            Some(ppid) => current = ppid,
            None => break,
        }
    }
    pids
}

fn parent_pid(pid: u32) -> Option<u32> {
    // Blocking is fine here: callers are the synchronous CLI path and the CLI
    // socket's per-connection thread.
    #[allow(clippy::disallowed_methods)]
    let output = std::process::Command::new("ps")
        .args(["-o", "ppid=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    String::from_utf8(output.stdout).ok()?.trim().parse().ok()
}

#[cfg(target_os = "macos")]
fn peer_pid(stream: &UnixStream) -> std::io::Result<u32> {
    use std::os::fd::AsRawFd;
    let mut pid: libc::pid_t = 0;
    let mut length = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
    // SAFETY: `pid` and `length` outlive the call, and `length` is `pid`'s size.
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&raw mut pid).cast(),
            &mut length,
        )
    };
    if result == -1 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(pid as u32)
}

#[cfg(not(target_os = "macos"))]
fn peer_pid(_stream: &UnixStream) -> std::io::Result<u32> {
    Err(std::io::ErrorKind::Unsupported.into())
}

/// The kernel-reported ancestry of the process connected on `stream`, starting
/// at its parent (the connecting process is the CLI itself, never a tab shell).
/// Empty when the peer cannot be identified, so no sender verifies.
fn peer_ancestor_pids(stream: &UnixStream) -> Vec<u32> {
    match peer_pid(stream) {
        Ok(pid) => parent_pid(pid).map(ancestor_pids_from).unwrap_or_default(),
        Err(error) => {
            log::warn!("cannot identify the cli socket peer: {error}");
            Vec::new()
        }
    }
}

fn start_cli_listener(
    socket_path: PathBuf,
    msg_sender: futures::channel::mpsc::UnboundedSender<IpcMessage>,
) -> anyhow::Result<()> {
    if socket_path.exists() {
        match UnixStream::connect(&socket_path) {
            Ok(_) => {
                return Err(anyhow::anyhow!(
                    "another instance is already listening on the CLI socket"
                ));
            }
            Err(err) if err.kind() == std::io::ErrorKind::ConnectionRefused => {
                std::fs::remove_file(&socket_path)?;
            }
            Err(err) => return Err(err.into()),
        }
    }
    let listener = UnixListener::bind(&socket_path)?;
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            match stream {
                Ok(stream) => {
                    let msg_sender = msg_sender.clone();
                    std::thread::spawn(move || handle_cli_connection(stream, msg_sender));
                }
                Err(error) => log::warn!("cli socket accept failed: {error}"),
            }
        }
    });
    Ok(())
}

fn handle_cli_connection(
    mut stream: UnixStream,
    msg_sender: futures::channel::mpsc::UnboundedSender<IpcMessage>,
) {
    let response = cli_connection_reply(&mut stream, msg_sender).unwrap_or_else(|error| {
        serde_json::json!({ "ok": false, "error": format!("{error:#}") })
    });
    if let Err(error) = stream.write_all(response.to_string().as_bytes()) {
        log::warn!("cli socket reply failed: {error}");
    }
}

// `task_info --update` can run several `gh pr list` / Backlog PR list / issue
// fetches; 10s was enough only for the `tab_*` requests this socket used to
// carry. This timeout's job is just to not leak the connection thread if the
// foreground never replies (which only happens if the whole app is stuck), so
// 120s is fine even for the fast requests.
const CLI_REPLY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);
// A permission request waits for the user, who may be away for hours; the
// app drops the request (ending the wait) once the session moves on.
const PERMISSION_REPLY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

fn cli_connection_reply(
    stream: &mut UnixStream,
    msg_sender: futures::channel::mpsc::UnboundedSender<IpcMessage>,
) -> anyhow::Result<serde_json::Value> {
    // Walked before reading: the PID is only meaningful while the peer is
    // alive, and a sender that exits early could otherwise have its PID reused.
    let peer_ancestor_pids = peer_ancestor_pids(stream);
    stream.set_read_timeout(Some(std::time::Duration::from_secs(5)))?;
    let mut request = String::new();
    stream.read_to_string(&mut request)?;
    let request: serde_json::Value = serde_json::from_str(&request)?;
    let reply_timeout = match request["type"].as_str() {
        Some("permission_request") => PERMISSION_REPLY_TIMEOUT,
        Some("backlog_oauth_login") => std::time::Duration::from_secs(240),
        _ => CLI_REPLY_TIMEOUT,
    };
    let (reply_sender, reply_receiver) = std::sync::mpsc::channel();
    msg_sender
        .unbounded_send(IpcMessage::CliRequest {
            request,
            peer_ancestor_pids,
            reply: reply_sender,
        })
        .map_err(|_| anyhow::anyhow!("Agentium is shutting down"))?;
    Ok(reply_receiver.recv_timeout(reply_timeout)?)
}

fn parse_content_type(value: Option<&str>) -> Option<agentium::PaneContentType> {
    Some(match value? {
        "codex" => agentium::PaneContentType::Codex { resume: None },
        "terminal" => agentium::PaneContentType::Terminal,
        "diff" => agentium::PaneContentType::Diff,
        "branch-diff" => agentium::PaneContentType::BranchDiff,
        "git-status" => agentium::PaneContentType::GitStatus,
        "project-search" => agentium::PaneContentType::ProjectSearch,
        "git-graph" => agentium::PaneContentType::GitGraph,
        _ => return None,
    })
}

/// Runs one CLI request on the foreground thread and builds its JSON reply.
fn handle_cli_request(
    app: &mut agentium::AgentiumApp,
    request: &serde_json::Value,
    peer_ancestor_pids: &[u32],
    window: &mut Window,
    cx: &mut Context<agentium::AgentiumApp>,
) -> Task<serde_json::Value> {
    let ancestor_pids: Vec<u32> = request["ancestor_pids"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_u64().map(|n| n as u32))
                .collect()
        })
        .unwrap_or_default();
    let selector = match request["arena"].as_str() {
        Some(path) => agentium::ArenaSelector::Path(PathBuf::from(path)),
        None => agentium::ArenaSelector::Caller {
            ancestor_pids: ancestor_pids.clone(),
            cwd: request["cwd"].as_str().map(PathBuf::from),
        },
    };

    if let Ok(tab) = app.tab_self(peer_ancestor_pids, cx)
        && tab.kind == "codex"
        && (tab.thread_id.is_none()
            || request["codex_thread_id"]
                .as_str()
                .is_some_and(|id| id.parse::<uuid::Uuid>().ok() != tab.thread_id))
    {
        return Task::ready(
            serde_json::json!({"ok":false,"error":"The Codex command does not belong to the active conversation"}),
        );
    }
    if let agentium::CliCaller::Coordinator { claude_session, .. } = app.cli_caller(
        &agentium::PeerAncestry::from_kernel(peer_ancestor_pids.to_vec()),
        cx,
    ) && let Err(error) =
        agentium::coordinator_request_check(request, claude_session.as_deref())
    {
        return Task::ready(serde_json::json!({ "ok": false, "error": format!("{error:#}") }));
    }

    if matches!(
        request["type"].as_str(),
        Some("plan_list" | "plan_set" | "plan_patch" | "plan_propose" | "plan_take" | "plan_archive" | "plan_unarchive")
    ) {
        return app.plan_request(peer_ancestor_pids, request, cx);
    }

    // `task_info` returns its own `Task`, unlike every other request below
    // (which resolve synchronously): `--update` awaits `gh`/Backlog fetches, so
    // this needs its own conversion to `Task<Value>` rather than the
    // `Task::ready` the other branches share.
    if request["type"].as_str() == Some("permission_request") {
        return app.inbox_permission_request(
            request["session_id"].as_str().unwrap_or_default(),
            peer_ancestor_pids,
            request["tool_name"].as_str().unwrap_or_default(),
            &request["tool_input"],
            request["permission_suggestions"].clone(),
            cx,
        );
    }

    if request["type"].as_str() == Some("hub_ack") {
        let acknowledgement = app.hub_ack(
            &agentium::PeerAncestry::from_kernel(peer_ancestor_pids.to_vec()),
            request["batch"].as_str().unwrap_or_default(),
            cx,
        );
        return cx.spawn(async move |_this, _cx| match acknowledgement.await {
            Ok(()) => serde_json::json!({ "ok": true }),
            Err(error) => serde_json::json!({ "ok": false, "error": format!("{error:#}") }),
        });
    }

    if request["type"].as_str() == Some("backlog_oauth_login") {
        let login = app.backlog_login(
            request["space"].as_str().unwrap_or_default(),
            request["client_id"].as_str().unwrap_or_default().to_string(),
            request["client_secret"].as_str().unwrap_or_default().to_string(),
            cx,
        );
        return cx.spawn(async move |_this, _cx| match login.await {
            Ok(user) => serde_json::json!({ "ok": true, "user": user }),
            Err(error) => serde_json::json!({ "ok": false, "error": format!("{error:#}") }),
        });
    }

    if request["type"].as_str() == Some("backlog_logout") {
        let logout = app.backlog_logout(cx);
        return cx.spawn(async move |_this, _cx| match logout.await {
            Ok(()) => serde_json::json!({ "ok": true }),
            Err(error) => serde_json::json!({ "ok": false, "error": format!("{error:#}") }),
        });
    }

    if request["type"].as_str() == Some("task_info") {
        let task_selector = request["task"].as_str();
        let cwd = request["cwd"].as_str().map(PathBuf::from);
        let update = request["update"].as_bool().unwrap_or(false);
        let reply = app.task_info(task_selector, cwd.as_deref(), update, cx);
        return cx.spawn(async move |_this, _cx| task_info_reply_to_value(reply.await));
    }

    let result: anyhow::Result<serde_json::Value> = match request["type"].as_str() {
        Some("coordinator_claude_turn") => {
            let session = request["session_id"].as_str().unwrap_or_default();
            let prompt = request["request"].as_str().map(str::to_owned);
            let response = request["response"].as_str().map(str::to_owned);
            if let Some(prompt) = &prompt {
                app.set_claude_session_prompt(session, peer_ancestor_pids.to_vec(), prompt.clone(), cx);
            }
            if let Some(response) = &response {
                app.mark_claude_session_ready(session, peer_ancestor_pids.to_vec(), claude_stop_title(response), cx);
            }
            app.coordinator_claude_turn(session.to_owned(), prompt, response, peer_ancestor_pids, cx);
            Ok(serde_json::json!({"ok": true}))
        }
        Some("tab_self") => app
            .tab_self(
                if cfg!(target_os = "macos") {
                    peer_ancestor_pids
                } else {
                    &ancestor_pids
                },
                cx,
            )
            .map(|tab| serde_json::json!({ "ok": true, "tab": tab })),
        Some("tab_list") => app
            .tab_list(&selector, cx)
            .map(|tabs| serde_json::json!({ "ok": true, "tabs": tabs })),
        Some("tab_send_message") => {
            let title = request["title"].as_str().unwrap_or_default();
            let text = request["text"].as_str().unwrap_or_default();
            let submit = request["submit"].as_bool().unwrap_or(false);
            // The self-reported `ancestor_pids` and `--from` are whatever the
            // client claims; only the kernel-reported peer ancestry verifies.
            let claimed = request["from"].as_str();
            let verified = app
                .tab_self(peer_ancestor_pids, cx)
                .ok()
                .map(|tab| tab.title);
            let warning = match (&verified, claimed) {
                (Some(verified), Some(claimed)) if verified != claimed => Some(format!(
                    "--from {claimed:?} ignored: the sender is verified as tab {verified:?}"
                )),
                (None, None) => Some(
                    "the sender tab could not be verified; sent as [from: unknown (unverified)]; \
                     pass --from <title> to name the sender"
                        .to_string(),
                ),
                _ => None,
            };
            let from = agentium::sender_label(verified.as_deref(), claimed);
            let steer = request["steer"].as_bool().unwrap_or(false);
            let delivery = app
                .handle_tab_send_message(title, &selector, submit, steer, &from, text, window, cx);
            return cx.spawn(async move |_, _| {
                let result = match delivery {
                    Ok(receipt) => receipt.await,
                    Err(error) => Err(error),
                };
                match result {
                    Ok(()) => serde_json::json!({ "ok": true, "warning": warning }),
                    Err(error) => serde_json::json!({ "ok": false, "error": format!("{error:#}") }),
                }
            });
        }
        Some("tab_log") => {
            let title = request["title"].as_str().unwrap_or_default();
            let lines = request["lines"].as_u64().unwrap_or(0) as usize;
            app.tab_log(title, &selector, lines, cx)
                .map(|text| serde_json::json!({ "ok": true, "text": text }))
        }
        Some("tab_new") => {
            let launch = parse_content_type(request["content_type"].as_str())
                .ok_or_else(|| anyhow::anyhow!("unknown content type {}", request["content_type"]))
                .and_then(|mut content_type| {
                    if !request["resume"].is_null() {
                        let agentium::PaneContentType::Codex { resume } = &mut content_type else {
                            anyhow::bail!("--resume requires --type codex");
                        };
                        *resume = Some(serde_json::from_value(request["resume"].clone())?);
                    }
                    let command: Vec<String> = request["command"]
                        .as_array()
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|v| v.as_str().map(String::from))
                                .collect()
                        })
                        .unwrap_or_default();
                    let title = request["title"].as_str().map(String::from);
                    app.handle_tab_new(&selector, content_type, title, command, window, cx)
                });
            return cx.spawn(async move |_, _| {
                let result = match launch {
                    Ok(task) => task.await,
                    Err(error) => Err(error),
                };
                match result {
                    Ok(()) => serde_json::json!({ "ok": true }),
                    Err(error) => serde_json::json!({ "ok": false, "error": format!("{error:#}") }),
                }
            });
        }
        Some("task_list") => Ok(serde_json::json!({ "ok": true, "tasks": app.task_list() })),
        Some("hub_answer") => request["question"]
            .as_u64()
            .ok_or_else(|| anyhow::anyhow!("the request names no question id"))
            .and_then(|question| {
                app.hub_answer(
                    &agentium::PeerAncestry::from_kernel(peer_ancestor_pids.to_vec()),
                    question,
                    request["option"].as_u64().map(|index| index as usize),
                    request["note"].as_str().unwrap_or_default(),
                    window,
                    cx,
                )
            })
            .map(|()| serde_json::json!({ "ok": true })),
        Some("todo_ask") => {
            let options = request["options"]
                .as_array()
                .map(|options| {
                    options
                        .iter()
                        .filter_map(|option| {
                            Some(agentium::InboxOption {
                                label: option["label"].as_str()?.to_string(),
                                description: option["description"].as_str().map(String::from),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            app.todo_ask(
                peer_ancestor_pids,
                request["question"].as_str().unwrap_or_default().to_string(),
                request["context"].as_str().map(String::from),
                options,
                request["recommended"].as_u64().map(|index| index as usize),
                request["assume"].as_bool().unwrap_or(false),
                cx,
            )
            .map(|id| serde_json::json!({ "ok": true, "id": id }))
        }
        Some("todo_add") => serde_json::from_value::<agentium::InboxTodoKind>(request["kind"].clone())
            .map_err(|error| anyhow::anyhow!("malformed todo_add request: {error}"))
            .and_then(|kind| {
                app.todo_add(
                    peer_ancestor_pids,
                    kind,
                    request["title"].as_str().unwrap_or_default().to_string(),
                    request["detail"].as_str().map(String::from),
                    request["unassigned"].as_bool().unwrap_or(false),
                    cx,
                )
            })
            .map(|id| serde_json::json!({ "ok": true, "id": id })),
        Some("todo_take") => todo_id(&request)
            .and_then(|id| app.todo_take(peer_ancestor_pids, id, cx))
            .map(|()| serde_json::json!({ "ok": true })),
        Some("todo_assign") => todo_id(&request)
            .and_then(|id| {
                let target = if request["unassign"].as_bool().unwrap_or(false) {
                    agentium::AssignTarget::Unassign
                } else {
                    match request["to"].as_str() {
                        Some("self") => agentium::AssignTarget::Caller,
                        Some(title) => agentium::AssignTarget::Tab {
                            title: title.to_string(),
                            arena: selector,
                        },
                        None => anyhow::bail!("todo_assign needs `to` or `unassign`"),
                    }
                };
                app.todo_assign(peer_ancestor_pids, id, target, cx)
            })
            .map(|()| serde_json::json!({ "ok": true })),
        Some("todo_done") => todo_id(&request)
            .and_then(|id| {
                app.todo_done(
                    peer_ancestor_pids,
                    id,
                    request["note"].as_str().map(String::from),
                    cx,
                )
            })
            .map(|()| serde_json::json!({ "ok": true })),
        Some("todo_update") => todo_id(&request)
            .and_then(|id| {
                app.todo_update(
                    peer_ancestor_pids,
                    id,
                    request["title"].as_str().map(String::from),
                    request["detail"].as_str().map(String::from),
                    cx,
                )
            })
            .map(|()| serde_json::json!({ "ok": true })),
        Some("todo_sort") => todo_ids(&request, "ids")
            .and_then(|ordered| Ok((ordered, todo_ids(&request, "aside")?)))
            .and_then(|(ordered, aside)| app.todo_sort(peer_ancestor_pids, ordered, aside, cx))
            .map(|()| serde_json::json!({ "ok": true })),
        Some("todo_list") => app
            .todo_list(
                peer_ancestor_pids,
                request["all"].as_bool().unwrap_or(false),
                cx,
            )
            .and_then(|reply| Ok(serde_json::to_value(reply)?))
            .map(with_ok),
        other => Err(anyhow::anyhow!("unknown request type {other:?}")),
    };
    Task::ready(
        result.unwrap_or_else(|error| serde_json::json!({ "ok": false, "error": format!("{error:#}") })),
    )
}

fn todo_ids(request: &serde_json::Value, key: &str) -> anyhow::Result<Vec<u64>> {
    serde_json::from_value(request[key].clone())
        .map_err(|error| anyhow::anyhow!("malformed todo_sort `{key}`: {error}"))
}

fn todo_id(request: &serde_json::Value) -> anyhow::Result<u64> {
    request["id"]
        .as_u64()
        .ok_or_else(|| anyhow::anyhow!("the request names no To do item id"))
}

fn with_ok(mut reply: serde_json::Value) -> serde_json::Value {
    if let Some(object) = reply.as_object_mut() {
        object.insert("ok".to_string(), serde_json::Value::Bool(true));
    }
    reply
}

/// Folds a `task_info` result into the `{ ok, ... }` reply shape the CLI
/// expects, by serializing `TaskInfoReply` and adding `ok: true` rather than
/// hand-listing its fields (which would drift if the struct changes).
fn task_info_reply_to_value(result: anyhow::Result<agentium::TaskInfoReply>) -> serde_json::Value {
    let reply = match result {
        Ok(reply) => reply,
        Err(error) => return serde_json::json!({ "ok": false, "error": format!("{error:#}") }),
    };
    match serde_json::to_value(&reply) {
        Ok(mut value) => {
            if let Some(object) = value.as_object_mut() {
                object.insert("ok".to_string(), serde_json::json!(true));
            }
            value
        }
        Err(error) => serde_json::json!({
            "ok": false,
            "error": format!("failed to serialize task_info reply: {error}"),
        }),
    }
}

fn start_ipc_listener(
    socket_path: PathBuf,
    msg_sender: futures::channel::mpsc::UnboundedSender<IpcMessage>,
) -> anyhow::Result<()> {
    if let Some(parent) = socket_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    if socket_path.exists() {
        let probe = UnixDatagram::unbound()?;
        match probe.connect(&socket_path) {
            Ok(_) => {
                return Err(anyhow::anyhow!(
                    "another instance is already listening on the socket"
                ));
            }
            Err(err) if err.kind() == std::io::ErrorKind::ConnectionRefused => {
                std::fs::remove_file(&socket_path)?;
            }
            Err(err) => return Err(err.into()),
        }
    }

    let listener = UnixDatagram::bind(&socket_path)?;

    std::thread::spawn(move || {
        let mut buffer = [0u8; 4096];
        while let Ok(n) = listener.recv(&mut buffer) {
            let bytes = &buffer[..n];
            let msg = if bytes.first() == Some(&b'{') {
                match serde_json::from_slice::<serde_json::Value>(bytes) {
                    Ok(json) => {
                        let session_id = json["session_id"]
                            .as_str()
                            .unwrap_or("")
                            .to_string();
                        let ancestor_pids: Vec<u32> = json["ancestor_pids"]
                            .as_array()
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|v| v.as_u64().map(|n| n as u32))
                                    .collect()
                            })
                            .unwrap_or_default();
                        let title = json["title"]
                            .as_str()
                            .unwrap_or("")
                            .to_string();
                        let prompt = json["prompt"]
                            .as_str()
                            .unwrap_or("")
                            .to_string();
                        match json["type"].as_str() {
                            Some("claude_session_start") => {
                                IpcMessage::ClaudeSessionStart { session_id, ancestor_pids }
                            }
                            Some("claude_session_end") => {
                                IpcMessage::ClaudeSessionEnd { session_id }
                            }
                            Some("claude_stop") => {
                                IpcMessage::ClaudeStop { session_id, ancestor_pids, title }
                            }
                            Some("claude_notification") => {
                                IpcMessage::ClaudeNotification { session_id, ancestor_pids, title }
                            }
                            Some("claude_user_prompt_submit") => {
                                IpcMessage::ClaudeUserPromptSubmit { session_id, ancestor_pids, prompt }
                            }
                            Some("claude_permission_request") => {
                                IpcMessage::ClaudePermissionRequest { session_id, ancestor_pids }
                            }
                            Some("claude_post_tool_use") => {
                                IpcMessage::ClaudePostToolUse { session_id, ancestor_pids }
                            }
                            Some("pane_split") => {
                                let direction = match json["direction"].as_str() {
                                    Some("right") => SplitDirection::Right,
                                    Some("left") => SplitDirection::Left,
                                    Some("down") => SplitDirection::Down,
                                    Some("up") => SplitDirection::Up,
                                    _ => continue,
                                };
                                let Some(content_type) =
                                    parse_content_type(json["content_type"].as_str())
                                else {
                                    continue;
                                };
                                let keep_focus = json["keep_focus"].as_bool().unwrap_or(false);
                                let command: Vec<String> = json["command"]
                                    .as_array()
                                    .map(|arr| {
                                        arr.iter()
                                            .filter_map(|v| v.as_str().map(String::from))
                                            .collect()
                                    })
                                    .unwrap_or_default();
                                IpcMessage::PaneSplit { direction, content_type, keep_focus, command }
                            }
                            Some("claude_statusline") => {
                                let five_hour = &json["rate_limits"]["five_hour"];
                                let seven_day = &json["rate_limits"]["seven_day"];
                                IpcMessage::ClaudeStatusline {
                                    session_id: json["session_id"].as_str().map(String::from),
                                    model: claude_statusline_model(&json),
                                    has_rate_limits: json["rate_limits"].is_object(),
                                    five_hour_used_pct: five_hour["used_percentage"]
                                        .as_f64()
                                        .unwrap_or(0.0) as f32,
                                    five_hour_resets_at: five_hour["resets_at"]
                                        .as_i64()
                                        .unwrap_or(0),
                                    seven_day_used_pct: seven_day["used_percentage"]
                                        .as_f64()
                                        .unwrap_or(0.0) as f32,
                                    seven_day_resets_at: seven_day["resets_at"]
                                        .as_i64()
                                        .unwrap_or(0),
                                }
                            }
                            Some("change_theme") => {
                                let name = json["name"]
                                    .as_str()
                                    .unwrap_or("")
                                    .to_string();
                                if name.is_empty() {
                                    continue;
                                }
                                IpcMessage::ChangeTheme { name }
                            }
                            Some("task_command") => {
                                // Unlike hook notifications, a dropped task
                                // command loses a data mutation — never fail
                                // silently.
                                match serde_json::from_value::<agentium::board::TaskCommand>(
                                    json["command"].clone(),
                                ) {
                                    Ok(command) => IpcMessage::TaskCommand(command),
                                    Err(error) => {
                                        log::warn!(
                                            "failed to parse task_command over IPC: {error}"
                                        );
                                        continue;
                                    }
                                }
                            }
                            _ => continue,
                        }
                    }
                    Err(_) => continue,
                }
            } else if let Ok(path_str) = std::str::from_utf8(bytes) {
                IpcMessage::WorkspacePath(PathBuf::from(path_str))
            } else {
                continue;
            };
            if msg_sender.unbounded_send(msg).is_err() {
                break;
            }
        }
    });

    Ok(())
}

fn main() {
    if std::env::args().any(|arg| arg == "--printenv") {
        util::shell_env::print_env();
        return;
    }

    paths::set_app_name("Agentium");

    let args = Args::parse();
    let theme_name = args.theme;

    let initial_workspace_path = match args.command {
        Some(Command::Completions { shell }) => {
            clap_complete::generate(
                shell,
                &mut Args::command(),
                "agentium",
                &mut std::io::stdout(),
            );
            return;
        }
        Some(Command::Plan { action }) => {
            match action.request(std::io::stdin().lock()).and_then(cli_request) {
                Ok(response) => println!("{response:#}"),
                Err(error) => {
                    eprintln!("agentium: {error:#}");
                    std::process::exit(1);
                }
            }
            return;
        }
        Some(Command::Hub { action }) => {
            let request = match action {
                HubAction::Answer {
                    question,
                    choice,
                    note,
                    text,
                } => {
                    if choice == Some(0) {
                        eprintln!("agentium: --choice is 1-based");
                        std::process::exit(1);
                    }
                    serde_json::json!({
                        "type": "hub_answer",
                        "question": question,
                        "option": choice.map(|number| number - 1),
                        "note": note.or(text).unwrap_or_default(),
                    })
                }
                HubAction::Ack { batch } => serde_json::json!({ "type": "hub_ack", "batch": batch }),
            };
            match cli_request(request) {
                Ok(reply) => println!("{reply}"),
                Err(error) => {
                    eprintln!("agentium: {error:#}");
                    std::process::exit(1);
                }
            }
            return;
        }
        Some(Command::Claude {
            action: ClaudeAction::Hook { event },
        }) => {
            let json: serde_json::Value = std::io::read_to_string(std::io::stdin())
                .ok()
                .and_then(|input| serde_json::from_str(&input).ok())
                .unwrap_or_default();
            let session_id = json["session_id"].as_str().unwrap_or("");
            let ancestor_pids = get_ancestor_pids();
            let is_permission_request = matches!(event, ClaudeHookEvent::PermissionRequest);

            let msg_type = match event {
                ClaudeHookEvent::SessionStart => "claude_session_start",
                ClaudeHookEvent::SessionEnd => "claude_session_end",
                ClaudeHookEvent::Stop => "claude_stop",
                ClaudeHookEvent::Notification => "claude_notification",
                ClaudeHookEvent::UserPromptSubmit => "claude_user_prompt_submit",
                ClaudeHookEvent::PermissionRequest => "claude_permission_request",
                ClaudeHookEvent::PostToolUse => "claude_post_tool_use",
                // Both map to the same IPC type: both transition WaitingPermission → Running.
                ClaudeHookEvent::PostToolUseFailure => "claude_post_tool_use",
            };
            let mut msg = serde_json::json!({
                "type": msg_type,
                "session_id": session_id,
                "ancestor_pids": ancestor_pids,
            });
            let stop_title = if matches!(event, ClaudeHookEvent::Stop) {
                json["last_assistant_message"]
                    .as_str()
                    .and_then(claude_stop_title)
            } else {
                None
            };
            let title = stop_title
                .as_deref()
                .or_else(|| json["title"].as_str())
                .or_else(|| json["message"].as_str());
            if let Some(title) = title {
                msg["title"] = serde_json::Value::String(truncate_string(title, 500));
            }
            if let Some(prompt) = json["prompt"].as_str() {
                msg["prompt"] = serde_json::Value::String(truncate_string(prompt, 500));
            }

            let recorded = if let Some(turn) = coordinator_turn_message(&event, &json) {
                match cli_request_if_running(turn) {
                    Ok(reply) => reply.is_some(),
                    Err(error) => {
                        eprintln!("agentium: could not record coordinator source: {error:#}");
                        false
                    }
                }
            } else {
                false
            };

            if !recorded {
                let socket_path = agentium_socket_path();
                if let Ok(socket) = UnixDatagram::unbound() {
                    if socket.connect(&socket_path).is_ok() {
                        if let Err(error) = socket.send(msg.to_string().as_bytes()) {
                            eprintln!("agentium: could not send hook event: {error:#}");
                        }
                    }
                }
            }
            if is_permission_request {
                print_inbox_permission_decision(&json);
            }
            return;
        }
        Some(Command::Claude {
            action: ClaudeAction::Statusline,
        }) => {
            use std::io::{Read, Write};

            let mut input = String::new();
            if let Err(err) = std::io::stdin().read_to_string(&mut input) {
                eprintln!("agentium statusline: failed to read stdin: {err}");
                return;
            }

            if let Err(error) = std::io::stdout()
                .write_all(input.as_bytes())
                .and_then(|_| std::io::stdout().flush())
            {
                eprintln!("agentium statusline: failed to write stdout: {error}");
            }

            let json: serde_json::Value = match serde_json::from_str(&input) {
                Ok(v) => v,
                Err(err) => {
                    eprintln!("agentium statusline: failed to parse JSON: {err}");
                    return;
                }
            };

            let msg = serde_json::json!({
                "type": "claude_statusline",
                "rate_limits": json.get("rate_limits"),
                "session_id": json.get("session_id"),
                "model": json.get("model"),
            });
            let socket_path = agentium_socket_path();
            match UnixDatagram::unbound().and_then(|socket| {
                socket.connect(&socket_path)?;
                socket.send(msg.to_string().as_bytes())?;
                Ok(())
            }) {
                Ok(()) => {}
                Err(err) => {
                    eprintln!("agentium statusline: failed to send IPC: {err}");
                }
            }
            return;
        }
        Some(Command::Codex {
            action:
                CodexAction::Grep {
                    pattern,
                    only_current_worktree,
                    ignore_case,
                },
        }) => {
            let result =
                smol::block_on(run_codex_grep(&pattern, only_current_worktree, ignore_case));
            match result {
                Ok(true) => return,
                Ok(false) => std::process::exit(1),
                Err(error) => {
                    eprintln!("agentium: {error:#}");
                    std::process::exit(2);
                }
            }
        }
        Some(
            command @ (Command::Claude {
                action: ClaudeAction::Sessions { .. },
            }
            | Command::Codex {
                action: CodexAction::Sessions { .. },
            }),
        ) => {
            let (codex, pr, all_worktrees) = match command {
                Command::Claude {
                    action: ClaudeAction::Sessions { pr, all_worktrees },
                } => (false, pr, all_worktrees),
                Command::Codex {
                    action: CodexAction::Sessions { pr, all_worktrees },
                } => (true, pr, all_worktrees),
                _ => return,
            };
            let project_paths = match resolve_worktree_paths(!all_worktrees) {
                Ok(paths) => paths,
                Err(err) => {
                    eprintln!("Error: {err}");
                    std::process::exit(1);
                }
            };

            let db_path = paths::data_dir().join("pr.json");
            let db: HashMap<String, HashMap<String, agentium::PrSessionData>> =
                match std::fs::read_to_string(&db_path) {
                    Ok(content) => serde_json::from_str(&content).unwrap_or_else(|error| {
                        eprintln!(
                            "Warning: failed to parse {}: {error}",
                            db_path.display()
                        );
                        HashMap::new()
                    }),
                    Err(_) => HashMap::new(),
                };

            let mut first = true;
            for project_path in &project_paths {
                if let Some(project_sessions) = db.get(project_path) {
                    let mut rows: Vec<(u32, &str)> = Vec::new();
                    for (sid, data) in project_sessions {
                        let sid = match (codex, sid.strip_prefix("codex:")) {
                            (true, Some(id)) => id,
                            (false, None) => sid.as_str(),
                            _ => continue,
                        };
                        for &pr_number in &data.pr {
                            if pr.is_none() || pr == Some(pr_number) {
                                rows.push((pr_number, sid));
                            }
                        }
                    }
                    if rows.is_empty() {
                        continue;
                    }
                    rows.sort_by_key(|(pr_number, _)| *pr_number);
                    if all_worktrees {
                        if !first {
                            println!();
                        }
                        println!("worktree {}", project_path);
                    }
                    for (pr_number, sid) in &rows {
                        println!("{}\t{}", pr_number, sid);
                    }
                    first = false;
                }
            }
            return;
        }
        Some(Command::Claude {
            action:
                ClaudeAction::Grep {
                    pattern,
                    only_current_worktree,
                    ignore_case,
                },
        }) => {
            run_claude_grep(&pattern, only_current_worktree, ignore_case);
            return;
        }
        Some(Command::Pane { action }) => {
            let (direction, content_type, keep_focus, command) = match action {
                PaneAction::Split {
                    horizontal,
                    before,
                    r#type,
                    keep_focus,
                    command,
                    ..
                } => {
                    let direction = match (horizontal, before) {
                        (true, true) => "left",
                        (true, false) => "right",
                        (false, true) => "up",
                        (false, false) => "down",
                    };
                    (direction, r#type, keep_focus, command)
                }
            };
            if matches!(content_type, PaneContentType::Codex) {
                eprintln!("error: use tab new --type codex in the target pane");
                std::process::exit(1);
            }
            let content_type_str = match content_type {
                PaneContentType::Codex => "codex",
                PaneContentType::Terminal => "terminal",
                PaneContentType::Diff => "diff",
                PaneContentType::BranchDiff => "branch-diff",
                PaneContentType::GitStatus => "git-status",
                PaneContentType::ProjectSearch => "project-search",
                PaneContentType::GitGraph => "git-graph",
            };
            let msg = serde_json::json!({
                "type": "pane_split",
                "direction": direction,
                "content_type": content_type_str,
                "keep_focus": keep_focus,
                "command": command,
            });
            let socket_path = agentium_socket_path();
            if let Ok(socket) = UnixDatagram::unbound() {
                if socket.connect(&socket_path).is_ok() {
                    socket.send(msg.to_string().as_bytes()).ok();
                }
            }
            return;
        }
        Some(Command::Todo { action }) => {
            if let Err(error) = run_todo_action(action) {
                eprintln!("error: {error:#}");
                std::process::exit(1);
            }
            return;
        }
        Some(Command::Tab { action }) => {
            if let Err(error) = run_tab_action(action) {
                eprintln!("error: {error:#}");
                std::process::exit(1);
            }
            return;
        }
        Some(Command::Backlog { action }) => {
            if let Err(error) = run_backlog_action(action) {
                eprintln!("error: {error:#}");
                std::process::exit(1);
            }
            return;
        }
        Some(Command::Ready { timeout }) => {
            let socket_path = agentium_socket_path();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout);
            loop {
                if let Ok(socket) = UnixDatagram::unbound() {
                    if socket.connect(&socket_path).is_ok() {
                        return;
                    }
                }
                if std::time::Instant::now() >= deadline {
                    eprintln!("error: timed out waiting for Agentium ({}s)", timeout);
                    std::process::exit(1);
                }
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
        }
        Some(Command::Task { action }) => {
            zlog::init();
            zlog::init_output_stderr();
            if let Err(error) = run_task_action(action) {
                eprintln!("error: {error:#}");
                std::process::exit(1);
            }
            return;
        }
        Some(Command::Theme { name }) => {
            let msg = serde_json::json!({
                "type": "change_theme",
                "name": name,
            });
            let socket_path = agentium_socket_path();
            if let Ok(socket) = UnixDatagram::unbound() {
                if socket.connect(&socket_path).is_ok() {
                    let _ = socket.send(msg.to_string().as_bytes());
                }
            }
            return;
        }
        Some(Command::Arena {
            action: ArenaAction::New { path },
        }) => match std::fs::canonicalize(&path) {
            Ok(canonical) => Some(canonical),
            Err(err) => {
                eprintln!("error: cannot resolve path '{}': {}", path.display(), err);
                std::process::exit(1);
            }
        },
        None => None,
    };

    if let Some(ref workspace_path) = initial_workspace_path {
        let socket_path = agentium_socket_path();
        if try_send_path_to_running_instance(&socket_path, workspace_path).is_ok() {
            return;
        }
    }

    zlog::init();
    if std::io::IsTerminal::is_terminal(&std::io::stdout()) {
        zlog::init_output_stdout();
    } else {
        let result = zlog::init_output_file(paths::log_file(), Some(paths::old_log_file()));
        if let Err(err) = result {
            eprintln!("Could not open log file: {err}... Defaulting to stdout");
            zlog::init_output_stdout();
        }
    }

    // Finder launches inherit launchd's soft limit of 256, which terminals,
    // worktree watchers, and IPC sockets exhaust.
    #[cfg(unix)]
    util::increase_open_file_limit().log_err();

    let socket_path = agentium_socket_path();

    let app = Application::with_platform(gpui_platform::current_platform(false))
        .with_assets(assets::Assets);

    app.on_open_urls({
        let socket_path = socket_path.clone();
        move |urls| {
            for url in urls {
                let path = if let Some(path) = url.strip_prefix("file://") {
                    PathBuf::from(percent_decode(path))
                } else {
                    continue;
                };
                if path.is_dir() {
                    try_send_path_to_running_instance(&socket_path, &path).log_err();
                }
            }
        }
    });

    app.run(move |cx: &mut App| {
            release_channel::init(semver::Version::new(0, 1, 0), cx);
            settings::init(cx);
            language_model::init(cx);

            // The gh availability check in AgentiumApp waits for this signal:
            // Finder launches start with a minimal PATH, so probing before the
            // login shell environment lands would permanently disable that
            // integration for the session.
            let (env_loaded_tx, env_loaded_rx) = futures::channel::oneshot::channel::<()>();
            let env_loaded_rx = env_loaded_rx.shared();
            cx.set_global(agentium::LoginEnvironmentReady(env_loaded_rx.clone()));
            #[cfg(unix)]
            cx.background_executor()
                .spawn(async {
                    util::load_login_shell_environment().await.log_err();
                    env_loaded_tx.send(()).ok();
                })
                .detach();
            #[cfg(not(unix))]
            drop(env_loaded_tx);

            theme_settings::init(theme::LoadThemes::All(Box::new(assets::Assets)), cx);
            *theme::SystemAppearance::global_mut(cx) =
                theme::SystemAppearance(theme::Appearance::Dark);
            theme_settings::reload_theme(cx);

            if let Some(ref name) = theme_name {
                let registry = theme::ThemeRegistry::default_global(cx);
                if registry.get(name).is_err() {
                    let available = registry.list_names();
                    eprintln!("error: unknown theme '{name}'");
                    eprintln!("Available themes:");
                    for theme in &available {
                        eprintln!("  - {theme}");
                    }
                    std::process::exit(1);
                }
            }
            load_embedded_fonts(cx);

            cx.on_action(quit);
            cx.set_menus(vec![Menu {
                name: "Agentium".into(),
                items: vec![
                    MenuItem::action("Quit Agentium", Quit),
                ],
                disabled: false,
            }]);

            let clock = Arc::new(clock::RealSystemClock);
            let http = Arc::new(http_client::HttpClientWithUrl::new(
                Arc::new(reqwest_client::ReqwestClient::new()),
                "https://localhost",
                None,
            ));
            cx.set_http_client(Arc::new(reqwest_client::ReqwestClient::new()));
            let client = client::Client::new(clock, http, cx);
            client::init(&client, cx);
            project::Project::init(&client, cx);

            let fs: Arc<dyn fs::Fs> = fs::RealFs::new(None, cx.background_executor().clone());
            <dyn fs::Fs>::set_global(fs.clone(), cx);

            let mut languages = language::LanguageRegistry::new(
                cx.background_executor().clone(),
            );
            languages.set_language_server_download_dir(paths::languages_dir().clone());
            let languages = Arc::new(languages);
            let user_store = cx.new(|cx| client::UserStore::new(client.clone(), cx));
            // `Default` denies every request, so Agentium never downloads Node or other
            // managed binaries, as `NodeRuntime::unavailable()` did before.
            let managed_resources = cx.new(|_| managed_resources::ManagedResourceStore::default());

            language::disable_wasm_parsers();
            languages::init(languages.clone(), fs.clone(), managed_resources.clone(), cx);

            let client_for_window = client.clone();
            let user_store_for_window = user_store.clone();
            let languages_for_window = languages.clone();
            let fs_for_window = fs.clone();
            let managed_resources_for_window = managed_resources.clone();

            cx.spawn(async move |cx| {
                let app_db = db::AppDatabase::new();
                let session = session::Session::new(
                    uuid::Uuid::new_v4().to_string(),
                    db::kvp::KeyValueStore::from_app_db(&app_db),
                ).await;

                cx.update(|cx| {
                    cx.set_global(app_db);
                    let app_session = cx.new(|cx| session::AppSession::new(session, cx));
                    let workspace_store =
                        cx.new(|cx| workspace::WorkspaceStore::new(client.clone(), cx));

                    let app_state = Arc::new(workspace::AppState {
                        languages: languages.clone(),
                        client: client.clone(),
                        user_store: user_store.clone(),
                        workspace_store,
                        fs: fs.clone(),
                        build_window_options: |_, _| Default::default(),
                        managed_resources: managed_resources.clone(),
                        session: app_session,
                    });
                    workspace::AppState::set_global(app_state.clone(), cx);

                    workspace::init(app_state.clone(), cx);
                    editor::init(cx);
                    image_viewer::init(cx);
                    workspace::register_project_item::<agentium::ReviewView>(cx);
                    workspace::register_project_item::<agentium::QuestionnaireView>(cx);
                    workspace::register_project_item::<agentium::SvgView>(cx);
                    git_ui::init(cx);
                    search::init(cx);
                    file_finder::init(cx);
                    markdown_preview::init(cx);

                    let (mut settings_file_rx, _settings_watcher) = watch_config_file(
                        cx.background_executor(),
                        fs.clone(),
                        paths::settings_file().clone(),
                    );

                    // Push Agentium's defaults into the SettingsStore's default settings
                    // (rather than merging into user settings on every reload). Otherwise,
                    // any path that calls `set_user_settings` with the raw user file
                    // content — e.g. `update_settings_file_inner` after a settings write
                    // triggered by the diff-style toggle — would clobber these values.
                    // Mutate individual fields rather than replacing the whole struct, so
                    // sibling defaults like `border_size` (required by `WorkspaceSettings`)
                    // remain populated.
                    let theme_name_for_defaults = theme_name.clone();
                    SettingsStore::update_global(cx, |store, cx| {
                        store.update_default_settings(cx, |content| {
                            let modifiers = content
                                .workspace
                                .active_pane_modifiers
                                .get_or_insert_with(ActivePaneModifiers::default);
                            modifiers.inactive_opacity = Some(InactiveOpacity(0.65));
                            // The client points at a dummy server URL.
                            if let Some(telemetry) = content.telemetry.as_mut() {
                                telemetry.metrics = Some(false);
                                telemetry.diagnostics = Some(false);
                            }
                            if let Some(name) = theme_name_for_defaults {
                                content.theme.theme =
                                    Some(ThemeSelection::Static(ThemeName(name.into())));
                            }
                        });
                    });

                    let initial_content = cx
                        .foreground_executor()
                        .block_on(settings_file_rx.next())
                        .unwrap_or_default();
                    agentium::codex_native::load_settings(&initial_content, cx);
                    SettingsStore::update_global(cx, |store, cx| {
                        _ = store.set_user_settings(&initial_content, cx);
                    });

                    cx.spawn(async move |cx| {
                        let _settings_watcher = _settings_watcher;
                        while let Some(content) = settings_file_rx.next().await {
                            cx.update(|cx| agentium::codex_native::load_settings(&content, cx));
                            cx.update_global(|store: &mut SettingsStore, cx| {
                                _ = store.set_user_settings(&content, cx);
                            });
                        }
                    })
                    .detach();

                    cx.set_global(workspace::PaneSearchBarCallbacks {
                        setup_search_bar: |languages, toolbar, window, cx| {
                            let search_bar =
                                cx.new(|cx| search::BufferSearchBar::new(languages, window, cx));
                            toolbar.update(cx, |toolbar, cx| {
                                toolbar.add_item(search_bar, window, cx);
                            });
                        },
                        wrap_div_with_search_actions:
                            search::buffer_search::register_pane_search_actions,
                    });

                    app_state.languages.set_theme(cx.theme().clone());
                    cx.observe_global::<theme::GlobalTheme>({
                        let languages = app_state.languages.clone();
                        move |cx| {
                            languages.set_theme(cx.theme().clone());
                        }
                    })
                    .detach();

                    if let Some(bindings) =
                        KeymapFile::load_asset_allow_partial_failure(DEFAULT_KEYMAP_PATH, cx)
                            .log_err()
                    {
                        cx.bind_keys(bindings);
                    }

                    cx.bind_keys([
                        KeyBinding::new("cmd-1", agentium::ActivateTask { index: 0 }, Some("Workspace")),
                        KeyBinding::new("cmd-2", agentium::ActivateTask { index: 1 }, Some("Workspace")),
                        KeyBinding::new("cmd-3", agentium::ActivateTask { index: 2 }, Some("Workspace")),
                        KeyBinding::new("cmd-4", agentium::ActivateTask { index: 3 }, Some("Workspace")),
                        KeyBinding::new("cmd-5", agentium::ActivateTask { index: 4 }, Some("Workspace")),
                        KeyBinding::new("cmd-6", agentium::ActivateTask { index: 5 }, Some("Workspace")),
                        KeyBinding::new("cmd-7", agentium::ActivateTask { index: 6 }, Some("Workspace")),
                        KeyBinding::new("cmd-8", agentium::ActivateTask { index: 7 }, Some("Workspace")),
                        KeyBinding::new("cmd-9", agentium::ActivateTask { index: 8 }, Some("Workspace")),
                        KeyBinding::new("cmd-1", agentium::ActivateTask { index: 0 }, Some("Agentium")),
                        KeyBinding::new("cmd-2", agentium::ActivateTask { index: 1 }, Some("Agentium")),
                        KeyBinding::new("cmd-3", agentium::ActivateTask { index: 2 }, Some("Agentium")),
                        KeyBinding::new("cmd-4", agentium::ActivateTask { index: 3 }, Some("Agentium")),
                        KeyBinding::new("cmd-5", agentium::ActivateTask { index: 4 }, Some("Agentium")),
                        KeyBinding::new("cmd-6", agentium::ActivateTask { index: 5 }, Some("Agentium")),
                        KeyBinding::new("cmd-7", agentium::ActivateTask { index: 6 }, Some("Agentium")),
                        KeyBinding::new("cmd-8", agentium::ActivateTask { index: 7 }, Some("Agentium")),
                        KeyBinding::new("cmd-9", agentium::ActivateTask { index: 8 }, Some("Agentium")),
                        // The Task Overview column sits outside every arena, so
                        // the default keymap's Workspace-scoped binding cannot
                        // match while it has focus.
                        KeyBinding::new("ctrl-~", workspace::NewTerminal::default(), Some("Agentium")),
                        // Terminal's own cmd-up/down (page scroll) is overridden
                        // because agents run in terminals, where focus usually
                        // is; shift-pageup/pagedown still scroll. Editor keeps
                        // them for moving to its start and end.
                        KeyBinding::new("cmd-up", agentium::MoveTaskUp, Some("Agentium")),
                        KeyBinding::new("cmd-down", agentium::MoveTaskDown, Some("Agentium")),
                        KeyBinding::new("cmd-up", agentium::MoveTaskUp, Some("Terminal")),
                        KeyBinding::new("cmd-down", agentium::MoveTaskDown, Some("Terminal")),
                        KeyBinding::new("ctrl-[", workspace::ActivatePreviousPane, Some("Workspace")),
                        KeyBinding::new("ctrl-]", workspace::ActivateNextPane, Some("Workspace")),
                        KeyBinding::new("cmd-[", workspace::ActivatePreviousItem::default(), Some("Pane")),
                        KeyBinding::new("cmd-]", workspace::ActivateNextItem::default(), Some("Pane")),
                        // Also under Editor: the note editors are inside the
                        // view, and Editor binds cmd-enter itself.
                        KeyBinding::new("cmd-enter", agentium::SendInboxTodoAnswers, Some("InboxTodo")),
                        KeyBinding::new("cmd-enter", agentium::SendInboxTodoAnswers, Some("InboxTodo > Editor")),
                        KeyBinding::new("cmd-t", agentium::OpenNewItemMenu, Some("Workspace")),
                        KeyBinding::new("cmd-t", agentium::OpenNewItemMenu, Some("Agentium")),
                        KeyBinding::new("c", agentium::NewClaudeCode, Some("AgentiumNewItemMenu")),
                        KeyBinding::new("o", agentium::NewCodex, Some("AgentiumNewItemMenu")),
                        KeyBinding::new("t", workspace::NewTerminal::default(), Some("AgentiumNewItemMenu")),
                        KeyBinding::new("s", agentium::NewGitStatus, Some("AgentiumNewItemMenu")),
                        KeyBinding::new("g", agentium::NewGitGraph, Some("AgentiumNewItemMenu")),
                        KeyBinding::new("d", agentium::NewDiffView, Some("AgentiumNewItemMenu")),
                        KeyBinding::new("b", agentium::NewBranchDiff, Some("AgentiumNewItemMenu")),
                        KeyBinding::new("p", agentium::NewProjectSearch, Some("AgentiumNewItemMenu")),
                        KeyBinding::new("f", agentium::NewFileBrowser, Some("AgentiumNewItemMenu")),
                        KeyBinding::new("cmd-shift-t", agentium::OpenSplitMenu, Some("Workspace")),
                        KeyBinding::new("cmd-shift-t", agentium::OpenSplitMenu, Some("Agentium")),
                        KeyBinding::new("h", workspace::SplitLeft::default(), Some("AgentiumSplitMenu")),
                        KeyBinding::new("j", workspace::SplitDown::default(), Some("AgentiumSplitMenu")),
                        KeyBinding::new("k", workspace::SplitUp::default(), Some("AgentiumSplitMenu")),
                        KeyBinding::new("l", workspace::SplitRight::default(), Some("AgentiumSplitMenu")),
                        // These live here rather than in assets/keymaps/default-macos.json
                        // because Zed loads that keymap strictly and would fail on actions
                        // that only exist in this binary.
                        KeyBinding::new("left", agentium::file_browser_view::CollapseSelectedEntry, Some("FileBrowser")),
                        KeyBinding::new("right", agentium::file_browser_view::ExpandSelectedEntry, Some("FileBrowser")),
                        KeyBinding::new("enter", agentium::file_browser_view::ConfirmEntry, Some("FileBrowser")),
                        KeyBinding::new("tab", agentium::file_browser_view::SwitchPane, Some("FileBrowser")),
                    ]);

                    let worktree_path = initial_workspace_path;

                    let open_window = cx
                        .open_window(
                            WindowOptions {
                                window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                                    None,
                                    size(px(1200.0), px(800.0)),
                                    cx,
                                ))),
                                titlebar: Some(TitlebarOptions {
                                    title: None,
                                    appears_transparent: true,
                                    traffic_light_position: Some(point(px(9.0), px(9.0))),
                                }),
                                is_movable: false,
                                ..Default::default()
                            },
                            |window, cx| {
                                let project = project::Project::local(
                                    client_for_window,
                                    managed_resources_for_window,
                                    user_store_for_window,
                                    languages_for_window,
                                    fs_for_window,
                                    None,
                                    project::LocalProjectFlags::default(),
                                    cx,
                                );
                                let workspace_entity = cx.new(|cx| {
                                    workspace::Workspace::new(
                                        None,
                                        project.clone(),
                                        app_state.clone(),
                                        window,
                                        cx,
                                    )
                                });
                                cx.set_global(agentium::AgentiumWorkspaceHandle(
                                    workspace_entity.clone(),
                                ));
                                window.set_window_title("Agentium");
                                cx.new(|cx| {
                                    agentium::AgentiumApp::new(
                                        workspace_entity,
                                        project,
                                        app_state,
                                        env_loaded_rx,
                                        window,
                                        cx,
                                    )
                                })
                            },
                        );

                    cx.spawn(async move |cx| {
                        let window_handle = open_window.await?;
                        cx.update(|cx| {
                            cx.activate(true);

                                if let Some(path) = worktree_path {
                                    window_handle
                                        .update(cx, |app, window, cx| {
                                            app.add_arena_with_path(path, window, cx);
                                        })
                                        .log_err();
                                }
                                let (msg_sender, mut msg_receiver) =
                                    futures::channel::mpsc::unbounded::<IpcMessage>();

                                start_ipc_listener(socket_path, msg_sender.clone()).log_err();
                                start_cli_listener(agentium_cli_socket_path(), msg_sender).log_err();

                                cx.spawn({
                                    async move |cx| {
                                        while let Some(msg) = msg_receiver.next().await {
                                            match msg {
                                                IpcMessage::WorkspacePath(path) => {
                                                    window_handle
                                                        .update(cx, |app, window, cx| {
                                                            app.add_arena_with_path(
                                                                path, window, cx,
                                                            );
                                                            window.activate_window();
                                                            cx.activate(true);
                                                        })
                                                        .log_err();
                                                }
                                                IpcMessage::ClaudeSessionStart {
                                                    session_id,
                                                    ancestor_pids,
                                                } => {
                                                    window_handle
                                                        .update(cx, |app, _window, cx| {
                                                            app.register_claude_session(
                                                                session_id, ancestor_pids, cx,
                                                            );
                                                        })
                                                        .log_err();
                                                }
                                                IpcMessage::ClaudeSessionEnd { session_id } => {
                                                    window_handle
                                                        .update(cx, |app, _window, cx| {
                                                            app.handle_claude_session_end(
                                                                &session_id, cx,
                                                            );
                                                        })
                                                        .log_err();
                                                }
                                                IpcMessage::ClaudeStop {
                                                    session_id,
                                                    ancestor_pids,
                                                    title,
                                                } => {
                                                    let title = if title.is_empty() { None } else { Some(title) };
                                                    window_handle
                                                        .update(cx, |app, _window, cx| {
                                                            app.mark_claude_session_ready(
                                                                &session_id, ancestor_pids, title, cx,
                                                            );
                                                        })
                                                        .log_err();
                                                }
                                                IpcMessage::ClaudeNotification {
                                                    session_id,
                                                    ancestor_pids,
                                                    title,
                                                } => {
                                                    window_handle
                                                        .update(cx, |app, _window, cx| {
                                                            app.handle_claude_notification(
                                                                &session_id, ancestor_pids, title, cx,
                                                            );
                                                        })
                                                        .log_err();
                                                }
                                                IpcMessage::ClaudeUserPromptSubmit {
                                                    session_id,
                                                    ancestor_pids,
                                                    prompt,
                                                } => {
                                                    window_handle
                                                        .update(cx, |app, _window, cx| {
                                                            app.set_claude_session_prompt(
                                                                &session_id, ancestor_pids, prompt, cx,
                                                            );
                                                        })
                                                        .log_err();
                                                }
                                                IpcMessage::ClaudePermissionRequest {
                                                    session_id,
                                                    ancestor_pids,
                                                } => {
                                                    window_handle
                                                        .update(cx, |app, _window, cx| {
                                                            app.handle_claude_permission_request(
                                                                &session_id, ancestor_pids, cx,
                                                            );
                                                        })
                                                        .log_err();
                                                }
                                                IpcMessage::ClaudePostToolUse {
                                                    session_id,
                                                    ancestor_pids,
                                                } => {
                                                    window_handle
                                                        .update(cx, |app, _window, cx| {
                                                            app.handle_claude_post_tool_use(
                                                                &session_id, ancestor_pids, cx,
                                                            );
                                                        })
                                                        .log_err();
                                                }
                                                IpcMessage::PaneSplit {
                                                    direction,
                                                    content_type,
                                                    keep_focus,
                                                    command,
                                                } => {
                                                    window_handle
                                                        .update(cx, |app, window, cx| {
                                                            app.handle_pane_split(
                                                                direction,
                                                                content_type,
                                                                keep_focus,
                                                                command,
                                                                window,
                                                                cx,
                                                            );
                                                        })
                                                        .log_err();
                                                }
                                                IpcMessage::ClaudeStatusline {
                                                    session_id,
                                                    model,
                                                    has_rate_limits,
                                                    five_hour_used_pct,
                                                    five_hour_resets_at,
                                                    seven_day_used_pct,
                                                    seven_day_resets_at,
                                                } => {
                                                    window_handle
                                                        .update(cx, |app, _window, cx| {
                                                            if let (Some(session_id), Some(model)) = (session_id, model) {
                                                                app.update_claude_model(session_id, model, cx);
                                                            }
                                                            if has_rate_limits {
                                                                app.update_rate_limits(
                                                                    five_hour_used_pct,
                                                                    five_hour_resets_at,
                                                                    seven_day_used_pct,
                                                                    seven_day_resets_at,
                                                                    cx,
                                                                );
                                                            }
                                                        })
                                                        .log_err();
                                                }
                                                IpcMessage::CliRequest {
                                                    request,
                                                    peer_ancestor_pids,
                                                    reply,
                                                } => {
                                                    let task = window_handle
                                                        .update(cx, |app, window, cx| {
                                                            handle_cli_request(
                                                                app,
                                                                &request,
                                                                &peer_ancestor_pids,
                                                                window,
                                                                cx,
                                                            )
                                                        })
                                                        .unwrap_or_else(|error| {
                                                            Task::ready(serde_json::json!({
                                                                "ok": false,
                                                                "error": format!("{error:#}"),
                                                            }))
                                                        });
                                                    // Must be detached: dropping this future would
                                                    // drop `reply` too, and the connection thread's
                                                    // `recv_timeout` would surface that as "request
                                                    // failed" instead of the real response.
                                                    cx.spawn(async move |_cx| {
                                                        if reply.send(task.await).is_err() {
                                                            log::warn!(
                                                                "cli client disconnected before the reply"
                                                            );
                                                        }
                                                    })
                                                    .detach();
                                                }
                                                IpcMessage::TaskCommand(command) => {
                                                    window_handle
                                                        .update(cx, |app, _window, cx| {
                                                            app.handle_task_command(command, cx);
                                                        })
                                                        .log_err();
                                                }
                                                IpcMessage::ChangeTheme { name } => {
                                                    window_handle
                                                        .update(cx, |_app, _window, cx| {
                                                            settings::SettingsStore::update_global(
                                                                cx,
                                                                |store, cx| {
                                                                    let mut settings = store
                                                                        .raw_user_settings()
                                                                        .cloned()
                                                                        .unwrap_or_default();
                                                                    settings.content.theme.theme =
                                                                        Some(ThemeSelection::Static(
                                                                            ThemeName(name.into()),
                                                                        ));
                                                                    if let Ok(json) =
                                                                        serde_json::to_string(&settings)
                                                                    {
                                                                        _ = store.set_user_settings(&json, cx);
                                                                    }
                                                                },
                                                            );
                                                        })
                                                        .log_err();
                                                }
                                            }
                                        }
                                    }
                                })
                                .detach();
                        });
                        anyhow::Ok(())
                    })
                    .detach_and_log_err(cx);
                });
            })
            .detach();
        });
}

fn load_embedded_fonts(cx: &App) {
    let asset_source = cx.asset_source();
    let font_paths = asset_source.list("fonts").unwrap();
    let embedded_fonts = parking_lot::Mutex::new(Vec::new());
    let executor = cx.background_executor();

    cx.foreground_executor().block_on(executor.scoped(|scope| {
        for font_path in &font_paths {
            if !font_path.ends_with(".ttf") {
                continue;
            }

            scope.spawn(async {
                let font_bytes = asset_source.load(font_path).unwrap().unwrap();
                embedded_fonts.lock().push(font_bytes);
            });
        }
    }));

    cx.text_system()
        .add_fonts(embedded_fonts.into_inner())
        .unwrap();
}
