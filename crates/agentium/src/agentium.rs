mod agent_notification;
mod agent_sessions;
mod arena;
pub mod codex_native;
mod codex_acp_persistence;
mod codex_acp_resume;
pub mod codex_acp_view;
pub mod backlog;
pub mod board;
pub mod file_browser_view;
mod git_status_view;
mod inbox_todo_view;
mod task_overview;
mod task_coordinator;
mod task_plan;
pub mod questionnaire_view;
mod review_view;
mod svg_view;

pub use questionnaire_view::QuestionnaireView;
pub use inbox_todo_view::SendAnswers as SendInboxTodoAnswers;
pub use review_view::ReviewView;
pub use svg_view::SvgView;

#[derive(Clone)]
pub struct AgentiumWorkspaceHandle(pub Entity<Workspace>);
impl gpui::Global for AgentiumWorkspaceHandle {}

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use chrono::{DateTime, Utc};
use sysinfo::{ProcessRefreshKind, System, UpdateKind};
use editor::{Editor, EditorEvent};
use fuzzy::{StringMatch, StringMatchCandidate};
use gpui::{prelude::*, *};
use markdown::{Markdown, MarkdownElement, MarkdownStyle};
use picker::{
    Picker, PickerDelegate,
    highlighted_match_with_paths::{HighlightedMatch, HighlightedMatchWithPaths},
};
use project::Project;
use project::git_store::{GitStoreEvent, RepositoryEvent};
use terminal_view::TerminalView;
use ui::{
    ActiveTheme, ButtonStyle, CommonAnimationExt as _, ContextMenu, ListItem, ListItemSpacing,
    PopoverMenu, Tooltip, prelude::*,
};
use ui_input::ErasedEditor;
use util::{ResultExt as _, paths::PathExt};
use uuid::Uuid;
use workspace::{
    AppState, Pane, PathList, SerializedWorkspaceLocation, SplitDirection, Workspace,
    WorkspaceDb, WorkspaceId, ZoomOut,
};

use arena::{Arena, ArenaEvent, TitleState};

/// How a CLI command names the arena it targets.
#[derive(Debug)]
pub enum ArenaSelector {
    /// Explicit `--arena <path>`: the arena whose worktree contains this path.
    Path(PathBuf),
    /// The arena the command was run from: a terminal whose shell is among the
    /// caller's ancestor processes, else the arena whose worktree contains the cwd.
    Caller {
        ancestor_pids: Vec<u32>,
        cwd: Option<PathBuf>,
    },
}

#[derive(Debug, serde::Serialize)]
pub struct TabInfo {
    pub title: String,
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<Uuid>,
    pub state: Option<&'static str>,
    pub arena: Option<PathBuf>,
}

/// Reply payload for the `task_info` CLI request.
#[derive(serde::Serialize)]
pub struct TaskInfoReply {
    /// 1-based position in `task list` output; `None` for an archived task.
    pub index: Option<usize>,
    pub task: board::BoardTask,
    /// The description `board.json` gives `task.status`; the CLI prints it
    /// only with `--status-description`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_description: Option<String>,
    /// Keyed by the same canonical path strings as `pr_cache`, one entry per
    /// worktree of `task`.
    pub prs: HashMap<String, Vec<PrInfo>>,
    /// Non-fatal issues from an `--update` fetch (unavailable providers,
    /// per-worktree or per-issue fetch failures). Empty otherwise.
    pub warnings: Vec<String>,
}

pub enum PaneContentType {
    Codex { resume: Option<Uuid> },
    CodexAcp,
    Terminal,
    Diff,
    BranchDiff,
    GitStatus,
    ProjectSearch,
    FileBrowser,
    GitGraph,
}

actions!(
    agentium,
    [
        NewClaudeCode,
        NewCodex,
        NewCodexAcp,
        ResumeAgentSession,
        ResumeCodexConversation,
        NewDiffView,
        NewBranchDiff,
        NewProjectSearch,
        NewGitStatus,
        NewFileBrowser,
        NewGitGraph,
        OpenNewItemMenu,
        OpenSplitMenu,
        MoveTaskUp,
        MoveTaskDown
    ]
);

pub fn init_acp_host(cx: &mut App) {
    cx.set_global(agent_ui::AgentUiHost {
        should_notify_on_completion: |thread, cx| {
            thread
                .entries()
                .iter()
                .rev()
                .find_map(|entry| match entry {
                    acp_thread::AgentThreadEntry::UserMessage(message) => {
                        Some(!is_agent_message(&message.content.to_markdown(cx)))
                    }
                    _ => None,
                })
                .unwrap_or(true)
        },
        is_conversation_visible: |conversation_id, window, cx| {
            let Some(application) = window.root::<AgentiumApp>().flatten() else {
                return false;
            };
            let application = application.read(cx);
            application.active_arena().is_some_and(|arena| {
                arena.read(cx).center.panes().iter().any(|pane| {
                    pane.read(cx)
                        .active_item()
                        .and_then(|item| item.downcast::<codex_acp_view::CodexAcpView>())
                        .is_some_and(|view| {
                            view.read(cx).conversation_id() == conversation_id
                                && view.focus_handle(cx).contains_focused(window, cx)
                        })
                })
            })
        },
        activate_conversation: |conversation_id, window, cx| {
            let Some(application) = window.root::<AgentiumApp>().flatten() else {
                return;
            };
            application.update(cx, |application, cx| {
                let target =
                    application
                        .arenas
                        .iter()
                        .enumerate()
                        .find_map(|(arena_index, arena)| {
                            arena.read(cx).center.panes().iter().find_map(|pane| {
                                pane.read(cx)
                                    .items_of_type::<codex_acp_view::CodexAcpView>()
                                    .find(|view| view.read(cx).conversation_id() == conversation_id)
                                    .map(|view| (arena_index, (*pane).clone(), view))
                            })
                        });
                if let Some((arena_index, pane, view)) = target {
                    application.switch_arena(arena_index, window, cx);
                    let index = pane.read(cx).index_for_item(&view);
                    pane.update(cx, |pane, cx| {
                        if let Some(index) = index {
                            pane.activate_item(index, true, true, window, cx);
                        }
                        pane.zoom_out(&ZoomOut, window, cx);
                    });
                    window.focus(&view.focus_handle(cx), cx);
                }
            });
        },
        spawn_terminal_login: |conversation_id, mut login, project, window, cx| {
            let Some(application) = window.root::<AgentiumApp>().flatten() else {
                return Task::ready(Err(anyhow::anyhow!(
                    "The Codex (ACP) tab is no longer open"
                )));
            };
            let application = application.read(cx);
            let host = application.arenas.iter().find_map(|arena| {
                arena
                    .read(cx)
                    .center
                    .panes()
                    .iter()
                    .any(|pane| {
                        pane.read(cx)
                            .items_of_type::<codex_acp_view::CodexAcpView>()
                            .any(|view| view.read(cx).conversation_id() == conversation_id)
                    })
                    .then(|| (arena.clone(), arena.read(cx).working_directory.clone()))
            });
            let Some(host) = host else {
                return Task::ready(Err(anyhow::anyhow!("The Codex (ACP) tab is no longer open")));
            };
            let (arena, cwd) = host;
            login.cwd = cwd;
            let terminal =
                project.update(cx, |project, cx| project.create_terminal_task(login, cx));
            let workspace = arena.read(cx).workspace.clone();
            let arena = arena.downgrade();
            window.spawn(cx, async move |cx| {
                let terminal = terminal.await?;
                arena.update_in(cx, |arena, window, cx| {
                    let focus_login =
                        window
                            .root::<AgentiumApp>()
                            .flatten()
                            .is_some_and(|application| {
                                application
                                    .read(cx)
                                    .active_arena()
                                    .is_some_and(|active| active.entity_id() == cx.entity_id())
                            });
                    let view = cx.new(|cx| {
                        TerminalView::new(
                            terminal.clone(),
                            workspace,
                            None,
                            project.downgrade(),
                            window,
                            cx,
                        )
                    });
                    arena.active_pane.update(cx, |pane, cx| {
                        pane.add_item(Box::new(view), true, focus_login, None, window, cx);
                    });
                })?;
                Ok(terminal.downgrade())
            })
        },
    });
}

#[derive(Clone, Debug, Default, PartialEq, serde::Deserialize, schemars::JsonSchema, Action)]
#[action(namespace = agentium)]
pub(crate) struct ForkClaudeSession {
    pub session_id: String,
}

#[derive(Clone, Debug, Default, PartialEq, serde::Deserialize, schemars::JsonSchema, Action)]
#[action(namespace = agentium)]
/// Selects the task at `index` in the sidebar (cmd-1 … cmd-9) and shows its
/// last active arena.
pub struct ActivateTask {
    pub index: usize,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum ClaudeSessionState {
    Idle,
    Running,
    WaitingPermission,
    Completed,
}

struct ClaudeSession {
    ancestor_pids: Vec<u32>,
    state: ClaudeSessionState,
    // Terminal title spinner (◐/◑) overrides `state` to Running.
    title_busy: bool,
    user_prompt: String,
    status_message: String,
    result_title: Option<String>,
}

impl ClaudeSession {
    fn effective_state(&self) -> ClaudeSessionState {
        if self.title_busy {
            ClaudeSessionState::Running
        } else {
            self.state
        }
    }
}

/// Prepends the `[from: <tab title>]` line agents use to tell messages apart.
/// An empty message (Enter-only send) stays empty, and a message that already
/// carries the line keeps the one its author wrote.
/// Always prepended, even when `text` already starts with `[from:`, so the
/// first line is the only one a receiver can trust.
fn with_from_line(from: &str, text: &str) -> String {
    if text.is_empty() {
        String::new()
    } else {
        format!("[from: {from}]\n{text}")
    }
}

/// Claude's prompt hook can wrap a paste in an opening and closing tag,
/// including a literal backslash before the tag name.
fn prompt_content(request: &str) -> &str {
    let request = request.trim();
    if let Some(tag) = request
        .strip_prefix("<\\pasted_content")
        .or_else(|| request.strip_prefix("<pasted_content"))
        && tag.starts_with([' ', '>'])
        && let Some((_, body)) = tag.split_once('>')
    {
        return body
            .split_once("<\\/pasted_content")
            .or_else(|| body.split_once("</pasted_content"))
            .map_or(body, |(contents, _)| contents)
            .trim();
    }
    request
}

fn is_agent_message(request: &str) -> bool {
    let request = prompt_content(request);
    let first_line = request.lines().next().unwrap_or_default().trim_end();
    if let Some(sender) = first_line
        .strip_prefix("[from: ")
        .and_then(|text| text.strip_suffix(']'))
    {
        return !sender.is_empty() && !sender.contains(']') && sender != "Task Overview";
    }
    let Some((tag, body)) = first_line.split_once('>') else {
        return false;
    };
    (tag.starts_with("<agent-message from=")
        && (body.is_empty() || request.ends_with("</agent-message>")))
        || (tag.starts_with("<teammate-message teammate_id=")
            && (body.is_empty() || request.ends_with("</teammate-message>")))
}

const ANSWER_HEADER: &str = "Answer to your `agentium todo ask` question.";

fn content_lines(text: &str) -> impl Iterator<Item = &str> {
    prompt_content(text).lines().map(str::trim).filter(|line| {
        // Agentium's own headers open every request of their kind alike, so
        // they cannot tell one turn from another.
        !matches!(
            *line,
            "" | "…"
                | "..."
                | "[from: Task Overview]"
                | inbox_todo_view::TODO_REQUEST_HEADER
                | ANSWER_HEADER
        )
    })
}

fn first_content_line(text: &str) -> Option<&str> {
    content_lines(text).next()
}

fn completion_notification_text<'a>(title: &'a str, caption: &'a str) -> (&'a str, Option<&'a str>) {
    let result = first_content_line(caption);
    match first_content_line(title) {
        Some(title) => (title, Some(result.unwrap_or("Finished"))),
        None => (result.unwrap_or("Finished"), None),
    }
}

/// The sender shown in the `[from: ...]` line: a tab verified from the
/// kernel-reported peer ancestry bare, otherwise the claimed `--from` (or
/// `unknown`) marked `(unverified)`. Names lose `]` and control characters so
/// that neither a claimed name nor a self-set tab title can close the bracket
/// early or start a forged line.
pub fn sender_label(verified: Option<&str>, claimed: Option<&str>) -> String {
    let sanitize = |name: &str| -> String {
        name.chars()
            .filter(|character| *character != ']' && !character.is_control())
            .collect()
    };
    match verified {
        Some(verified) => sanitize(verified),
        None => format!("{} (unverified)", sanitize(claimed.unwrap_or("unknown"))),
    }
}

/// Who answers an agent's `todo ask` question.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Answerer {
    User,
    Coordinator,
}

/// An Inbox record as far as hub delivery cares.
#[derive(Clone, Copy)]
enum HubRecord {
    Question { resolved: bool },
    Completion {
        has_asker: bool,
        confirmed: bool,
        pull_request: bool,
    },
}

/// Whether a record goes to `task`'s hub in its next batch: made for that
/// task, newer than the cursor, and still open. A finished turn without a
/// session (an unmanaged terminal) has no text a hub could
/// use; one the user already looked at needs no hub.
fn hub_record_due(record: HubRecord, id: u64, hub_task: Option<Uuid>, task: Uuid, after: u64) -> bool {
    if hub_task != Some(task) || id <= after {
        return false;
    }
    match record {
        HubRecord::Question { resolved } => !resolved,
        HubRecord::Completion {
            has_asker,
            confirmed,
            pull_request,
        } => !confirmed && (has_asker || pull_request),
    }
}

/// Refuses handing an item to a tab outside the item's task (for a
/// task-less item, outside its arena), and a coordinator assigning another
/// task's item. Items saved before arenas had paths match any arena.
fn check_assignment_scope(
    todo_id: u64,
    title: &str,
    item_task: Option<Uuid>,
    item_arena: Option<&Path>,
    coordinator_task: Option<Uuid>,
    target_tasks: &[Uuid],
    target_arena: Option<&Path>,
) -> anyhow::Result<()> {
    if let Some(task) = coordinator_task {
        anyhow::ensure!(
            item_task == Some(task),
            "To do item #{todo_id} belongs to another task"
        );
    }
    let in_scope = match item_task {
        Some(task) => target_tasks.contains(&task),
        None => item_arena.is_none_or(|path| Some(path) == target_arena),
    };
    anyhow::ensure!(in_scope, "tab {title:?} is not in the task of To do item #{todo_id}");
    Ok(())
}

/// The ancestry of a CLI socket peer as the kernel reports it
/// (`LOCAL_PEERPID`). Only the socket listener should build one; a request's
/// self-reported `ancestor_pids` must never be wrapped in it.
pub struct PeerAncestry(Vec<u32>);

impl PeerAncestry {
    pub fn from_kernel(pids: Vec<u32>) -> Self {
        Self(pids)
    }
}

/// Who sent a CLI request, identified from the peer ancestry.
#[derive(Debug, PartialEq)]
pub enum CliCaller {
    /// Missing session metadata must never authorize a hook.
    Coordinator {
        task: Uuid,
        claude_session: Option<String>,
    },
    Tab { title: String },
    Unknown,
}

/// A coordinator may suggest plan changes, but sends messages only through
/// `hub answer`. It cannot write to tabs, open them or close items. Its
/// own Claude hooks report through the same socket and are let through only
/// for its own session, so they cannot overwrite another session's state.
pub fn coordinator_request_check(
    request: &serde_json::Value,
    claude_session: Option<&str>,
) -> anyhow::Result<()> {
    let request_type = request["type"].as_str().unwrap_or_default();
    match request_type {
        "plan_list" | "plan_propose" | "hub_answer" | "hub_ack" | "todo_add" | "todo_assign"
        | "todo_list" | "todo_sort" | "task_info" | "task_list" | "tab_list" | "tab_self" => Ok(()),
        "coordinator_claude_turn" | "permission_request" => {
            anyhow::ensure!(
                claude_session.is_some() && request["session_id"].as_str() == claude_session,
                "the Task Coordinator may only report its own session"
            );
            Ok(())
        }
        other => anyhow::bail!(
            "the Task Coordinator cannot {other}; use `agentium hub` commands"
        ),
    }
}

/// Unlike terminal's `last_n_non_empty_lines`, keeps blank lines inside the
/// output and only drops the empty screen rows below the cursor.
fn tail_lines(content: &str, count: usize) -> String {
    let mut lines: Vec<&str> = content.lines().map(str::trim_end).collect();
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    let start = if count == 0 {
        0
    } else {
        lines.len().saturating_sub(count)
    };
    let mut text = lines[start..].join("\n");
    if !text.is_empty() {
        text.push('\n');
    }
    text
}

/// Next state of a hook-less agent (Codex) tracked from its terminal title.
/// `None` means "not tracked": a plain title never starts tracking, so a shell
/// that sets its own title after the agent exited is left alone.
fn next_title_driven_state(
    previous: Option<ClaudeSessionState>,
    title: TitleState,
) -> Option<ClaudeSessionState> {
    match (previous, title) {
        (_, TitleState::Busy) => Some(ClaudeSessionState::Running),
        (_, TitleState::ActionRequired) => Some(ClaudeSessionState::WaitingPermission),
        (
            Some(ClaudeSessionState::Running | ClaudeSessionState::WaitingPermission),
            TitleState::Idle,
        ) => Some(ClaudeSessionState::Completed),
        (previous, TitleState::Idle) => previous,
        (_, TitleState::Empty) => None,
    }
}

struct RateLimitEntry {
    used_pct: f32,
    resets_at: i64,
}

struct RateLimits {
    five_hour: RateLimitEntry,
    seven_day: RateLimitEntry,
    received_at: Instant,
}

#[derive(Clone)]
struct BadgeEntryInfo {
    pane: Entity<Pane>,
    item: Box<dyn workspace::ItemHandle>,
    primary: String,
    secondary: String,
    notify_on_completion: bool,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct InboxOption {
    pub label: String,
    pub description: Option<String>,
}

pub use inbox_todo_view::{
    Assignee, InboxTodoKind, TodoCreator, TodoItem, TodoOutcome, TodoRequest, TodoResolution,
    TodoState, validate_todo_title,
};

/// Reply payload for `todo list`: the items of the caller's task.
#[derive(serde::Serialize)]
pub struct TodoListReply {
    pub items: Vec<TodoListEntry>,
    pub questions: Vec<serde_json::Value>,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct TodoListEntry {
    pub id: u64,
    pub kind: InboxTodoKind,
    pub state: TodoState,
    pub title: String,
    pub detail: Option<String>,
    /// The user's condition from Go, if any.
    pub condition: Option<String>,
    pub arena_name: String,
    /// Tab titles of the assigned sessions; closed ones say so.
    pub assignees: Vec<String>,
    /// Assigned to the calling session.
    pub mine: bool,
    /// Listed under Off task: not needed to finish the task.
    #[serde(default)]
    pub aside: bool,
    /// Listed under Stale: a proposal nobody touched for `STALE_AFTER`.
    #[serde(default)]
    pub stale: bool,
}

/// Whom `todo assign` points an item at.
pub enum AssignTarget {
    /// The calling session (`--to self`).
    Caller,
    /// A tab by title, in the caller's arena unless `--arena` says otherwise.
    Tab { title: String, arena: ArenaSelector },
    /// Remove the calling session (`--unassign`).
    Unassign,
}

/// The id to hand out next: every persisted kind of Inbox record shares one
/// counter, so ids stay unique across a restart.
/// The first free Inbox id, never below `minimum`. Records dropped at
/// startup free their ids, so the remaining records alone could hand out an
/// id a hub already acknowledged.
fn next_inbox_id(
    questions: &[InboxQuestion],
    completions: &[InboxCompletion],
    max_todo_id: Option<u64>,
    minimum: u64,
) -> u64 {
    questions
        .iter()
        .map(|question| question.id)
        .chain(completions.iter().map(|completion| completion.id))
        .chain(max_todo_id)
        .max()
        .map_or(1, |id| id + 1)
        .max(minimum)
}

/// What survives an Agentium restart to find the asking tab again: tab
/// entities and shell PIDs do not, but `claude --resume` keeps the session id
/// and restored ACP tabs keep their saved id.
#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InboxAsker {
    ClaudeSession { session_id: String },
    Codex { thread_id: Uuid },
    CodexAcp { saved_id: Uuid },
}

struct InboxTab {
    arena: WeakEntity<Arena>,
    pane: WeakEntity<Pane>,
    item: Box<dyn workspace::WeakItemHandle>,
}

struct PendingAssignment {
    todo_id: u64,
    started_at: Instant,
}

/// How long a tab started from Assign… may go without the hooks reporting
/// its session before the wait is given up as a hook problem.
const PENDING_ASSIGNMENT_TIMEOUT: Duration = Duration::from_secs(180);

/// One agent tab as Task Overview shows it.
struct SessionCard {
    arena_index: usize,
    arena: Entity<Arena>,
    pane: Entity<Pane>,
    item: Box<dyn workspace::ItemHandle>,
    icon: IconName,
    title: String,
    status: &'static str,
    question_ids: Vec<u64>,
    /// The tab runs a task's coordinator session.
    coordinator: bool,
    model: Option<String>,
}

/// The tab a `todo` CLI command was run from.
struct TodoCaller {
    /// `None` for a Task Coordinator, which runs in no arena.
    arena: Option<Entity<Arena>>,
    arena_index: Option<usize>,
    arena_path: Option<PathBuf>,
    arena_name: String,
    /// `None` for a plain shell: the user, not an agent, ran the command.
    asker: Option<InboxAsker>,
    item: Box<dyn workspace::ItemHandle>,
    /// The task of the Task Coordinator that ran the command.
    coordinator_task: Option<Uuid>,
}

impl TodoCaller {
    fn creator(&self) -> TodoCreator {
        match &self.asker {
            Some(asker) => TodoCreator::Session {
                asker: asker.clone(),
            },
            None => TodoCreator::Human,
        }
    }

    fn assignee(&self) -> Option<Assignee> {
        Some(Assignee {
            asker: self.asker.clone()?,
            arena_path: self.arena_path.clone(),
            arena_name: self.arena_name.clone(),
        })
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct InboxQuestion {
    id: u64,
    #[serde(default)]
    arena_path: Option<PathBuf>,
    #[serde(default)]
    resolution: Option<String>,
    #[serde(skip)]
    selected_option: Option<usize>,
    question: String,
    context: Option<String>,
    options: Vec<InboxOption>,
    recommended: Option<usize>,
    /// The agent kept working on the recommended option instead of ending
    /// its turn (`todo ask --assume`).
    #[serde(default)]
    assumed: bool,
    arena_name: String,
    asker: Option<InboxAsker>,
    #[serde(skip)]
    tab: Option<InboxTab>,
    #[serde(skip)]
    error: Option<String>,
    /// The task whose hub gets this question, fixed when it is asked: the
    /// task selected later must not move it to another hub.
    #[serde(default)]
    hub_task: Option<Uuid>,
}

impl InboxTab {
    fn live(&self) -> Option<(Entity<Arena>, Entity<Pane>, Box<dyn workspace::ItemHandle>)> {
        Some((self.arena.upgrade()?, self.pane.upgrade()?, self.item.upgrade()?))
    }
}

impl InboxQuestion {
    fn belongs_to(&self, item_id: EntityId, asker: Option<&InboxAsker>) -> bool {
        if let Some(InboxAsker::Codex { .. }) = &self.asker {
            return self.asker.as_ref() == asker;
        }
        self.tab.as_ref().is_some_and(|tab| tab.item.id() == item_id)
            || asker.is_some_and(|asker| self.asker.as_ref() == Some(asker))
    }

    /// The answer text, and whether it confirms an assumption without a
    /// message to the agent. Errors say why the answer does not fit.
    fn answer(&self, option_index: Option<usize>, note: &str) -> anyhow::Result<(String, bool)> {
        let id = self.id;
        anyhow::ensure!(self.resolution.is_none(), "question #{id} is already answered");
        let note = note.trim();
        let mut answer = match option_index {
            Some(index) => {
                let option = self
                    .options
                    .get(index)
                    .with_context(|| format!("question #{id} has no option {}", index + 1))?;
                if note.is_empty() { option.label.clone() } else { format!("{}\nNote: {note}", option.label) }
            }
            None if !self.options.is_empty() => {
                anyhow::bail!("question #{id} has options; choose one")
            }
            None if note.is_empty() => anyhow::bail!("question #{id} needs an answer text"),
            None => note.to_string(),
        };
        if let Some(assumed_index) = self.recommended.filter(|_| self.assumed) {
            // Confirming the assumption must not start another agent turn.
            if option_index == Some(assumed_index) && note.is_empty() {
                return Ok((answer, true));
            }
            if option_index == Some(assumed_index) {
                answer.push_str("\nThis matches the option you assumed; apply the note.");
            } else {
                let assumed_label = self
                    .options
                    .get(assumed_index)
                    .with_context(|| format!("question #{id} assumed a missing option"))?
                    .label
                    .as_str();
                answer.push_str(&format!("\nYou assumed \"{assumed_label}\". Revise the work you did on that assumption."));
            }
        }
        Ok((answer, false))
    }

    fn resolve(&mut self, resolution: String) {
        self.resolution = Some(resolution);
        self.selected_option = None;
        self.error = None;
    }

    fn live_tab(&self) -> Option<(Entity<Arena>, Entity<Pane>, Box<dyn workspace::ItemHandle>)> {
        self.tab.as_ref()?.live()
    }
}

/// A turn that finished, kept until the user dismisses it: the live Completed
/// state it is recorded from clears as soon as the tab is touched.
#[derive(serde::Serialize, serde::Deserialize)]
struct InboxCompletion {
    id: u64,
    #[serde(default)]
    arena_path: Option<PathBuf>,
    title: String,
    detail: String,
    arena_name: String,
    completed_at: DateTime<Utc>,
    /// Set when the user first looks at the tab. A confirmed record no longer
    /// counts toward the Inbox badge and expires after
    /// `INBOX_CONFIRMED_COMPLETION_TTL` or on restart.
    #[serde(default)]
    confirmed_at: Option<DateTime<Utc>>,
    asker: Option<InboxAsker>,
    #[serde(skip)]
    tab: Option<InboxTab>,
    /// Set for a Failed-lane record: why it failed.
    #[serde(default)]
    failure: Option<String>,
    /// Set for a PR CI failure, which has no tab.
    #[serde(default)]
    pull_request: Option<InboxPullRequest>,
    /// The task whose hub gets this record, fixed when it is recorded.
    #[serde(default)]
    hub_task: Option<Uuid>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
struct InboxPullRequest {
    arena_path: PathBuf,
    number: u32,
}

/// Identifies one finished turn of a tab. ACP tabs count their turns because
/// an observer may only see the last state of a batch of notifications;
/// terminal tabs report each state change synchronously and use turn 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FinishKey {
    failed: bool,
    turn: u64,
}

/// A tab that is Completed or Failed at one Inbox sync.
struct FinishedTab {
    item_id: EntityId,
    arena_path: Option<PathBuf>,
    key: FinishKey,
    tab: Option<InboxTab>,
    asker: Option<InboxAsker>,
    arena_name: String,
    title: String,
    detail: String,
    failure: Option<String>,
    notify: bool,
    hub_task: Option<Uuid>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecordedTabState {
    Gone,
    Busy,
    Viewed,
    Idle,
}

/// Records each tab whose finish key changed since the previous sync, replacing
/// that tab's existing record (same item, or same asker). Tabs in
/// `asking_items` are not recorded as completed: the asking agent ends its turn
/// right after `todo ask`, and that is not a finished task. They are still
/// remembered as seen, so answering the question does not record the stale
/// completion. Returns each new record id with whether to pop up a notification.
fn record_finished_tabs(
    records: &mut Vec<InboxCompletion>,
    seen: &mut HashMap<EntityId, FinishKey>,
    finished: Vec<FinishedTab>,
    asking_items: &HashSet<EntityId>,
    next_id: &mut u64,
    now: DateTime<Utc>,
) -> Vec<(u64, bool)> {
    let previous = std::mem::take(seen);
    let mut recorded = Vec::new();
    for finished in finished {
        seen.insert(finished.item_id, finished.key);
        if previous.get(&finished.item_id) == Some(&finished.key)
            || (!finished.key.failed && asking_items.contains(&finished.item_id))
        {
            continue;
        }
        records.retain(|record| {
            let same_tab = record
                .tab
                .as_ref()
                .is_some_and(|tab| tab.item.id() == finished.item_id);
            let same_asker = finished.asker.is_some() && record.asker == finished.asker;
            !same_tab && !same_asker
        });
        let id = *next_id;
        *next_id += 1;
        records.insert(
            0,
            InboxCompletion {
                id,
                arena_path: finished.arena_path,
                title: finished.title,
                detail: finished.detail,
                arena_name: finished.arena_name,
                completed_at: now,
                confirmed_at: None,
                asker: finished.asker,
                tab: finished.tab,
                failure: finished.failure,
                pull_request: None,
                hub_task: finished.hub_task,
            },
        );
        recorded.push((id, finished.notify));
    }
    recorded
}

/// Drops records whose tab is working again or that stayed confirmed past
/// `INBOX_CONFIRMED_COMPLETION_TTL`, and confirms the ones the user is looking
/// at. Returns whether anything changed.
fn age_inbox_records(
    records: &mut Vec<InboxCompletion>,
    now: DateTime<Utc>,
    state_of: impl Fn(&InboxCompletion) -> RecordedTabState,
) -> bool {
    let before = records.len();
    records.retain(|record| {
        let expired = record
            .confirmed_at
            .is_some_and(|confirmed_at| now - confirmed_at > INBOX_CONFIRMED_COMPLETION_TTL);
        !expired && state_of(record) != RecordedTabState::Busy
    });
    let mut changed = records.len() != before;
    for record in records.iter_mut() {
        if record.confirmed_at.is_none() && state_of(record) == RecordedTabState::Viewed {
            record.confirmed_at = Some(now);
            changed = true;
        }
    }
    changed
}

fn ci_is_failing(status: &CiStatus) -> bool {
    matches!(status, CiStatus::Failed | CiStatus::PendingWithFailure)
}

/// Updates the PR's Failed-lane record for a new CI result. A clean result
/// removes it whatever came before, so a failure persisted across a restart
/// clears too. A failure is recorded only on a change from a known
/// non-failing status: the first status seen (e.g. right after startup) is
/// not news, and a failure the user dismissed stays dismissed until CI
/// recovers. Returns whether records changed and the new record id.
fn apply_ci_status(
    records: &mut Vec<InboxCompletion>,
    pull_request: &InboxPullRequest,
    previous: Option<&CiStatus>,
    next: Option<&CiInfo>,
    title: String,
    arena_name: String,
    next_id: &mut u64,
    now: DateTime<Utc>,
) -> (bool, Option<u64>) {
    let Some(next) = next else {
        return (false, None);
    };
    let before = records.len();
    if !ci_is_failing(&next.status) {
        records.retain(|record| record.pull_request.as_ref() != Some(pull_request));
        return (records.len() != before, None);
    }
    if !previous.is_some_and(|previous| !ci_is_failing(previous)) {
        return (false, None);
    }
    records.retain(|record| record.pull_request.as_ref() != Some(pull_request));
    let failing_checks = next
        .checks
        .iter()
        .filter(|check| check.bucket == "fail")
        .map(|check| check.name.to_string())
        .collect::<Vec<_>>();
    let failure = if failing_checks.is_empty() {
        "CI failed".to_string()
    } else {
        format!("Failing: {}", failing_checks.join(", "))
    };
    let id = *next_id;
    *next_id += 1;
    records.insert(
        0,
        InboxCompletion {
            id,
            arena_path: None,
            title,
            detail: format!("PR #{}", pull_request.number),
            arena_name,
            completed_at: now,
            confirmed_at: None,
            asker: None,
            tab: None,
            failure: Some(failure),
            pull_request: Some(pull_request.clone()),
            hub_task: None,
        },
    );
    (true, Some(id))
}

/// Tags each CI request so a response is applied only if no newer request for
/// the same PR started since, and not at all after the arena closed or switched
/// branches. Tokens come from one counter that never resets, so a request
/// started after `forget_arena` cannot reuse an older request's token.
#[derive(Default)]
struct CiFetchGenerations {
    next_token: u64,
    latest: HashMap<(EntityId, u32), u64>,
}

impl CiFetchGenerations {
    fn start(&mut self, key: (EntityId, u32)) -> u64 {
        self.next_token += 1;
        self.latest.insert(key, self.next_token);
        self.next_token
    }

    fn is_current(&self, key: (EntityId, u32), token: u64) -> bool {
        self.latest.get(&key) == Some(&token)
    }

    fn forget_arena(&mut self, entity_id: EntityId) {
        self.latest.retain(|(id, _), _| *id != entity_id);
    }

    /// Accepts a response if its request is still the latest for the PR, and
    /// only then counts the PR as checked: a dropped response must not delay
    /// the fetch that replaces it.
    fn accept(
        &self,
        key: (EntityId, u32),
        token: u64,
        last_checked: &mut HashMap<(EntityId, u32), Instant>,
        now: Instant,
    ) -> bool {
        let current = self.is_current(key, token);
        if current {
            last_checked.insert(key, now);
        }
        current
    }
}

impl InboxCompletion {
    fn live_tab(&self) -> Option<(Entity<Arena>, Entity<Pane>, Box<dyn workspace::ItemHandle>)> {
        self.tab.as_ref()?.live()
    }
}

struct InboxEntry {
    arena_index: usize,
    arena_name: String,
    info: BadgeEntryInfo,
    is_active: bool,
    permission: Option<InboxPermissionRow>,
}

/// A Claude PermissionRequest hook held open until the user answers here.
struct InboxPermission {
    id: u64,
    session_id: String,
    tool_name: String,
    summary: String,
    suggestions: serde_json::Value,
    reply: futures::channel::oneshot::Sender<serde_json::Value>,
}

struct InboxPermissionRow {
    id: u64,
    tool_name: String,
    summary: String,
    can_always_allow: bool,
}

#[derive(Clone, Copy)]
enum InboxPermissionAnswer {
    Allow,
    AlwaysAllow,
    Deny,
}

struct InboxCompletionRow {
    id: u64,
    is_active: bool,
    title: String,
    detail: String,
    arena_name: String,
    completed_at: DateTime<Utc>,
    note: Option<&'static str>,
    failure: Option<String>,
    confirmed: bool,
    /// Items in the same tab's to-do list.
    todo_count: usize,
}

/// One task (or task-less arena) with open To do items.
struct InboxTodoRow {
    scope: task_overview::OverviewScope,
    title: String,
    item_count: usize,
    updated_at: DateTime<Utc>,
    note: Option<String>,
}

struct InboxQuestionRow {
    id: u64,
    is_active: bool,
    has_tab: bool,
    arena_name: String,
    resume_hint: Option<String>,
    question: String,
    context: Option<String>,
    options: Vec<(String, Option<String>)>,
    recommended: Option<usize>,
    assumed: bool,
    error: Option<String>,
}

/// Which text of an open question a [`Markdown`] in
/// [`AgentiumApp::inbox_question_texts`] holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum QuestionText {
    Title,
    Context,
    OptionLabel(usize),
    OptionDescription(usize),
}

/// A [`MarkdownElement`] does not inherit the surrounding div's text style,
/// so each kind of question text carries its own.
struct QuestionTextStyles {
    title: MarkdownStyle,
    context: MarkdownStyle,
    option_label: MarkdownStyle,
    option_description: MarkdownStyle,
    /// Lets the number beside the title center on its first line.
    title_line_height: Pixels,
}

impl QuestionTextStyles {
    fn new(window: &Window, cx: &App) -> Self {
        let style = |refinement| inbox_todo_view::selectable_text_style(refinement, window, cx);
        let size = |rems_size: f32| TextStyleRefinement {
            font_size: Some(rems(rems_size).into()),
            ..Default::default()
        };
        let title = style(TextStyleRefinement {
            font_weight: Some(FontWeight::SEMIBOLD),
            ..size(0.875)
        });
        let title_line_height = title.base_text_style.line_height_in_pixels(window.rem_size());
        Self {
            title,
            context: style(size(0.75)),
            option_label: style(size(0.875)),
            option_description: style(TextStyleRefinement {
                color: Some(cx.theme().colors().text_muted),
                ..size(0.75)
            }),
            title_line_height,
        }
    }

    fn for_part(&self, part: QuestionText) -> &MarkdownStyle {
        match part {
            QuestionText::Title => &self.title,
            QuestionText::Context => &self.context,
            QuestionText::OptionLabel(_) => &self.option_label,
            QuestionText::OptionDescription(_) => &self.option_description,
        }
    }
}

/// The agent a question came from, for the Asked by line closing it.
struct QuestionAsker {
    icon: Option<IconName>,
    label: String,
    /// Where a click goes; `None` while the tab is closed.
    tab: Option<(usize, Entity<Pane>, Box<dyn workspace::ItemHandle>)>,
}

#[derive(Default)]
struct InboxEntries {
    questions: Vec<InboxQuestionRow>,
    permission: Vec<InboxEntry>,
    failed: Vec<InboxCompletionRow>,
    /// Not counted in the badge: the agent is not waiting on them.
    todos: Vec<InboxTodoRow>,
    completed: Vec<InboxCompletionRow>,
    /// Shown for orientation only: running tabs need nothing from the user,
    /// so they stay out of the badge.
    in_progress: Vec<InboxEntry>,
}

#[derive(Clone, Copy)]
pub(crate) struct TerminalPidInfo {
    pub pid: u32,
    pub is_task_terminal: bool,
    /// A title-only terminal reports when it finishes, but not which prompt it ran.
    pub agent_submitted: bool,
}

#[derive(Clone)]
pub(crate) struct SharedSessionState {
    native_codex: Rc<RefCell<HashMap<EntityId, codex_native::Tab>>>,
    pub ready_shell_pids: Rc<RefCell<HashSet<u32>>>,
    pub running_shell_pids: Rc<RefCell<HashSet<u32>>>,
    pub permission_shell_pids: Rc<RefCell<HashSet<u32>>>,
    pub acknowledged_task_pids: Rc<RefCell<HashSet<u32>>>,
    pub pid_to_session_id: Rc<RefCell<HashMap<u32, String>>>,
    pub terminal_pid_cache: Rc<RefCell<HashMap<EntityId, TerminalPidInfo>>>,
}

impl SharedSessionState {
    fn new() -> Self {
        Self {
            native_codex: Default::default(),
            ready_shell_pids: Rc::new(RefCell::new(HashSet::new())),
            running_shell_pids: Rc::new(RefCell::new(HashSet::new())),
            permission_shell_pids: Rc::new(RefCell::new(HashSet::new())),
            acknowledged_task_pids: Rc::new(RefCell::new(HashSet::new())),
            pid_to_session_id: Rc::new(RefCell::new(HashMap::new())),
            terminal_pid_cache: Rc::new(RefCell::new(HashMap::new())),
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize, Default, Clone)]
pub struct PrSessionData {
    pub pr: BTreeSet<u32>,
}

pub use board::{PrProvider, PrStatus};

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum ReviewDecision {
    Approved,
    ChangesRequested,
    ReviewRequired,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum ReviewState {
    Approved,
    ChangesRequested,
    Commented,
    Dismissed,
    Pending,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ReviewEntry {
    pub user: SharedString,
    pub state: ReviewState,
    pub commit_oid: SharedString,
    pub avatar_url: SharedString,
    pub submitted_at: SharedString,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PrInfo {
    pub number: u32,
    pub title: SharedString,
    pub status: PrStatus,
    pub html_url: SharedString,
    pub review_decision: Option<ReviewDecision>,
    pub review_count: usize,
    pub head_sha: SharedString,
    pub reviews: Vec<ReviewEntry>,
    pub base_ref: SharedString,
    pub provider: PrProvider,
    /// Matched against `BoardTask::prs` instead of `html_url`: GitHub
    /// answers with a renamed repository's new name, while the origin, and
    /// so every reference made from it, keeps the old one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<board::PrRef>,
    #[serde(default)]
    pub head_ref: SharedString,
}

impl PrInfo {
    /// Entries cached before `reference` existed fall back to the URL.
    pub fn is_reference(&self, reference: &board::PrRef) -> bool {
        match &self.reference {
            Some(own) => own.key() == reference.key(),
            None => *self.html_url == reference.html_url(),
        }
    }

    fn is_same_pr(&self, other: &PrInfo) -> bool {
        match (&self.reference, &other.reference) {
            (Some(own), Some(other)) => own.key() == other.key(),
            _ => self.html_url == other.html_url,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum CiStatus {
    AllPassed,
    Failed,
    PendingWithFailure,
    PendingClean,
}

#[derive(Clone, Debug)]
pub struct CiCheckEntry {
    pub name: SharedString,
    pub bucket: SharedString,
}

#[derive(Clone, Debug)]
pub struct CiInfo {
    pub status: CiStatus,
    pub checks: Vec<CiCheckEntry>,
}

const SIDEBAR_WIDTH: f32 = 320.0;
const OVERVIEW_COLUMN_WIDTH: f32 = 400.0;
const OVERVIEW_MIN_WIDTH: f32 = 240.0;
const OVERVIEW_MAX_WIDTH: f32 = 900.0;
const OVERVIEW_RESIZE_HANDLE_SIZE: f32 = 6.0;

/// The drag payload of the overview column's resize handle; nothing is drawn
/// while dragging.
#[derive(Clone)]
struct DraggedOverviewHandle;

impl Render for DraggedOverviewHandle {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        gpui::Empty
    }
}

/// What the arena rows show about the repository containing an arena.
struct ArenaGitInfo {
    branch: Option<String>,
    head_sha: Option<String>,
    head_tags: Vec<String>,
    browser_url: Option<String>,
    lines_added: u32,
    lines_deleted: u32,
}

/// The branch, else the first tag at HEAD, else the short HEAD sha.
fn git_reference_label(info: Option<&ArenaGitInfo>) -> (Option<IconName>, SharedString) {
    let Some(info) = info else {
        return (None, SharedString::default());
    };
    if let Some(branch) = &info.branch {
        return (Some(IconName::GitBranch), branch.clone().into());
    }
    if let Some(tag) = info.head_tags.first() {
        return (Some(IconName::Tag), tag.clone().into());
    }
    if let Some(sha) = &info.head_sha {
        return (None, sha.chars().take(8).collect::<String>().into());
    }
    (None, SharedString::default())
}

/// Which task the sidebar selects once an arena becomes active. An arena
/// shared by several tasks stays with the task already selected, so switching
/// between the shared arena's tabs never flips the overview.
fn resolve_selected_task(current: Option<Uuid>, tasks_with_arena: &[Uuid]) -> Option<Uuid> {
    current
        .filter(|selected| tasks_with_arena.contains(selected))
        .or_else(|| tasks_with_arena.first().copied())
}

/// The arena a task returns to when selected: the one last active for it if
/// still open, else its first open arena. `None` empties the center rather
/// than leaving another task's arena under this task's overview.
fn arena_to_open_for_task(
    remembered: Option<EntityId>,
    live: &[(usize, EntityId)],
) -> Option<usize> {
    remembered
        .and_then(|entity_id| {
            live.iter()
                .find(|(_, candidate)| *candidate == entity_id)
                .map(|(index, _)| *index)
        })
        .or_else(|| live.first().map(|(index, _)| *index))
}

/// Terminals in one agent state across a task's open arenas, each with the
/// index of the arena its menu entry navigates to.
#[derive(Default)]
struct TaskStateDot {
    count: usize,
    entries: Vec<(usize, BadgeEntryInfo)>,
}

impl TaskStateDot {
    fn add(&mut self, arena_index: usize, entries: Vec<BadgeEntryInfo>) {
        self.count += entries.len();
        self.entries
            .extend(entries.into_iter().map(|info| (arena_index, info)));
    }
}

/// The second line of a task dot's entry when the task spans arenas, which
/// otherwise list the same command or prompt with nothing to tell them apart.
fn secondary_with_arena_name(arena_name: &str, secondary: &str) -> String {
    let secondary = truncate_for_menu(secondary);
    if secondary.is_empty() {
        arena_name.to_string()
    } else {
        format!("{arena_name} · {secondary}")
    }
}

#[derive(Default)]
struct TaskStatusDots {
    permission: TaskStateDot,
    running: TaskStateDot,
    ready: TaskStateDot,
    error: TaskStateDot,
    busy: TaskStateDot,
}

/// Agent states the dot left of a task's name can show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TaskDotState {
    Permission,
    Error,
    Ready,
    Running,
}

impl TaskDotState {
    /// An agent blocked on the user (a permission prompt, then a failure)
    /// comes before one that finished and waits for review; a running one
    /// needs nothing from the user.
    const BY_URGENCY: [Self; 4] = [Self::Permission, Self::Error, Self::Ready, Self::Running];

    fn name(self) -> &'static str {
        match self {
            Self::Permission => "permission",
            Self::Error => "error",
            Self::Ready => "ready",
            Self::Running => "running",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::Permission => "waiting for permission",
            Self::Error => "failed",
            Self::Ready => "completed",
            Self::Running => "running",
        }
    }
}

impl TaskStatusDots {
    fn get(&self, state: TaskDotState) -> &TaskStateDot {
        match state {
            TaskDotState::Permission => &self.permission,
            TaskDotState::Error => &self.error,
            TaskDotState::Ready => &self.ready,
            TaskDotState::Running => &self.running,
        }
    }

    /// The one state the task's dot shows.
    fn most_urgent(&self) -> Option<TaskDotState> {
        TaskDotState::BY_URGENCY
            .into_iter()
            .find(|state| self.get(*state).count > 0)
    }

    /// The states the single dot hides, for its tooltip.
    fn others_than(&self, shown: TaskDotState) -> Option<String> {
        let others: Vec<String> = TaskDotState::BY_URGENCY
            .into_iter()
            .filter(|state| *state != shown && self.get(*state).count > 0)
            .map(|state| format!("{} {}", self.get(state).count, state.description()))
            .collect();
        (!others.is_empty()).then(|| format!("Also {}", others.join(", ")))
    }
}

#[derive(Clone)]
enum WorktreeRow {
    Live { arena_index: usize },
    Closed { path: PathBuf },
    Missing { path: PathBuf },
}

/// Derived board state that requires filesystem calls (canonicalize/exists),
/// recomputed on board or arena changes — never during render, which runs
/// every 2 seconds via `_busy_badge_refresh_task`.
#[derive(Default)]
struct BoardCache {
    task_worktrees: HashMap<Uuid, Vec<WorktreeRow>>,
    unassigned_arenas: Vec<usize>,
}

pub struct AgentiumApp {
    plans: task_plan::Plans,
    coordinators: Entity<task_coordinator::Store>,
    coordinator_runtime: HashMap<Uuid, task_coordinator::Runtime>,
    /// Tasks whose overview shows the Coordinator tab instead of the
    /// overview itself; not persisted.
    coordinator_tab_open: HashSet<Uuid>,
    /// Tasks whose overview refresh (`task info --update`) is in flight.
    refreshing_tasks: HashSet<Uuid>,
    /// Warnings or the error of each task's last overview refresh, shown
    /// under its heading until dismissed or refreshed again.
    task_refresh_notes: HashMap<Uuid, String>,
    coordinator_claude_sources: HashMap<String, task_coordinator::Source>,
    coordinator_poll: Option<Task<()>>,
    _coordinator_subscription: Subscription,
    _coordinator_quit_subscription: Subscription,
    saved_sessions: Option<agent_sessions::Store>,
    codex_tabs: Entity<codex_acp_persistence::CodexAcpPersistence>,
    _codex_tabs_subscription: Subscription,
    _codex_quit_subscription: Subscription,
    arena_error: Option<String>,
    arenas: Vec<Entity<Arena>>,
    active_arena_index: Option<usize>,
    workspace_entity: Entity<Workspace>,
    project: Entity<Project>,
    #[allow(dead_code)]
    app_state: Arc<AppState>,
    next_arena_id: usize,
    focus_handle: FocusHandle,
    context_menu: Option<(Entity<ContextMenu>, Point<Pixels>, Subscription)>,
    badge_menu: Option<(Entity<ContextMenu>, Point<Pixels>, Subscription)>,
    rename_editor: Entity<Editor>,
    renaming_arena: Option<Entity<Arena>>,
    pub(crate) claude_sessions: HashMap<String, ClaudeSession>,
    claude_models: HashMap<String, String>,
    // Hook-less agents (Codex) tracked from their terminal title, keyed by the
    // terminal's wrapper PID. Kept apart from `claude_sessions` so Fork Session,
    // pr.json and the caffeinate monitor never see them.
    title_driven_states: HashMap<u32, ClaudeSessionState>,
    session_state: SharedSessionState,
    should_move_window: bool,
    rate_limits: Option<RateLimits>,
    codex_limits: Option<codex_native::Limits>,
    _rate_limits_refresh_task: Option<Task<()>>,
    _busy_badge_refresh_task: Task<()>,
    // Reused across `collect_busy_terminal_infos` calls to avoid reconstructing
    // the System on every sidebar render. `RefCell` is safe only so long as the
    // `borrow_mut()` inside that method is taken after the arena walk completes
    // — do not hold the borrow across the arena loop.
    sysinfo_system: RefCell<System>,
    gh_available: bool,
    // Invariant: the Vec is never empty — an arena with no PRs has no entry.
    // This keeps `contains_key` and `Option` call sites meaningful.
    pr_info: HashMap<EntityId, Vec<PrInfo>>,
    pr_last_checked: HashMap<EntityId, Instant>,
    pr_polling_timed_out: bool,
    _pr_poll_task: Option<Task<()>>,
    ci_status: HashMap<(EntityId, u32), CiInfo>,
    ci_last_checked: HashMap<(EntityId, u32), Instant>,
    ci_polling_timed_out: bool,
    _ci_poll_task: Option<Task<()>>,
    _window_activation_subscription: gpui::Subscription,
    _git_subscription: gpui::Subscription,
    _arena_subscriptions: HashMap<EntityId, gpui::Subscription>,
    pr_dirty: HashSet<EntityId>,
    last_branch_names: HashMap<EntityId, Option<String>>,
    pr_session_db: HashMap<String, HashMap<String, PrSessionData>>,
    _pr_session_db_write_task: Option<Task<()>>,
    inbox_question_writer: SerialWriter,
    // Snapshot of the most recent arena-derived PR fetch per canonical worktree
    // path, persisted so `agentium task info` can show PRs without an app
    // instance running. Loaded once at startup; see `apply_pr_fetch_result`.
    pr_cache: HashMap<String, Vec<PrInfo>>,
    _pr_cache_write_task: Option<Task<()>>,
    /// The last fetched value of each PR in some task's `prs`, keyed by
    /// `PrRef::key`. `pr_cache` cannot serve them: it holds only what the
    /// last fetch of a worktree returned, and a task can keep PRs no
    /// worktree of it fetches anymore.
    pr_ref_cache: HashMap<String, PrInfo>,
    _pr_ref_cache_write_task: Option<Task<()>>,
    github_viewer: Option<String>,
    // Space host -> id of the user the Backlog API key belongs to there.
    backlog_viewer_ids: HashMap<String, u64>,
    board: board::Board,
    _board_write_task: Option<Task<()>>,
    // Set from the Keychain item `agentium backlog login` writes; `None`
    // leaves Backlog issues and PRs unfetched.
    backlog: Option<backlog::BacklogClient>,
    // Backlog issue key -> numeric issue id, needed to list PRs by issue.
    // Ids are immutable, so entries are only dropped when the API key changes.
    backlog_issue_ids: HashMap<String, u64>,
    // Keys that Backlog reported as nonexistent (deleted issues, false-positive
    // branch segments like FIX-123); skipped on later polls to avoid re-resolving
    // every cycle. Transient failures are NOT recorded here and retry naturally.
    failed_backlog_issue_keys: HashSet<String>,
    _issue_fetch_task: Option<Task<()>>,
    /// The task whose overview the column beside the sidebar shows. `None`
    /// while the active arena belongs to no task (the overview then shows
    /// that arena) or nothing is open.
    selected_task: Option<Uuid>,
    /// The arena shown in the center the last time each task was selected,
    /// so selecting a task again returns to where the user was.
    last_active_arena: HashMap<Uuid, EntityId>,
    overview: Entity<task_overview::TaskOverview>,
    /// Scopes whose overview the user hid. Kept per task so switching tasks
    /// restores each one's own state; not persisted.
    collapsed_overviews: HashSet<Option<task_overview::OverviewScope>>,
    /// Dragged at the column's right edge; not persisted.
    overview_width: Pixels,
    agent_activity: Option<(EntityId, Point<Pixels>)>,
    inbox_questions: Vec<InboxQuestion>,
    next_inbox_question_id: u64,
    inbox_completions: Vec<InboxCompletion>,
    inbox_todos: Entity<inbox_todo_view::InboxTodos>,
    /// Lists whose closed owner tab is being brought back; the detail tab
    /// opens once the owner binds.
    pending_todo_restores: HashMap<u64, inbox_todo_view::PendingRestore>,
    /// Why restoring a list's owner tab failed, shown on its row until the
    /// next click retries.
    todo_restore_errors: HashMap<u64, String>,
    /// Claude Code tabs started from an item's Assign… menu, by tab item id:
    /// the item is assigned once the hooks report the tab's session.
    pending_todo_assignments: HashMap<EntityId, PendingAssignment>,
    /// Tabs still being created for an item, by item id: the token lets a
    /// Cancel invalidate a launch that has not produced its tab yet.
    pending_todo_launches: HashMap<u64, Vec<Uuid>>,
    /// Why a session started for an item never became its assignee, shown
    /// on the item until dismissed.
    todo_session_errors: HashMap<u64, String>,
    _inbox_todos_subscription: Subscription,
    inbox_note_editors: HashMap<u64, Entity<Editor>>,
    /// Open questions' texts, kept across renders because the user's text
    /// selection lives in the entity.
    inbox_question_texts: HashMap<(u64, QuestionText), Entity<Markdown>>,
    inbox_permissions: Vec<InboxPermission>,
    completion_notifications: Vec<WindowHandle<agent_notification::AgentNotification>>,
    _completion_notification_subscriptions: Vec<Subscription>,
    _completion_notification_opening: Task<()>,
    /// Tabs seen Completed or Failed on the previous sync, so a finished turn
    /// is recorded once, and not again after a dismiss.
    inbox_finished_items: HashMap<EntityId, FinishKey>,
    ci_fetch_generations: CiFetchGenerations,
    _inbox_completions_write_task: Option<Task<()>>,
    renaming_task: Option<Uuid>,
    task_rename_editor: Entity<Editor>,
    adding_issue_to_task: Option<Uuid>,
    issue_input_editor: Entity<Editor>,
    issue_input_error: Option<SharedString>,
    board_cache: BoardCache,
    /// Cancelled turns counted per Codex ACP tab at the last sync.
    acp_cancelled_turns: HashMap<Uuid, u64>,
    #[cfg(target_os = "macos")]
    caffeinate_absent_since: HashMap<String, Instant>,
    #[cfg(target_os = "macos")]
    _caffeinate_monitor_task: Task<()>,
}

impl AgentiumApp {
    pub fn new(
        workspace_entity: Entity<Workspace>,
        project: Entity<Project>,
        app_state: Arc<AppState>,
        env_loaded: futures::future::Shared<futures::channel::oneshot::Receiver<()>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let coordinators = cx.new(|_| {
            task_coordinator::Store::new(paths::data_dir().join("task_coordinators.json"))
        });
        let coordinator_subscription = cx.observe(&coordinators, |_, _, cx| cx.notify());
        let coordinator_quit_subscription = cx.on_app_quit(|this, cx| {
            this.snapshot_all_coordinators(cx);
            let plans = this.plans.writer.last();
            let pending = this.coordinators.update(cx, |store, _| store.finish());
            async move {
                if let Some(pending) = pending
                    && let Err(error) = pending.await
                {
                    log::error!("Coordinator state was not saved before quitting: {error}");
                }
                if let Some(plans) = plans && let Err(error) = plans.await {
                    log::error!("Plans were not saved before quitting: {error}");
                }
            }
        });
        let codex_tabs = cx.new(|_| {
            codex_acp_persistence::CodexAcpPersistence::new(
                paths::data_dir().join("codex_acp_tabs.json"),
            )
        });
        let codex_tabs_subscription = cx.observe(&codex_tabs, |_, _, cx| cx.notify());
        if let Some(login) = cx
            .try_global::<codex_acp_view::LoginEnvironmentReady>()
            .cloned()
        {
            cx.spawn(async move |this, cx| {
                if login.0.await.is_err() {
                    return;
                }
                let environment = cx.update(|cx| {
                    use settings::Settings as _;
                    terminal::terminal_settings::TerminalSettings::get(None, cx)
                        .env
                        .clone()
                });
                if let Ok(Some(limits)) = cx
                    .background_spawn(codex_native::Limits::read(environment))
                    .await
                {
                    this.update(cx, |this, cx| {
                        if this.codex_limits.is_none() {
                            this.codex_limits = Some(limits);
                            this.refresh_rate_limits(cx);
                        }
                    })
                    .log_err();
                }
            })
            .detach();
        }
        let codex_quit_subscription = cx.on_app_quit(|this, cx| {
            let sessions = this.snapshot_sessions(cx);
            let unfinished = this
                .session_state
                .native_codex
                .borrow()
                .values()
                .filter_map(|tab| tab.provisional_thread())
                .collect::<Vec<_>>();
            for id in unfinished {
                this.stop_codex_session(id, false, cx);
            }
            let todo_write = this.inbox_todos.read(cx).writer().last();
            this.session_state.native_codex.borrow_mut().clear();
            for arena in this.arenas.clone() {
                this.sync_codex_tabs(&arena, cx);
            }
            let pending = this.codex_tabs.update(cx, |store, _| store.finish());
            async move {
                if let Some(write) = todo_write
                    && let Err(error) = write.await
                {
                    log::error!("Could not persist To do assignments before quit: {error}");
                }
                if let Some(sessions) = sessions {
                    agent_sessions::save(&paths::data_dir().join("agent_sessions.json"), &sessions)
                        .log_err();
                }
                if let Some(pending) = pending {
                    pending.await;
                }
            }
        });
        let git_store = project.read(cx).git_store().clone();
        let git_subscription = cx.subscribe(&git_store, |this, _, event: &GitStoreEvent, cx| {
            if let GitStoreEvent::RepositoryUpdated(_, RepositoryEvent::HeadChanged, _) = event {
                if let Some(arena) = this.active_arena().cloned() {
                    let entity_id = arena.entity_id();

                    let current_branch = this.branch_name_for_arena(entity_id, cx);
                    // Only reset the dirty flag when the branch name actually
                    // changed (a real branch switch), not on commits/rebases
                    // that merely advance HEAD on the same branch.
                    if let Some(previous) = this.last_branch_names.get(&entity_id) {
                        if *previous != current_branch {
                            this.pr_dirty.remove(&entity_id);
                        }
                    }
                    this.last_branch_names.insert(entity_id, current_branch);

                    this.pr_info.remove(&entity_id);
                    this.ci_status.retain(|(id, _), _| *id != entity_id);
                    this.ci_fetch_generations.forget_arena(entity_id);
                    if this.gh_available || this.backlog.is_some() {
                        this.fetch_pr_for_arena(entity_id, cx);
                    }
                }
            }
            cx.notify();
        });

        let rename_editor = cx.new(|cx| Editor::single_line(window, cx));
        cx.subscribe_in(&rename_editor, window, |this: &mut Self, _, event: &EditorEvent, _window, cx| {
            if let EditorEvent::Blurred = event {
                this.finish_rename_arena(false, cx);
            }
        }).detach();

        let task_rename_editor = cx.new(|cx| Editor::single_line(window, cx));
        cx.subscribe_in(&task_rename_editor, window, |this: &mut Self, _, event: &EditorEvent, _window, cx| {
            if let EditorEvent::Blurred = event {
                this.finish_rename_task(false, cx);
            }
        }).detach();

        let issue_input_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("PROJ-123 / owner/repo#12 / URL", window, cx);
            editor
        });
        cx.subscribe_in(&issue_input_editor, window, |this: &mut Self, _, event: &EditorEvent, _window, cx| {
            if let EditorEvent::Blurred = event {
                this.finish_add_issue(false, cx);
            }
        }).detach();

        let window_activation_subscription =
            cx.observe_window_activation(window, |this, window, cx| {
                if window.is_window_active() {
                    if (this.gh_available || this.backlog.is_some())
                        && this._pr_poll_task.is_none()
                        && !this.pr_polling_timed_out
                    {
                        this.start_pr_polling(cx);
                    }
                    if this.gh_available
                        && this._ci_poll_task.is_none()
                        && !this.ci_polling_timed_out
                    {
                        this.start_ci_polling(cx);
                    }
                    // Closed/missing worktree rows can go stale if directories
                    // are deleted or recreated outside Agentium.
                    this.rebuild_board_cache(cx);
                    // Re-render so rate limit rows can detect expired reset times
                    // and hide progress bars immediately on app reactivation.
                    if this.rate_limits.is_some() {
                        cx.notify();
                    }
                } else {
                    this._pr_poll_task = None;
                    this._ci_poll_task = None;
                }
                cx.notify();
            });

        let backlog_credentials = cx.read_credentials(backlog::CREDENTIALS_URL);
        cx.spawn(async move |this, cx| {
            // Wait for the login shell environment before probing: a Finder
            // launch starts with a minimal PATH, and probing too early would
            // permanently disable gh integration for the session.
            env_loaded.await.ok();
            let gh_available = cx
                .background_executor()
                .spawn(version_check_succeeds("gh"))
                .await;
            let backlog_credentials = backlog_credentials
                .await
                .log_err()
                .flatten()
                .and_then(|item| backlog::BacklogCredentials::from_keychain_item(item).log_err());
            this.update(cx, |this, cx| {
                this.gh_available = gh_available;
                this.backlog = backlog_credentials
                    .map(|credentials| backlog::BacklogClient::new(cx.http_client(), credentials));
                if gh_available || this.backlog.is_some() {
                    this.start_pr_polling(cx);
                    this.fetch_issue_metadata(true, cx);
                }
                if gh_available {
                    this.start_ci_polling(cx);
                }
            })
            .ok();
        })
        .detach();

        #[cfg(target_os = "macos")]
        let caffeinate_monitor_task = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_secs(3))
                    .await;

                let sessions_to_check: Vec<(String, u32)> = this
                    .update(cx, |this, _cx| {
                        this.claude_sessions
                            .iter()
                            .filter_map(|(session_id, session)| {
                                if !matches!(
                                    session.state,
                                    ClaudeSessionState::Running
                                        | ClaudeSessionState::WaitingPermission
                                ) {
                                    return None;
                                }
                                session
                                    .ancestor_pids
                                    .first()
                                    .map(|&pid| (session_id.clone(), pid))
                            })
                            .collect()
                    })
                    .unwrap_or_default();

                if sessions_to_check.is_empty() {
                    if this.update(cx, |_, _| {}).is_err() {
                        break;
                    }
                    continue;
                }

                let mut results: Vec<(String, bool, bool)> = Vec::new();
                for (session_id, claude_pid) in sessions_to_check {
                    let (alive, has_caffeinate) = cx
                        .background_executor()
                        .spawn(async move {
                            let alive =
                                unsafe { libc::kill(claude_pid as i32, 0) == 0 };
                            if !alive {
                                return (false, false);
                            }
                            let has_caff = smol::process::Command::new("pgrep")
                                .args(&[
                                    "-P",
                                    &claude_pid.to_string(),
                                    "caffeinate",
                                ])
                                .output()
                                .await
                                .map_or(false, |o| o.status.success());
                            (alive, has_caff)
                        })
                        .await;
                    results.push((session_id, alive, has_caffeinate));
                }

                let should_stop = this
                    .update(cx, |this, cx| {
                        let mut changed = false;
                        let mut stopped = Vec::new();
                        for (session_id, alive, has_caffeinate) in &results {
                            let is_active = this
                                .claude_sessions
                                .get(session_id)
                                .map_or(false, |s| {
                                    matches!(
                                        s.state,
                                        ClaudeSessionState::Running
                                            | ClaudeSessionState::WaitingPermission
                                    )
                                });
                            if !is_active {
                                this.caffeinate_absent_since.remove(session_id);
                                continue;
                            }

                            if !alive {
                                // The Claude process is gone — drop the session entirely
                                // so that pid_to_session_id releases the wrapper PID and
                                // the terminal can show as a non-Claude busy terminal
                                // again. SessionEnd is the canonical cleanup path; this
                                // is the safety net for hard kills (SIGKILL, terminal
                                // close, crash) where SessionEnd doesn't fire.
                                if this.claude_sessions.remove(session_id).is_some() {
                                    changed = true;
                                    stopped.push(session_id.clone());
                                }
                                this.caffeinate_absent_since.remove(session_id);
                            } else if *has_caffeinate {
                                this.caffeinate_absent_since.remove(session_id);
                            } else {
                                let absent_since = this
                                    .caffeinate_absent_since
                                    .entry(session_id.clone())
                                    .or_insert_with(Instant::now);
                                if absent_since.elapsed() > Duration::from_secs(5)
                                {
                                    if let Some(session) =
                                        this.claude_sessions.get_mut(session_id)
                                    {
                                        session.state = ClaudeSessionState::Idle;
                                        changed = true;
                                        stopped.push(session_id.clone());
                                    }
                                    this.caffeinate_absent_since
                                        .remove(session_id);
                                }
                            }
                        }
                        for session_id in stopped {
                            this.release_todos_of(
                                &InboxAsker::ClaudeSession { session_id },
                                cx,
                            );
                        }

                        if changed {
                            this.sync_session_derived_state();
                            this.notify_all_panes(cx);
                            cx.notify();
                        }
                    })
                    .is_err();

                if should_stop {
                    break;
                }
            }
        });

        // Periodically re-render so the "busy non-Claude" sidebar badge updates.
        // No GPUI event fires when `tcgetpgrp` state changes (e.g. user runs
        // `sleep 30` at a shell prompt), so we poll at a modest cadence.
        let busy_badge_refresh_task = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_secs(2))
                    .await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        });

        let inbox_questions: Vec<InboxQuestion> = load_inbox_file(INBOX_QUESTIONS_FILE);
        let mut inbox_completions: Vec<InboxCompletion> = load_inbox_file(INBOX_COMPLETIONS_FILE);
        inbox_completions.retain(|completion| completion.confirmed_at.is_none());
        let board = board::load_board();
        // Lists written by earlier versions take fresh ids from the shared
        // Inbox counter while they are migrated to items.
        // Applied before the To do list loads, whose migration also takes ids.
        // A link to an expired To do must not later point to an unrelated item.
        let plans = task_plan::Plans::load(paths::data_dir().join("plans.json"));
        let acked_floor = coordinators.read(cx).max_acked_inbox_id()
            .max(plans.max_link_id()).saturating_add(1);
        let mut next_inbox_question_id =
            next_inbox_id(&inbox_questions, &inbox_completions, None, acked_floor);
        let inbox_todos = cx.new(|cx| {
            let mut todos = inbox_todo_view::InboxTodos::load(
                Some(paths::data_dir().join(INBOX_TODOS_FILE)),
                &|path| {
                    board
                        .tasks_containing_worktree(path)
                        .first()
                        .map(|task| task.id)
                },
                &mut next_inbox_question_id,
            );
            todos.persist_migration(cx);
            todos
        });
        let inbox_todos_subscription = cx.observe(&inbox_todos, |this, _, cx| {
            for arena in &this.arenas {
                arena.update(cx, |_, cx| cx.notify());
            }
            cx.notify();
        });
        let next_inbox_question_id = next_inbox_question_id.max(next_inbox_id(
            &[],
            &[],
            inbox_todos.read(cx).max_id(),
            0,
        ));
        let overview = {
            let app = cx.entity();
            cx.new(|cx| task_overview::TaskOverview::new(app, cx))
        };
        let mut this = Self {
            plans,
            coordinators,
            coordinator_runtime: HashMap::new(),
            coordinator_tab_open: HashSet::new(),
            refreshing_tasks: HashSet::new(),
            task_refresh_notes: HashMap::new(),
            coordinator_claude_sources: HashMap::new(),
            coordinator_poll: None,
            _coordinator_subscription: coordinator_subscription,
            _coordinator_quit_subscription: coordinator_quit_subscription,
            saved_sessions: agent_sessions::load(&paths::data_dir().join("agent_sessions.json"))
                .log_err(),
            codex_tabs,
            _codex_tabs_subscription: codex_tabs_subscription,
            _codex_quit_subscription: codex_quit_subscription,
            arena_error: None,
            arenas: Vec::new(),
            active_arena_index: None,
            workspace_entity,
            project,
            app_state,
            next_arena_id: 0,
            focus_handle: cx.focus_handle(),
            context_menu: None,
            badge_menu: None,
            rename_editor,
            renaming_arena: None,
            claude_sessions: HashMap::new(),
            claude_models: HashMap::new(),
            title_driven_states: HashMap::new(),
            should_move_window: false,
            rate_limits: None,
            codex_limits: None,
            _rate_limits_refresh_task: None,
            _busy_badge_refresh_task: busy_badge_refresh_task,
            // The RefreshKind here is irrelevant — no processes are loaded at
            // construction time. The actual refresh spec is passed to
            // `refresh_processes_specifics` per call.
            sysinfo_system: RefCell::new(System::new()),
            session_state: SharedSessionState::new(),
            gh_available: false,
            pr_info: HashMap::new(),
            pr_last_checked: HashMap::new(),
            pr_polling_timed_out: false,
            _pr_poll_task: None,
            ci_status: HashMap::new(),
            ci_last_checked: HashMap::new(),
            ci_polling_timed_out: false,
            _ci_poll_task: None,
            _window_activation_subscription: window_activation_subscription,
            _git_subscription: git_subscription,
            _arena_subscriptions: HashMap::new(),
            pr_dirty: HashSet::new(),
            last_branch_names: HashMap::new(),
            pr_session_db: load_pr_session_db(),
            _pr_session_db_write_task: None,
            inbox_question_writer: SerialWriter::default(),
            _inbox_completions_write_task: None,
            pr_cache: load_pr_cache(),
            _pr_cache_write_task: None,
            pr_ref_cache: load_pr_ref_cache(),
            _pr_ref_cache_write_task: None,
            github_viewer: None,
            backlog_viewer_ids: HashMap::new(),
            board,
            _board_write_task: None,
            backlog: None,
            backlog_issue_ids: HashMap::new(),
            failed_backlog_issue_keys: HashSet::new(),
            _issue_fetch_task: None,
            selected_task: None,
            last_active_arena: HashMap::new(),
            overview,
            collapsed_overviews: HashSet::new(),
            overview_width: px(OVERVIEW_COLUMN_WIDTH),
            agent_activity: None,
            next_inbox_question_id,
            inbox_questions,
            inbox_completions,
            inbox_todos,
            pending_todo_restores: HashMap::new(),
            todo_restore_errors: HashMap::new(),
            pending_todo_assignments: HashMap::new(),
            pending_todo_launches: HashMap::new(),
            todo_session_errors: HashMap::new(),
            _inbox_todos_subscription: inbox_todos_subscription,
            inbox_note_editors: HashMap::new(),
            inbox_question_texts: HashMap::new(),
            inbox_permissions: Vec::new(),
            completion_notifications: Vec::new(),
            _completion_notification_subscriptions: Vec::new(),
            _completion_notification_opening: Task::ready(()),
            inbox_finished_items: HashMap::new(),
            ci_fetch_generations: CiFetchGenerations::default(),
            renaming_task: None,
            task_rename_editor,
            adding_issue_to_task: None,
            issue_input_editor,
            issue_input_error: None,
            board_cache: BoardCache::default(),
            acp_cancelled_turns: HashMap::new(),
            #[cfg(target_os = "macos")]
            caffeinate_absent_since: HashMap::new(),
            #[cfg(target_os = "macos")]
            _caffeinate_monitor_task: caffeinate_monitor_task,
        };
        this.rebuild_board_cache(cx);
        this.start_coordinator_poll(window, cx);
        this
    }

    pub fn add_arena_with_path(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let path = match std::fs::canonicalize(&path) {
            Ok(path) => path,
            Err(error) => {
                self.arena_error = Some(format!("Could not open {}: {error}", path.display()));
                cx.notify();
                return;
            }
        };
        if let Some(index) = self
            .arenas
            .iter()
            .position(|arena| arena.read(cx).working_directory.as_ref() == Some(&path))
        {
            self.switch_arena(index, window, cx);
            return;
        }
        self.arena_error = None;
        self.project
            .update(cx, |project, cx| {
                project.create_worktree(&path, true, cx)
            })
            .detach_and_log_err(cx);

        let db = WorkspaceDb::global(cx);
        let paths = vec![path.clone()];
        cx.background_spawn(async move {
            db.save_local_workspace_paths(&paths).await;
        })
        .detach();

        self.add_arena_inner(Some(path), window, cx);
    }




    fn add_arena_inner(
        &mut self,
        working_directory: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let arena_id = self.next_arena_id;
        self.next_arena_id += 1;

        let name = self.resolve_arena_name(working_directory.as_deref(), arena_id, cx);

        let workspace_weak = self.workspace_entity.downgrade();
        let project = self.project.clone();
        let session_state = self.session_state.clone();
        let saved_tabs = working_directory
            .as_ref()
            .map(|path| self.codex_tabs.read(cx).tabs(path))
            .unwrap_or_default();

        let arena_entity = cx.new(|cx| {
            Arena::new(arena_id, name, workspace_weak, project, working_directory, session_state, window, cx)
        });

        let subscription =
            cx.subscribe(
                &arena_entity,
                |this, arena, event: &ArenaEvent, cx| match event {
                    ArenaEvent::CodexTabsChanged => {
                        this.sync_codex_tabs(&arena, cx);
                        // Records ACP completions and failures while nothing
                        // renders (e.g. Agentium in the background).
                        this.sync_inbox_completions(cx);
                        this.sync_acp_cancellations(cx);
                    }
                    ArenaEvent::CodexLimits(limits) => {
                        this.codex_limits = Some(limits.clone());
                        this.refresh_rate_limits(cx);
                    }
                    ArenaEvent::CodexStopped {
                        thread_id,
                        persisted,
                    } => {
                        let asker = InboxAsker::Codex {
                            thread_id: *thread_id,
                        };
                        if this.tab_for_asker(&asker, cx).is_none() {
                            this.stop_codex_session(*thread_id, *persisted, cx);
                        }
                    }
                    ArenaEvent::CodexSessionChanged => {
                        this.save_pr_session_mapping(arena.entity_id(), cx)
                    }
                    ArenaEvent::ActiveItemChanged => cx.notify(),
                    // Claude session clearing routes through AgentiumApp because
                    // claude_sessions state lives here. Non-Claude task acknowledgment
                    // is handled locally in Arena::handle_key_input via the shared
                    // acknowledged_task_pids set.
                    ArenaEvent::TerminalKeyInput { shell_pid } => {
                        this.clear_session_for_shell_pid(*shell_pid, cx);
                    }
                    ArenaEvent::TerminalTitleState { item_id, shell_pid, state } => {
                        this.handle_terminal_title_state(*item_id, *shell_pid, *state, cx);
                    }
                },
            );
        self._arena_subscriptions
            .insert(arena_entity.entity_id(), subscription);

        self.arenas.push(arena_entity.clone());
        arena_entity.update(cx, |arena, cx| {
            if let Some(directory) = &arena.working_directory
                && let Some(sessions) = self
                    .saved_sessions
                    .as_ref()
                    .and_then(|store| store.get(directory))
            {
                arena.active_pane.update(cx, |pane, cx| {
                    for session in sessions {
                        let tab =
                            cx.new(|cx| agent_sessions::Sleeping::new(session.clone(), window, cx));
                        pane.add_item_inner(Box::new(tab), false, false, false, None, window, cx);
                    }
                });
            }
            for saved in saved_tabs {
                arena.add_codex_acp(None, Some(saved), window, cx).log_err();
            }
        });
        self.active_arena_index = Some(self.arenas.len() - 1);
        arena_entity.update(cx, |arena, cx| {
            arena.activate_context(cx);
        });
        if self.gh_available || self.backlog.is_some() {
            self.fetch_pr_for_arena(arena_entity.entity_id(), cx);
        }
        self.rebuild_board_cache(cx);
        self.sync_selection_to_active_arena(cx);
        let focus = arena_entity.focus_handle(cx);
        focus.focus(window, cx);
        cx.notify();
    }

    fn sync_codex_tabs(&mut self, arena: &Entity<Arena>, cx: &mut Context<Self>) {
        if !self.arenas.contains(arena) {
            return;
        }
        let arena = arena.read(cx);
        if let Some(directory) = arena.working_directory.clone() {
            let tabs = arena.codex_tabs(cx);
            self.codex_tabs
                .update(cx, |store, cx| store.replace(directory, tabs, cx));
        }
    }

    fn resume_codex_conversation(
        &mut self,
        origin: &Entity<Arena>,
        directory: &Path,
        session_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let origin_index = self
            .arenas
            .iter()
            .position(|arena| arena == origin)
            .ok_or_else(|| anyhow::anyhow!("The originating Arena is no longer open"))?;
        let existing = codex_acp_resume::resume_target(
            &self.arenas,
            origin,
            directory,
            session_id,
            self.codex_tabs.read(cx),
            cx,
        )?;
        self.switch_arena(origin_index, window, cx);
        if let Some(codex_acp_resume::OpenConversation { pane, view }) = existing {
            let index = pane
                .read(cx)
                .index_for_item(&view)
                .ok_or_else(|| anyhow::anyhow!("The conversation tab is no longer open"))?;
            pane.update(cx, |pane, cx| {
                pane.activate_item(index, true, true, window, cx);
                pane.zoom_out(&ZoomOut, window, cx);
            });
            window.focus(&view.focus_handle(cx), cx);
        } else {
            origin.update(cx, |arena, cx| {
                arena.resume_codex_tab(session_id.to_owned(), window, cx)
            })?;
            self.sync_codex_tabs(origin, cx);
        }
        Ok(())
    }

    /// Tasks whose worktree rows include the live arena at `index`, in board
    /// order. Reads the board cache so render paths can call it without
    /// touching the filesystem.
    fn tasks_with_live_arena(&self, index: usize) -> Vec<Uuid> {
        self.board
            .active_tasks()
            .filter(|task| {
                self.board_cache
                    .task_worktrees
                    .get(&task.id)
                    .is_some_and(|rows| {
                        rows.iter().any(|row| {
                            matches!(row, WorktreeRow::Live { arena_index } if *arena_index == index)
                        })
                    })
            })
            .map(|task| task.id)
            .collect()
    }

    /// Points the sidebar selection and the overview column at the active
    /// arena. An arena shared by several tasks stays with the task already
    /// selected; otherwise the first task in board order wins.
    fn sync_selection_to_active_arena(&mut self, cx: &mut Context<Self>) {
        let Some(index) = self.active_arena_index else {
            self.selected_task = None;
            self.set_overview_scope(None, cx);
            return;
        };
        let entity_id = self.arenas[index].entity_id();
        let tasks = self.tasks_with_live_arena(index);
        let task = resolve_selected_task(self.selected_task, &tasks);
        self.selected_task = task;
        match task {
            Some(task_id) => {
                self.last_active_arena.insert(task_id, entity_id);
                self.set_overview_scope(Some(task_overview::OverviewScope::Task(task_id)), cx);
            }
            None => {
                self.set_overview_scope(Some(task_overview::OverviewScope::Arena(entity_id)), cx);
            }
        }
    }

    fn set_overview_scope(
        &mut self,
        scope: Option<task_overview::OverviewScope>,
        cx: &mut Context<Self>,
    ) {
        self.overview.update(cx, |overview, cx| {
            if overview.scope != scope {
                overview.scope = scope;
                overview.plans = Default::default();
                cx.notify();
            }
        });
    }

    /// Shows the task's overview and returns the center to the arena the user
    /// last had open for it. A task with no open arena empties the center.
    fn select_task(&mut self, task_id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        if !self.board.tasks.iter().any(|task| task.id == task_id) {
            return;
        }
        if let Some(previous) = self.selected_task.filter(|previous| *previous != task_id) {
            self.release_coordinator_focus(previous, window, cx);
        }
        self.selected_task = Some(task_id);
        self.agent_activity = None;
        match self.arena_to_open_for_task(task_id) {
            Some(index) => self.switch_arena(index, window, cx),
            None => {
                self.active_arena_index = None;
                self.focus_handle.focus(window, cx);
                self.set_overview_scope(Some(task_overview::OverviewScope::Task(task_id)), cx);
                cx.notify();
            }
        }
    }

    fn arena_to_open_for_task(&self, task_id: Uuid) -> Option<usize> {
        let live: Vec<(usize, EntityId)> = self
            .board_cache
            .task_worktrees
            .get(&task_id)
            .into_iter()
            .flatten()
            .filter_map(|row| match row {
                WorktreeRow::Live { arena_index } => self
                    .arenas
                    .get(*arena_index)
                    .map(|arena| (*arena_index, arena.entity_id())),
                WorktreeRow::Closed { .. } | WorktreeRow::Missing { .. } => None,
            })
            .collect();
        arena_to_open_for_task(self.last_active_arena.get(&task_id).copied(), &live)
    }

    fn switch_arena(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index < self.arenas.len() {
            self.agent_activity = None;
            self.active_arena_index = Some(index);
            self.sync_selection_to_active_arena(cx);
            self.arenas[index].update(cx, |arena, cx| {
                arena.activate_context(cx);
            });
            if self.gh_available || self.backlog.is_some() {
                let entity_id = self.arenas[index].entity_id();
                let pr_stale = self
                    .pr_last_checked
                    .get(&entity_id)
                    .map_or(true, |t| t.elapsed() > Duration::from_secs(60));
                if pr_stale {
                    self.fetch_pr_for_arena(entity_id, cx);
                }
                let ci_stale_numbers: Vec<u32> = self
                    .pr_info
                    .get(&entity_id)
                    .map(|prs| {
                        prs.iter()
                            .filter(|pr| {
                                pr.provider == PrProvider::GitHub
                                    && self
                                        .ci_last_checked
                                        .get(&(entity_id, pr.number))
                                        .map_or(true, |t| t.elapsed() > Duration::from_secs(60))
                            })
                            .map(|pr| pr.number)
                            .collect()
                    })
                    .unwrap_or_default();
                for pr_number in ci_stale_numbers {
                    self.fetch_ci_for_arena(entity_id, pr_number, cx);
                }
            }
            let focus = self.arenas[index].focus_handle(cx);
            focus.focus(window, cx);
            cx.notify();
        }
    }

    fn active_arena(&self) -> Option<&Entity<Arena>> {
        self.active_arena_index
            .and_then(|i| self.arenas.get(i))
    }

    fn update_active_arena(
        &mut self,
        cx: &mut Context<Self>,
        update: impl FnOnce(&mut Arena, &mut Context<Arena>),
    ) {
        if let Some(arena) = self.active_arena().cloned() {
            arena.update(cx, update);
        }
    }

    /// The innermost repository containing `working_dir`, read from the git
    /// store already in memory.
    fn arena_git_info(&self, working_dir: &Path, cx: &App) -> Option<ArenaGitInfo> {
        let git_store = self.project.read(cx).git_store().read(cx);
        git_store
            .repositories()
            .values()
            .filter(|repo| working_dir.starts_with(repo.read(cx).work_directory_abs_path.as_ref()))
            .max_by_key(|repo| repo.read(cx).work_directory_abs_path.clone())
            .map(|repo| {
                let repo = repo.read(cx);
                let (lines_added, lines_deleted) =
                    repo.cached_status().fold((0u32, 0u32), |(added, deleted), entry| {
                        match &entry.diff_stat {
                            Some(stat) => (added + stat.added, deleted + stat.deleted),
                            None => (added, deleted),
                        }
                    });
                ArenaGitInfo {
                    branch: repo.branch.as_ref().map(|branch| branch.name().to_string()),
                    head_sha: repo.head_commit.as_ref().map(|commit| commit.sha.to_string()),
                    head_tags: repo.head_tags.iter().map(|tag| tag.to_string()).collect(),
                    browser_url: repo
                        .remote_origin_url
                        .as_deref()
                        .and_then(remote_url_to_browser_url),
                    lines_added,
                    lines_deleted,
                }
            })
    }

    /// Keeps the sidebar selection and the overview scope consistent with the
    /// board and the open arenas after either changed. A selected task whose
    /// arenas are all closed keeps its overview over an empty center, as does
    /// one selected while the center is empty; everything else follows the
    /// active arena.
    fn reconcile_selection(&mut self, cx: &mut Context<Self>) {
        let selected = self
            .selected_task
            .filter(|task_id| self.board.active_tasks().any(|task| task.id == *task_id));
        self.selected_task = selected;
        let Some(task_id) = selected else {
            self.sync_selection_to_active_arena(cx);
            return;
        };
        let selected_has_open_arena = self
            .board_cache
            .task_worktrees
            .get(&task_id)
            .is_some_and(|rows| rows.iter().any(|row| matches!(row, WorktreeRow::Live { .. })));
        // With no active arena, syncing would clear the selection.
        if selected_has_open_arena && self.active_arena_index.is_some() {
            self.sync_selection_to_active_arena(cx);
        } else {
            if !selected_has_open_arena {
                self.active_arena_index = None;
            }
            self.set_overview_scope(Some(task_overview::OverviewScope::Task(task_id)), cx);
        }
    }

    fn start_pr_polling(&mut self, cx: &mut Context<Self>) {
        self._pr_poll_task = Some(cx.spawn(async move |this, cx| {
            loop {
                let fetch_info = this
                    .update(cx, |this, cx| {
                        this.active_arena().and_then(|arena| {
                            let arena_ref = arena.read(cx);
                            let working_dir = arena_ref.working_directory.clone()?;
                            let entity_id = arena.entity_id();
                            Some((entity_id, working_dir, this.pr_fetch_context(entity_id, cx)))
                        })
                    })
                    .ok()
                    .flatten();

                if let Some((entity_id, working_dir, context)) = fetch_info {
                    let start = Instant::now();
                    let result = cx
                        .background_executor()
                        .spawn(async move { fetch_pr_list(&working_dir, context).await })
                        .await;
                    let elapsed = start.elapsed();

                    let should_stop = this
                        .update(cx, |this, cx| {
                            if elapsed > Duration::from_secs(5) {
                                this.pr_polling_timed_out = true;
                                this._pr_poll_task = None;
                                return true;
                            }
                            this.apply_pr_fetch_result(entity_id, result, cx);
                            false
                        })
                        .unwrap_or(true);

                    if should_stop {
                        break;
                    }
                }

                cx.background_executor()
                    .timer(Duration::from_secs(60))
                    .await;

                if this.update(cx, |_, _| {}).is_err() {
                    break;
                }
            }
        }));
    }

    /// Snapshot the inputs `fetch_pr_list` needs so the background fetch never
    /// touches app state.
    fn pr_fetch_context(&self, entity_id: EntityId, cx: &App) -> PrFetchContext {
        let task_ids = self
            .arenas
            .iter()
            .position(|arena| arena.entity_id() == entity_id)
            .map(|index| self.tasks_containing_arena(index, cx))
            .unwrap_or_default();
        let mut context = self.pr_fetch_context_for_tasks(&task_ids);
        // Only polling reuses them: the overview's refresh button is how a
        // merged PR is fetched again.
        context.merged_prs = context
            .task_pr_refs
            .iter()
            .filter_map(|reference| self.pr_ref_cache.get(&reference.key()))
            .filter(|pr| pr.status == PrStatus::Merged)
            .cloned()
            .collect();
        context
    }

    /// Same as `pr_fetch_context`, but for an explicit set of task ids rather
    /// than the tasks containing one arena. Used by `task_info`, which must
    /// aggregate over every task that shares a worktree (§3.6): fetching with
    /// only one such task's inputs would drop another task's manually linked
    /// PRs from the shared `pr_cache` / `pr_info` entry.
    fn pr_fetch_context_for_tasks(&self, task_ids: &[Uuid]) -> PrFetchContext {
        let tasks: Vec<&board::BoardTask> = task_ids
            .iter()
            .filter_map(|task_id| self.board.tasks.iter().find(|task| task.id == *task_id))
            .collect();
        let (task_issue_keys, task_pr_refs) = task_fetch_inputs(&tasks, self.backlog.is_some());
        PrFetchContext {
            gh_available: self.gh_available,
            backlog: self.backlog.clone(),
            task_issue_keys,
            task_pr_refs,
            known_issue_ids: self.backlog_issue_ids.clone(),
            failed_issue_keys: self.failed_backlog_issue_keys.clone(),
            github_viewer: self.github_viewer.clone(),
            backlog_viewer_ids: self.backlog_viewer_ids.clone(),
            merged_prs: Vec::new(),
        }
    }

    fn fetch_pr_for_arena(&mut self, entity_id: EntityId, cx: &mut Context<Self>) {
        let working_dir = self
            .arenas
            .iter()
            .find(|a| a.entity_id() == entity_id)
            .and_then(|a| a.read(cx).working_directory.clone());
        let Some(working_dir) = working_dir else {
            return;
        };
        let context = self.pr_fetch_context(entity_id, cx);

        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { fetch_pr_list(&working_dir, context).await })
                .await;
            this.update(cx, |this, cx| {
                this.apply_pr_fetch_result(entity_id, result, cx);
            })
            .ok();
        })
        .detach();
    }

    fn apply_pr_fetch_result(
        &mut self,
        entity_id: EntityId,
        result: anyhow::Result<PrFetchOutcome>,
        cx: &mut Context<Self>,
    ) {
        if self.apply_pr_fetch_result_without_persist(entity_id, result, cx) {
            self.persist_pr_cache(cx);
        }
    }

    /// Applies a PR fetch result to `pr_info` (and its CI-chain / pr-session
    /// side effects) and mirrors it into `pr_cache`, without writing
    /// `pr_cache` to disk. Returns whether `pr_cache` changed, so callers that
    /// batch several fetches (`task_info --update`) can call `persist_pr_cache`
    /// once at the end instead of once per worktree. Canonicalizes the
    /// arena's `working_directory` on the caller's thread (fine for PR
    /// polling and `fetch_pr_for_arena`, which already run on the
    /// foreground); `task_info --update`'s apply stage must not do that (its
    /// `this.update` closure runs on the foreground) and calls
    /// `_at` directly with a path already canonicalized in the background.
    fn apply_pr_fetch_result_without_persist(
        &mut self,
        entity_id: EntityId,
        result: anyhow::Result<PrFetchOutcome>,
        cx: &mut Context<Self>,
    ) -> bool {
        let canonical_path = self
            .arenas
            .iter()
            .find(|a| a.entity_id() == entity_id)
            .and_then(|a| a.read(cx).working_directory.clone())
            .map(|working_dir| {
                std::fs::canonicalize(&working_dir)
                    .unwrap_or(working_dir)
                    .to_string_lossy()
                    .to_string()
            });
        self.apply_pr_fetch_result_without_persist_at(entity_id, canonical_path.as_deref(), result, cx)
    }

    /// Same as `apply_pr_fetch_result_without_persist`, but takes the
    /// worktree's canonical path (the `pr_cache` / pr.json key) as an
    /// argument instead of recomputing it via `canonicalize` on the caller's
    /// thread. `task_info --update` resolves the canonical path in its
    /// background fetch step and passes it here, so its `this.update` apply
    /// stage never touches the filesystem.
    fn apply_pr_fetch_result_without_persist_at(
        &mut self,
        entity_id: EntityId,
        canonical_path: Option<&str>,
        result: anyhow::Result<PrFetchOutcome>,
        cx: &mut Context<Self>,
    ) -> bool {
        self.pr_last_checked.insert(entity_id, Instant::now());
        match result {
            Ok(mut outcome) => {
                let task_ids = self
                    .arenas
                    .iter()
                    .position(|arena| arena.entity_id() == entity_id)
                    .map(|index| tasks_sharing_arena(&self.board_cache.task_worktrees, index))
                    .unwrap_or_default();
                self.absorb_pr_fetch_outcome(&task_ids, &mut outcome, cx);
                if outcome.prs.is_empty() {
                    self.pr_info.remove(&entity_id);
                } else {
                    let existing: HashSet<u32> = self
                        .pr_info
                        .get(&entity_id)
                        .map(|prs| prs.iter().map(|pr| pr.number).collect())
                        .unwrap_or_default();
                    // Chain a CI fetch for PRs that just appeared so their status
                    // shows up immediately instead of on the next CI polling cycle.
                    // Backlog has no CI API, so only GitHub PRs are chained.
                    let new_numbers: Vec<u32> = outcome
                        .prs
                        .iter()
                        .filter(|pr| pr.provider == PrProvider::GitHub)
                        .map(|pr| pr.number)
                        .filter(|number| !existing.contains(number))
                        .collect();
                    self.pr_info.insert(entity_id, outcome.prs);
                    if !self.ci_polling_timed_out {
                        for number in new_numbers {
                            self.fetch_ci_for_arena(entity_id, number, cx);
                        }
                    }
                    // `canonical_path` is `None` only when no arena/working
                    // directory could be found for `entity_id`, in which case
                    // `save_pr_session_mapping`'s own lookup would also fail.
                    if self.pr_dirty.contains(&entity_id) {
                        if let Some(path) = canonical_path {
                            self.save_pr_session_mapping_at(
                                entity_id,
                                path,
                                outcome.branch.as_deref(),
                                cx,
                            );
                        }
                    }
                }
            }
            Err(_) => {
                self.pr_info.remove(&entity_id);
            }
        }

        // Snapshot the fetch result to disk so `agentium task info` can show
        // arena PRs without an app instance running. Keyed the same way as
        // `save_pr_session_mapping` so both agree on one arena's identity.
        let changed = match canonical_path {
            Some(path) => {
                let new_entry = self.pr_info.get(&entity_id).cloned();
                self.update_pr_cache(path.to_string(), new_entry)
            }
            None => false,
        };

        cx.notify();
        changed
    }

    /// Takes in what a PR fetch learned besides the worktree's PR list: the
    /// Backlog id caches, viewer identities, the viewer's own PRs found from
    /// the branch, which are recorded on `task_ids` (see
    /// `recording_targets`), and the latest values of the tasks' PRs.
    fn absorb_pr_fetch_outcome(
        &mut self,
        task_ids: &[Uuid],
        outcome: &mut PrFetchOutcome,
        cx: &mut Context<Self>,
    ) {
        self.backlog_issue_ids
            .extend(outcome.resolved_backlog_ids.drain(..));
        self.failed_backlog_issue_keys
            .extend(outcome.failed_backlog_keys.drain(..));
        if let Some(login) = outcome.github_viewer.take() {
            self.github_viewer = Some(login);
        }
        if let Some((web_host, id)) = outcome.backlog_viewer.take() {
            self.backlog_viewer_ids.insert(web_host, id);
        }
        // `board_changed` is not used: it canonicalizes paths, which
        // `task_info --update`'s apply stage must not do, and the board
        // cache does not depend on `prs`.
        if self.record_own_branch_prs(task_ids, outcome) {
            self.persist_board(cx);
        }
        if self.update_pr_ref_cache(&outcome.prs) {
            self.persist_pr_ref_cache(cx);
        }
    }

    fn record_own_branch_prs(&mut self, task_ids: &[Uuid], outcome: &PrFetchOutcome) -> bool {
        let candidates: Vec<(Uuid, Vec<String>)> = task_ids
            .iter()
            .filter_map(|task_id| {
                let task = self
                    .board
                    .active_tasks()
                    .find(|task| task.id == *task_id)?;
                let issue_keys = task
                    .issues
                    .iter()
                    .filter_map(|issue| match &issue.reference {
                        board::IssueRef::Backlog { issue_key } => Some(issue_key.clone()),
                        board::IssueRef::GitHub { .. } => None,
                    })
                    .collect();
                Some((task.id, issue_keys))
            })
            .collect();
        let mut changed = false;
        for pr in outcome
            .prs
            .iter()
            .filter(|pr| outcome.own_branch_prs.contains(&pr.number))
        {
            let Some(reference) = &pr.reference else {
                continue;
            };
            for task_id in recording_targets(&candidates, outcome.branch.as_deref(), &pr.title) {
                if let Ok(task) = self.board.task_mut(task_id)
                    && !task.prs.iter().any(|linked| linked.key() == reference.key())
                {
                    task.prs.push(reference.clone());
                    changed = true;
                }
            }
        }
        changed
    }

    /// Stores `prs` that some task links and drops entries no task links
    /// anymore. Returns whether anything changed.
    fn update_pr_ref_cache(&mut self, prs: &[PrInfo]) -> bool {
        let linked: HashSet<String> = self
            .board
            .tasks
            .iter()
            .flat_map(|task| &task.prs)
            .map(|reference| reference.key())
            .collect();
        let mut changed = false;
        for pr in prs {
            let Some(key) = pr.reference.as_ref().map(|reference| reference.key()) else {
                continue;
            };
            if linked.contains(&key) && self.pr_ref_cache.get(&key) != Some(pr) {
                self.pr_ref_cache.insert(key, pr.clone());
                changed = true;
            }
        }
        let cached = self.pr_ref_cache.len();
        self.pr_ref_cache.retain(|key, _| linked.contains(key));
        changed || self.pr_ref_cache.len() != cached
    }

    /// Same chaining as `persist_pr_cache`.
    fn persist_pr_ref_cache(&mut self, cx: &mut Context<Self>) {
        let previous = self._pr_ref_cache_write_task.take();
        let snapshot = self.pr_ref_cache.clone();
        self._pr_ref_cache_write_task = Some(cx.background_spawn(async move {
            if let Some(previous) = previous {
                previous.await;
            }
            write_pr_ref_cache(&snapshot).log_err();
        }));
    }

    /// Inserts or removes `pr_cache`'s entry for `path`, without touching
    /// disk. Returns whether the entry actually changed, so callers can skip
    /// a redundant `persist_pr_cache`.
    fn update_pr_cache(&mut self, path: String, prs: Option<Vec<PrInfo>>) -> bool {
        let old_entry = match &prs {
            Some(prs) => self.pr_cache.insert(path, prs.clone()),
            None => self.pr_cache.remove(&path),
        };
        old_entry != prs
    }

    /// Writes `pr_cache` to disk in the background, chained after any prior
    /// pending write rather than replacing it, so two writes can never race
    /// on the same `pr_cache.json.tmp` (dropping the earlier `Task` would not
    /// have stopped it — it was already polling on a background thread).
    fn persist_pr_cache(&mut self, cx: &mut Context<Self>) {
        let previous = self._pr_cache_write_task.take();
        let snapshot = self.pr_cache.clone();
        self._pr_cache_write_task = Some(cx.background_spawn(async move {
            if let Some(previous) = previous {
                previous.await;
            }
            write_pr_cache(&snapshot).log_err();
        }));
    }

    /// Applies a PR fetch result for a worktree with no live arena (a
    /// `Closed` row in `task_info --update`, or a `Live` one whose arena
    /// closed while the fetch was in flight): absorbs the Backlog id caches
    /// and mirrors into `pr_cache` by `path`, but never touches `pr_info`
    /// (there is no `EntityId` to key it by). Does not persist to disk; the
    /// caller batches every worktree of one `task_info --update` and persists
    /// once at the end.
    fn apply_detached_pr_fetch(
        &mut self,
        path: String,
        task_ids: &[Uuid],
        mut outcome: PrFetchOutcome,
        cx: &mut Context<Self>,
    ) -> bool {
        self.absorb_pr_fetch_outcome(task_ids, &mut outcome, cx);
        let changed = self.update_pr_cache(path, (!outcome.prs.is_empty()).then_some(outcome.prs));
        cx.notify();
        changed
    }

    fn start_ci_polling(&mut self, cx: &mut Context<Self>) {
        self._ci_poll_task = Some(cx.spawn(async move |this, cx| {
            loop {
                let targets = this
                    .update(cx, |this, cx| {
                        let mut targets = Vec::new();
                        for arena in &this.arenas {
                            let entity_id = arena.entity_id();
                            let Some(prs) = this.pr_info.get(&entity_id) else {
                                continue;
                            };
                            let interval = this.compute_ci_poll_interval(entity_id, cx);
                            for pr in prs {
                                // Backlog has no CI API.
                                if pr.provider != PrProvider::GitHub
                                    || matches!(pr.status, PrStatus::Merged)
                                {
                                    continue;
                                }
                                let pr_number = pr.number;

                                let last =
                                    this.ci_last_checked.get(&(entity_id, pr_number)).copied();
                                let due = last.map_or(true, |t| t.elapsed() >= interval);

                                if due {
                                    if let Some(working_dir) =
                                        arena.read(cx).working_directory.clone()
                                    {
                                        let token = this
                                            .ci_fetch_generations
                                            .start((entity_id, pr_number));
                                        targets.push((entity_id, working_dir, pr_number, token));
                                    }
                                }
                            }
                        }
                        targets
                    })
                    .unwrap_or_default();

                let mut should_stop = false;
                for (entity_id, working_dir, pr_number, token) in targets {
                    // A direct fetch, an arena close or a branch switch since
                    // this batch was queued supersedes the queued request.
                    let superseded = this
                        .read_with(cx, |this, _| {
                            !this
                                .ci_fetch_generations
                                .is_current((entity_id, pr_number), token)
                        })
                        .unwrap_or(true);
                    if superseded {
                        continue;
                    }
                    let start = Instant::now();
                    let result = cx
                        .background_executor()
                        .spawn({
                            let working_dir = working_dir.clone();
                            async move {
                                fetch_ci_status(Some(&working_dir), pr_number, None).await
                            }
                        })
                        .await;
                    let elapsed = start.elapsed();

                    should_stop = this
                        .update(cx, |this, cx| {
                            if elapsed > Duration::from_secs(5) {
                                this.ci_polling_timed_out = true;
                                this._ci_poll_task = None;
                                return true;
                            }
                            this.set_ci_status(
                                entity_id,
                                working_dir,
                                pr_number,
                                token,
                                result.ok().flatten(),
                                cx,
                            );
                            false
                        })
                        .unwrap_or(true);

                    if should_stop {
                        break;
                    }
                }

                if should_stop {
                    break;
                }

                let sleep_duration = this
                    .update(cx, |this, cx| {
                        let mut min_remaining = Duration::from_secs(60);
                        for arena in &this.arenas {
                            let entity_id = arena.entity_id();
                            let Some(prs) = this.pr_info.get(&entity_id) else {
                                continue;
                            };
                            let interval = this.compute_ci_poll_interval(entity_id, cx);
                            for pr in prs {
                                // Backlog has no CI API.
                                if pr.provider != PrProvider::GitHub
                                    || matches!(pr.status, PrStatus::Merged)
                                {
                                    continue;
                                }
                                let elapsed = this
                                    .ci_last_checked
                                    .get(&(entity_id, pr.number))
                                    .map_or(Duration::ZERO, |t| t.elapsed());
                                let remaining = interval.saturating_sub(elapsed);
                                min_remaining = min_remaining.min(remaining);
                            }
                        }
                        min_remaining.max(Duration::from_secs(10))
                    })
                    .unwrap_or(Duration::from_secs(60));

                cx.background_executor().timer(sleep_duration).await;

                if this.update(cx, |_, _| {}).is_err() {
                    break;
                }
            }
        }));
    }

    fn fetch_ci_for_arena(
        &mut self,
        entity_id: EntityId,
        pr_number: u32,
        cx: &mut Context<Self>,
    ) {
        let working_dir = self
            .arenas
            .iter()
            .find(|a| a.entity_id() == entity_id)
            .and_then(|a| a.read(cx).working_directory.clone());
        let Some(working_dir) = working_dir else {
            return;
        };
        let token = self.ci_fetch_generations.start((entity_id, pr_number));

        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn({
                    let working_dir = working_dir.clone();
                    async move { fetch_ci_status(Some(&working_dir), pr_number, None).await }
                })
                .await;
            this.update(cx, |this, cx| {
                this.set_ci_status(
                    entity_id,
                    working_dir,
                    pr_number,
                    token,
                    result.ok().flatten(),
                    cx,
                );
            })
            .ok();
        })
        .detach();
    }

    fn compute_ci_poll_interval(&self, entity_id: EntityId, cx: &App) -> Duration {
        let timestamp = self
            .arenas
            .iter()
            .find(|a| a.entity_id() == entity_id)
            .and_then(|arena| {
                let working_dir = arena.read(cx).working_directory.as_ref()?;
                let git_store = self.project.read(cx).git_store().read(cx);
                git_store
                    .repositories()
                    .values()
                    .filter_map(|repo| {
                        let repo = repo.read(cx);
                        if working_dir.starts_with(repo.work_directory_abs_path.as_ref()) {
                            repo.head_commit.as_ref().map(|c| {
                                (repo.work_directory_abs_path.clone(), c.commit_timestamp)
                            })
                        } else {
                            None
                        }
                    })
                    .max_by_key(|(path, _)| path.clone())
                    .map(|(_, ts)| ts)
            });

        let Some(timestamp) = timestamp else {
            return Duration::from_secs(60);
        };

        let now = chrono::Utc::now().timestamp();
        let age_secs = now - timestamp;
        if age_secs <= 3600 {
            Duration::from_secs(60)
        } else if age_secs <= 86400 {
            Duration::from_secs(180)
        } else {
            Duration::from_secs(300)
        }
    }

    fn resolve_arena_name(
        &self,
        working_directory: Option<&std::path::Path>,
        fallback_id: usize,
        cx: &App,
    ) -> String {
        let effective_path = working_directory
            .map(std::path::Path::to_path_buf)
            .or_else(|| {
                self.project
                    .read(cx)
                    .worktrees(cx)
                    .next()
                    .map(|wt| wt.read(cx).abs_path().to_path_buf())
            });

        let Some(effective_path) = effective_path else {
            return format!("Arena {}", fallback_id + 1);
        };

        let git_store = self.project.read(cx).git_store().read(cx);
        let matching_repo = git_store.repositories().values().find(|repo| {
            let repo_path = &repo.read(cx).work_directory_abs_path;
            effective_path.starts_with(repo_path.as_ref())
        });

        if let Some(repo) = matching_repo {
            let repo = repo.read(cx);

            if let Some(name) = repo.remote_origin_url.as_deref().and_then(repo_name_from_url) {
                return name.to_string();
            }
        }

        let worktree_name = self.project.read(cx).worktrees(cx).find_map(|wt| {
            let wt = wt.read(cx);
            let wt_path = wt.abs_path();
            if effective_path.starts_with(wt_path.as_ref())
            {
                let name = wt.root_name_str();
                if !name.is_empty() {
                    return Some(name.to_string());
                }
            }
            None
        });

        if let Some(name) = worktree_name {
            return name;
        }

        if let Some(repo) = matching_repo {
            let repo_path = &repo.read(cx).work_directory_abs_path;
            if let Some(name) = repo_path.file_name() {
                return name.to_string_lossy().to_string();
            }
        }

        if let Some(name) = effective_path.file_name() {
            let name = name.to_string_lossy();
            if !name.is_empty() {
                return name.to_string();
            }
        }

        format!("Arena {}", fallback_id + 1)
    }

    fn deploy_arena_context_menu(
        &mut self,
        arena_entity: Entity<Arena>,
        project_url: Option<String>,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let this = cx.entity();
        self.badge_menu.take();
        let arena_index = self
            .arenas
            .iter()
            .position(|arena| arena.entity_id() == arena_entity.entity_id());
        let arena_path =
            arena_index.and_then(|index| self.arena_canonical_path(index, cx));
        let assigned_tasks =
            arena_index.map_or(Vec::new(), |index| self.tasks_containing_arena(index, cx));
        let task_choices: Vec<(Uuid, String)> = self
            .board
            .active_tasks()
            .filter(|task| !assigned_tasks.contains(&task.id))
            .map(|task| (task.id, task.title.clone()))
            .collect();
        let arena_for_rename = arena_entity.clone();
        let arena_for_close = arena_entity;
        let context_menu = ContextMenu::build(window, cx, |menu, window, _| {
            let menu = menu.entry(
                "Rename…",
                None,
                window.handler_for(&this, move |this, window, cx| {
                    this.start_rename_arena(arena_for_rename.clone(), window, cx);
                }),
            );
            let menu = if let (Some(arena_index), Some(arena_path)) = (arena_index, arena_path) {
                let submenu_this = this.clone();
                let menu = menu.submenu("Assign to Task…", move |mut submenu, window, _cx| {
                    for (task_id, title) in &task_choices {
                        let task_id = *task_id;
                        submenu = submenu.entry(
                            title.clone(),
                            None,
                            window.handler_for(&submenu_this, move |this, _window, cx| {
                                this.assign_arena_to_task(arena_index, task_id, cx);
                            }),
                        );
                    }
                    if !task_choices.is_empty() {
                        submenu = submenu.separator();
                    }
                    let arena_path = arena_path.clone();
                    submenu.entry(
                        "New Task with Arena",
                        None,
                        window.handler_for(&submenu_this, move |this, window, cx| {
                            this.create_task(Some(arena_path.clone()), window, cx);
                        }),
                    )
                });
                if assigned_tasks.is_empty() {
                    menu
                } else {
                    menu.entry(
                        "Remove from Task",
                        None,
                        window.handler_for(&this, move |this, _window, cx| {
                            this.remove_arena_from_tasks(arena_index, cx);
                        }),
                    )
                }
            } else {
                menu
            };
            let menu = if let Some(url) = project_url {
                menu.entry(
                    "Open GitHub Repository",
                    None,
                    window.handler_for(&this, move |_this, _window, cx| {
                        cx.open_url(&url);
                    }),
                )
            } else {
                menu
            };
            menu.separator().entry(
                "Close",
                None,
                window.handler_for(&this, move |this, window, cx| {
                    this.remove_arena(&arena_for_close, window, cx);
                }),
            )
        });
        window.focus(&context_menu.focus_handle(cx), cx);
        let subscription = cx.subscribe_in(&context_menu, window, |this, _, _: &DismissEvent, _, cx| {
            this.context_menu.take();
            cx.notify();
        });
        self.context_menu = Some((context_menu, position, subscription));
        cx.notify();
    }

    fn start_rename_arena(
        &mut self,
        workspace: Entity<Arena>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.finish_rename_task(false, cx);
        self.finish_add_issue(false, cx);
        let name = workspace.read(cx).name.clone();
        self.renaming_arena = Some(workspace);
        self.rename_editor.update(cx, |editor, cx| {
            editor.set_text(name, window, cx);
            editor.select_all(&Default::default(), window, cx);
        });
        window.focus(&self.rename_editor.focus_handle(cx), cx);
        cx.notify();
    }

    fn finish_rename_arena(&mut self, accept: bool, cx: &mut Context<Self>) {
        let Some(workspace) = self.renaming_arena.take() else { return };
        if accept {
            let new_name = self.rename_editor.read(cx).text(cx);
            if !new_name.trim().is_empty() {
                workspace.update(cx, |ws, _| ws.name = new_name);
            }
        }
        cx.notify();
    }

    fn remove_arena(
        &mut self,
        workspace: &Entity<Arena>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.arenas.iter().position(|ws| ws == workspace) else { return };
        if let Some(directory) = workspace.read(cx).working_directory.clone() {
            if let Some(store) = &mut self.saved_sessions {
                store.remove(&directory);
            }
            self.codex_tabs
                .update(cx, |store, cx| store.replace(directory, Vec::new(), cx));
        }
        let mut stopped = Vec::new();
        for pane in workspace.read(cx).center.panes() {
            for item in pane.read(cx).items() {
                let state = self
                    .session_state
                    .native_codex
                    .borrow()
                    .get(&item.item_id())
                    .map(|tab| tab.state());
                if let Some(state) = state
                    && let Some(thread_id) = state.thread_id
                {
                    stopped.push((thread_id, state.persisted));
                }
            }
        }
        for (thread_id, persisted) in stopped {
            self.stop_codex_session(thread_id, persisted, cx);
        }
        let entity_id = workspace.entity_id();
        self._arena_subscriptions.remove(&entity_id);
        self.pr_info.remove(&entity_id);
        self.pr_last_checked.remove(&entity_id);
        self.ci_status.retain(|(id, _), _| *id != entity_id);
        self.ci_last_checked.retain(|(id, _), _| *id != entity_id);
        self.ci_fetch_generations.forget_arena(entity_id);
        self.pr_dirty.remove(&entity_id);
        self.last_branch_names.remove(&entity_id);
        self.last_active_arena.retain(|_, remembered| *remembered != entity_id);
        self.arenas.remove(index);
        self.rebuild_board_cache(cx);

        if self.arenas.is_empty() {
            self.active_arena_index = None;
        } else if let Some(active) = self.active_arena_index {
            if active == index {
                // The neighbouring index may hold another task's arena.
                self.active_arena_index = match self.selected_task {
                    Some(task_id) => self.arena_to_open_for_task(task_id),
                    None => Some(active.min(self.arenas.len() - 1)),
                };
            } else if active > index {
                self.active_arena_index = Some(active - 1);
            }
        }

        if self.renaming_arena.as_ref() == Some(workspace) {
            self.renaming_arena = None;
        }

        self.reconcile_selection(cx);

        if let Some(ws) = self.active_arena().cloned() {
            ws.update(cx, |arena, cx| {
                arena.activate_context(cx);
            });
            let focus = ws.focus_handle(cx);
            focus.focus(window, cx);
        } else {
            self.focus_handle.focus(window, cx);
        }
        cx.notify();
    }

    fn sync_session_derived_state(&self) {
        let mut ready_pids = HashSet::new();
        let mut running_pids = HashSet::new();
        let mut permission_pids = HashSet::new();
        for session in self.claude_sessions.values() {
            match session.effective_state() {
                ClaudeSessionState::Completed => {
                    ready_pids.extend(session.ancestor_pids.iter().copied());
                }
                ClaudeSessionState::Running => {
                    running_pids.extend(session.ancestor_pids.iter().copied());
                }
                ClaudeSessionState::WaitingPermission => {
                    permission_pids.extend(session.ancestor_pids.iter().copied());
                }
                ClaudeSessionState::Idle => {}
            }
        }
        for (&pid, &state) in &self.title_driven_states {
            match state {
                ClaudeSessionState::Completed => {
                    ready_pids.insert(pid);
                }
                ClaudeSessionState::Running => {
                    running_pids.insert(pid);
                }
                ClaudeSessionState::WaitingPermission => {
                    permission_pids.insert(pid);
                }
                ClaudeSessionState::Idle => {}
            }
        }
        *self.session_state.ready_shell_pids.borrow_mut() = ready_pids;
        *self.session_state.running_shell_pids.borrow_mut() = running_pids;
        *self.session_state.permission_shell_pids.borrow_mut() = permission_pids;

        // Includes all sessions (not just ready ones) so that Fork Session
        // is available while Claude is still running.
        let mut pid_map = self.session_state.pid_to_session_id.borrow_mut();
        pid_map.clear();
        for (session_id, session) in &self.claude_sessions {
            for &pid in &session.ancestor_pids {
                pid_map.insert(pid, session_id.clone());
            }
        }
    }

    pub fn register_claude_session(
        &mut self,
        session_id: String,
        ancestor_pids: Vec<u32>,
        cx: &mut Context<Self>,
    ) {
        // Use or_insert to avoid overwriting a session that was already
        // created by a UserPromptSubmit arriving before this SessionStart
        // (the two hooks run as separate IPC processes with no ordering guarantee).
        let session = self
            .claude_sessions
            .entry(session_id.clone())
            .or_insert_with(|| ClaudeSession {
                ancestor_pids: Vec::new(),
                state: ClaudeSessionState::Idle,
                title_busy: false,
                user_prompt: String::new(),
                status_message: String::new(),
                result_title: None,
            });
        session.ancestor_pids = ancestor_pids;
        self.sync_session_derived_state();
        self.note_coordinator_session_started(&session_id, cx);
        cx.notify();
    }

    pub fn mark_claude_session_ready(
        &mut self,
        session_id: &str,
        ancestor_pids: Vec<u32>,
        title: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.drop_inbox_permissions(session_id);
        let result_title = title.clone();
        let status_message = title.unwrap_or_else(|| "Ready".to_string());
        if let Some(session) = self.claude_sessions.get_mut(session_id) {
            session.state = ClaudeSessionState::Completed;
            session.ancestor_pids = ancestor_pids;
            session.status_message = status_message;
            session.result_title = result_title;
        } else {
            self.claude_sessions.insert(
                session_id.to_string(),
                ClaudeSession {
                    ancestor_pids,
                    state: ClaudeSessionState::Completed,
                    title_busy: false,
                    user_prompt: String::new(),
                    status_message,
                    result_title,
                },
            );
        }
        let pids: Vec<u32> = self.claude_sessions.get(session_id)
            .map(|s| s.ancestor_pids.clone())
            .unwrap_or_default();
        self.sync_session_derived_state();
        self.notify_all_panes(cx);

        if self.gh_available || self.backlog.is_some() {
            if let Some(entity_id) = self.find_arena_entity_id_for_pids(&pids, cx) {
                self.fetch_pr_for_arena(entity_id, cx);
            }
        }

        self.sync_inbox_completions(cx);
        cx.notify();
    }

    pub fn handle_claude_notification(
        &mut self,
        session_id: &str,
        ancestor_pids: Vec<u32>,
        title: String,
        cx: &mut Context<Self>,
    ) {
        if let Some(session) = self.claude_sessions.get_mut(session_id) {
            session.ancestor_pids = ancestor_pids;
            session.status_message = title;
            // Don't overwrite Running → Completed for notifications;
            // only upgrade Idle → Completed so the blue badge appears.
            if session.state == ClaudeSessionState::Idle {
                session.state = ClaudeSessionState::Completed;
            }
        } else {
            self.claude_sessions.insert(
                session_id.to_string(),
                ClaudeSession {
                    ancestor_pids,
                    state: ClaudeSessionState::Completed,
                    title_busy: false,
                    user_prompt: String::new(),
                    status_message: title,
                    result_title: None,
                },
            );
        }
        self.sync_session_derived_state();
        self.notify_all_panes(cx);
        self.sync_inbox_completions(cx);
        cx.notify();
    }

    pub fn set_claude_session_prompt(
        &mut self,
        session_id: &str,
        ancestor_pids: Vec<u32>,
        prompt: String,
        cx: &mut Context<Self>,
    ) {
        self.invalidate_coordinator_claude_turn(session_id, cx);
        self.drop_inbox_permissions(session_id);
        if let Some(session) = self.claude_sessions.get_mut(session_id) {
            session.user_prompt = prompt;
            session.ancestor_pids = ancestor_pids;
            session.state = ClaudeSessionState::Running;
            session.status_message.clear();
            session.result_title = None;
        } else {
            self.claude_sessions.insert(
                session_id.to_string(),
                ClaudeSession {
                    ancestor_pids,
                    state: ClaudeSessionState::Running,
                    title_busy: false,
                    user_prompt: prompt,
                    status_message: String::new(),
                    result_title: None,
                },
            );
        }
        self.sync_session_derived_state();
        self.notify_all_panes(cx);
        cx.notify();

        let pids: Vec<u32> = self
            .claude_sessions
            .get(session_id)
            .map(|s| s.ancestor_pids.clone())
            .unwrap_or_default();
        if let Some(entity_id) = self.find_arena_entity_id_for_pids(&pids, cx) {
            self.pr_dirty.insert(entity_id);
            if self.pr_info.contains_key(&entity_id) {
                self.save_pr_session_mapping(entity_id, cx);
            }
        }
    }

    /// Registers a PermissionRequest hook waiting on the CLI socket. The
    /// returned task resolves to the hook's reply: a `decision` once the user
    /// answers in the Inbox, or none if the request is dropped.
    pub fn inbox_permission_request(
        &mut self,
        session_id: &str,
        peer_ancestor_pids: &[u32],
        tool_name: &str,
        tool_input: &serde_json::Value,
        suggestions: serde_json::Value,
        cx: &mut Context<Self>,
    ) -> Task<serde_json::Value> {
        // The session's Claude process must be an ancestor of the hook, so a
        // process elsewhere cannot attach a fake prompt to a real session.
        if let Some(session) = self.claude_sessions.get(session_id)
            && !session
                .ancestor_pids
                .first()
                .is_some_and(|claude_pid| peer_ancestor_pids.contains(claude_pid))
        {
            return Task::ready(serde_json::json!({
                "ok": false,
                "error": "the requester is not the session's Claude process",
            }));
        }
        // The hook's datagram and this request race on separate sockets; set
        // the state here too so the request is never pruned as stale.
        self.handle_claude_permission_request(session_id, peer_ancestor_pids.to_vec(), cx);
        let (reply, receiver) = futures::channel::oneshot::channel();
        let id = self.next_inbox_question_id;
        self.next_inbox_question_id += 1;
        self.inbox_permissions.push(InboxPermission {
            id,
            session_id: session_id.to_string(),
            tool_name: tool_name.to_string(),
            summary: permission_summary(tool_input),
            suggestions,
            reply,
        });
        cx.notify();
        cx.background_spawn(async move {
            receiver
                .await
                .unwrap_or_else(|_| serde_json::json!({ "ok": true }))
        })
    }

    /// Ends the hook's wait without a decision. Called once the session has
    /// moved on, which means the user answered in the terminal.
    fn drop_inbox_permissions(&mut self, session_id: &str) {
        self.inbox_permissions
            .retain(|permission| permission.session_id != session_id);
    }

    /// Drops requests whose session left WaitingPermission through a path
    /// with no hook (e.g. the caffeinate monitor after Ctrl-C).
    fn drop_stale_inbox_permissions(&mut self) {
        let sessions = &self.claude_sessions;
        self.inbox_permissions.retain(|permission| {
            sessions
                .get(&permission.session_id)
                .is_some_and(|session| session.state == ClaudeSessionState::WaitingPermission)
        });
    }

    fn answer_inbox_permission(
        &mut self,
        permission_id: u64,
        answer: InboxPermissionAnswer,
        cx: &mut Context<Self>,
    ) {
        let Some(position) = self
            .inbox_permissions
            .iter()
            .position(|permission| permission.id == permission_id)
        else {
            return;
        };
        let permission = self.inbox_permissions.remove(position);
        let decision = match answer {
            InboxPermissionAnswer::Allow => serde_json::json!({ "behavior": "allow" }),
            InboxPermissionAnswer::AlwaysAllow => serde_json::json!({
                "behavior": "allow",
                "updatedPermissions": permission.suggestions,
            }),
            InboxPermissionAnswer::Deny => serde_json::json!({
                "behavior": "deny",
                "message": "Denied from the Agentium Inbox",
            }),
        };
        if permission
            .reply
            .send(serde_json::json!({ "ok": true, "decision": decision }))
            .is_err()
        {
            log::warn!(
                "permission request {permission_id} for {} was already gone",
                permission.tool_name
            );
        }
        cx.notify();
    }

    pub fn handle_claude_permission_request(
        &mut self,
        session_id: &str,
        ancestor_pids: Vec<u32>,
        cx: &mut Context<Self>,
    ) {
        if let Some(session) = self.claude_sessions.get_mut(session_id) {
            if session.state == ClaudeSessionState::Running
                || session.state == ClaudeSessionState::Idle
            {
                session.ancestor_pids = ancestor_pids;
                session.state = ClaudeSessionState::WaitingPermission;
            }
        } else {
            self.claude_sessions.insert(
                session_id.to_string(),
                ClaudeSession {
                    ancestor_pids,
                    state: ClaudeSessionState::WaitingPermission,
                    title_busy: false,
                    user_prompt: String::new(),
                    status_message: String::new(),
                    result_title: None,
                },
            );
        }
        self.sync_session_derived_state();
        self.notify_all_panes(cx);
        cx.notify();
    }

    pub fn handle_claude_post_tool_use(
        &mut self,
        session_id: &str,
        ancestor_pids: Vec<u32>,
        cx: &mut Context<Self>,
    ) {
        self.drop_inbox_permissions(session_id);
        if let Some(session) = self.claude_sessions.get_mut(session_id) {
            if session.state == ClaudeSessionState::WaitingPermission {
                session.ancestor_pids = ancestor_pids;
                session.state = ClaudeSessionState::Running;
                self.sync_session_derived_state();
                self.notify_all_panes(cx);
                cx.notify();
            }
        }
    }

    pub fn handle_claude_session_end(&mut self, session_id: &str, cx: &mut Context<Self>) {
        self.drop_inbox_permissions(session_id);
        self.release_todos_of(
            &InboxAsker::ClaudeSession {
                session_id: session_id.to_string(),
            },
            cx,
        );
        if self.claude_sessions.remove(session_id).is_some() {
            self.caffeinate_absent_since.remove(session_id);
            self.sync_session_derived_state();
            self.notify_all_panes(cx);
            cx.notify();
        }
    }

    /// The session's turn was cancelled or the session ended: the To do items
    /// it received with Go are no longer being worked on.
    fn release_todos_of(&mut self, asker: &InboxAsker, cx: &mut Context<Self>) {
        self.inbox_todos
            .update(cx, |todos, cx| todos.session_stopped(asker, cx));
    }

    fn stop_codex_session(&mut self, thread_id: Uuid, persisted: bool, cx: &mut Context<Self>) {
        let asker = InboxAsker::Codex { thread_id };
        self.release_todos_of(&asker, cx);
        if !persisted {
            self.inbox_todos.update(cx, |todos, cx| {
                let ids = todos
                    .items()
                    .iter()
                    .filter(|todo| todo.is_open() && todo.is_assigned_to(&asker))
                    .map(|todo| todo.id)
                    .collect::<Vec<_>>();
                for id in ids {
                    todos.unassign(id, &asker, cx).log_err();
                }
            });
        }
    }

    /// A count rather than the tab's state: the tab may be running again by
    /// the time this sees it.
    fn sync_acp_cancellations(&mut self, cx: &mut Context<Self>) {
        let mut stopped = Vec::new();
        for arena in &self.arenas {
            for pane in arena.read(cx).center.panes() {
                for view in pane.read(cx).items_of_type::<codex_acp_view::CodexAcpView>() {
                    let view = view.read(cx);
                    let Some(saved) = view.saved_tab() else {
                        continue;
                    };
                    let cancelled = view.cancelled_turns();
                    let seen = self
                        .acp_cancelled_turns
                        .insert(saved.id, cancelled)
                        .unwrap_or(0);
                    if cancelled > seen {
                        stopped.push(InboxAsker::CodexAcp { saved_id: saved.id });
                    }
                }
            }
        }
        for asker in stopped {
            self.release_todos_of(&asker, cx);
        }
    }

    pub fn handle_pane_split(
        &mut self,
        direction: SplitDirection,
        content_type: PaneContentType,
        keep_focus: bool,
        command: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(arena) = self.active_arena().cloned() else {
            return;
        };
        arena.update(cx, |arena, cx| {
            arena.split_active_pane(direction, content_type, keep_focus, command, window, cx);
        });
    }

    /// Adds a tab to the arena `selector` names. A caller outside every arena
    /// (a shell in some other terminal app) falls back to the active arena,
    /// where `tab new` always went before it learned about arenas. A tab that
    /// lands in a hidden arena must not take focus: focusing an unrendered
    /// item blurs the visible arena and swallows keystrokes. Only terminals
    /// can be added that way; the other views focus themselves (some
    /// asynchronously) and switch the git store's active repository.
    pub fn handle_tab_new(
        &mut self,
        selector: &ArenaSelector,
        content_type: PaneContentType,
        title: Option<String>,
        command: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<Task<anyhow::Result<()>>> {
        if let PaneContentType::Codex {
            resume: Some(thread_id),
        } = content_type
        {
            anyhow::ensure!(
                command.is_empty(),
                "Codex tabs do not accept a terminal command"
            );
            if let Some(task) = self.activate_session(&InboxAsker::Codex { thread_id }, window, cx)
            {
                return Ok(task);
            }
        }
        let arena = match selector {
            ArenaSelector::Path(_) => self.resolve_arena(selector, cx)?,
            ArenaSelector::Caller { .. } => self
                .resolve_arena(selector, cx)
                .ok()
                .or_else(|| self.active_arena())
                .ok_or_else(|| anyhow::anyhow!("no arena is open"))?,
        }
        .clone();
        let in_active_arena = self
            .active_arena()
            .is_some_and(|active| active.entity_id() == arena.entity_id());
        if !in_active_arena
            && !matches!(
                content_type,
                PaneContentType::Terminal | PaneContentType::Codex { .. }
            )
        {
            anyhow::bail!("only terminal tabs can be added to an arena other than the active one");
        }
        arena.update(cx, |arena, cx| {
            arena.add_tab(content_type, title, command, in_active_arena, window, cx)
        })
    }

    fn resolve_arena(
        &self,
        selector: &ArenaSelector,
        cx: &App,
    ) -> anyhow::Result<&Entity<Arena>> {
        let arena = match selector {
            ArenaSelector::Path(path) => self.arena_containing_path(path, cx),
            ArenaSelector::Caller { ancestor_pids, cwd } => self
                .find_arena_entity_id_for_pids(ancestor_pids, cx)
                .and_then(|entity_id| {
                    self.arenas
                        .iter()
                        .find(|arena| arena.entity_id() == entity_id)
                })
                .or_else(|| {
                    cwd.as_deref()
                        .and_then(|cwd| self.arena_containing_path(cwd, cx))
                }),
        };
        arena.ok_or_else(|| anyhow::anyhow!("no arena for {selector:?}"))
    }

    fn terminal_shell_pid(&self, item: &dyn workspace::ItemHandle, cx: &App) -> Option<u32> {
        let terminal_view = item.act_as::<TerminalView>(cx)?;
        let getter = terminal_view.read(cx).terminal().read(cx).pid_getter()?;
        Some(getter.fallback_pid().as_u32())
    }

    fn tab_has_pid(&self, item: &dyn workspace::ItemHandle, pid: u32, cx: &App) -> bool {
        if let Some(tab) = self
            .session_state
            .native_codex
            .borrow_mut()
            .get_mut(&item.item_id())
            && tab.server_pid() == Some(pid)
        {
            return true;
        }
        if let Some(view) = item.act_as::<codex_acp_view::CodexAcpView>(cx) {
            view.read(cx).process_id(cx) == Some(pid)
        } else {
            self.terminal_shell_pid(item, cx) == Some(pid)
        }
    }

    fn tab_info(
        &self,
        item: &dyn workspace::ItemHandle,
        arena: &Entity<Arena>,
        cx: &App,
    ) -> TabInfo {
        if let Some(tab) = item.act_as::<agent_sessions::Sleeping>(cx) {
            let session = &tab.read(cx).session;
            let thread_id = match session.asker {
                InboxAsker::Codex { thread_id } => Some(thread_id),
                _ => None,
            };
            return TabInfo {
                title: session.title.clone(),
                kind: if thread_id.is_some() {
                    "codex"
                } else {
                    "terminal"
                },
                thread_id,
                state: Some("sleeping"),
                arena: arena.read(cx).working_directory.clone(),
            };
        }
        if let Some(view) = item.act_as::<codex_acp_view::CodexAcpView>(cx) {
            return TabInfo {
                title: item.tab_content_text(0, cx).to_string(),
                kind: "codex-acp",
                thread_id: None,
                state: Some(view.read(cx).state().cli_state()),
                arena: arena.read(cx).working_directory.clone(),
            };
        }
        let is_terminal = item.act_as::<TerminalView>(cx).is_some();
        let codex = self
            .session_state
            .native_codex
            .borrow()
            .get(&item.item_id())
            .map(|tab| tab.state());
        TabInfo {
            title: item.tab_content_text(0, cx).to_string(),
            kind: if codex.is_some() {
                "codex"
            } else if is_terminal {
                "terminal"
            } else {
                "other"
            },
            thread_id: codex.and_then(|state| state.thread_id),
            state: self.item_state(item, cx),
            arena: arena.read(cx).working_directory.clone(),
        }
    }

    /// The `tab list` state of an agent tab, also for coordinators, which
    /// live in no arena.
    fn item_state(&self, item: &dyn workspace::ItemHandle, cx: &App) -> Option<&'static str> {
        if let Some(view) = item.act_as::<codex_acp_view::CodexAcpView>(cx) {
            return Some(view.read(cx).state().cli_state());
        }
        self.terminal_shell_pid(item, cx).map(|pid| {
            if self.session_state.permission_shell_pids.borrow().contains(&pid) {
                "permission"
            } else if self.session_state.running_shell_pids.borrow().contains(&pid) {
                "running"
            } else if self.session_state.ready_shell_pids.borrow().contains(&pid) {
                "ready"
            } else {
                "idle"
            }
        })
    }

    pub fn tab_self(&self, ancestor_pids: &[u32], cx: &App) -> anyhow::Result<TabInfo> {
        let (arena, _pane, item) = self.tab_for_ancestors(ancestor_pids, cx)?;
        Ok(self.tab_info(item.as_ref(), &arena, cx))
    }

    /// Who sent a CLI request. Takes the kernel-reported peer ancestry only:
    /// a request's own `ancestor_pids` is whatever the client claims.
    pub fn cli_caller(&self, peer: &PeerAncestry, cx: &App) -> CliCaller {
        if let Some((task, _)) = self.coordinator_for_ancestors(&peer.0, cx) {
            let claude_session = self.coordinators.read(cx).get(task)
                .map(|coordinator| coordinator.claude_session.clone());
            return CliCaller::Coordinator {
                task,
                claude_session,
            };
        }
        match self.tab_self(&peer.0, cx) {
            Ok(tab) => CliCaller::Tab { title: tab.title },
            Err(_) => CliCaller::Unknown,
        }
    }

    fn tab_for_ancestors(
        &self,
        ancestor_pids: &[u32],
        cx: &App,
    ) -> anyhow::Result<(Entity<Arena>, Entity<Pane>, Box<dyn workspace::ItemHandle>)> {
        for ancestor in ancestor_pids {
            let mut matches = Vec::new();
            for arena in &self.arenas {
                for pane in arena.read(cx).center.panes() {
                    for item in pane.read(cx).items() {
                        if self.tab_has_pid(item.as_ref(), *ancestor, cx) {
                            matches.push((arena.clone(), pane.clone(), item.boxed_clone()));
                        }
                    }
                }
            }
            if matches.len() > 1 {
                anyhow::bail!("caller matches multiple Agentium tabs");
            }
            if let Some(found) = matches.pop() {
                return Ok(found);
            }
        }
        anyhow::bail!("caller is not running inside an Agentium terminal or ACP tab")
    }

    pub fn tab_list(&self, selector: &ArenaSelector, cx: &App) -> anyhow::Result<Vec<TabInfo>> {
        let arena = self.resolve_arena(selector, cx)?;
        let mut tabs = Vec::new();
        for pane in arena.read(cx).center.panes() {
            for item in pane.read(cx).items() {
                tabs.push(self.tab_info(item.as_ref(), arena, cx));
            }
        }
        Ok(tabs)
    }

    fn unique_terminal_view_by_title(
        &self,
        title: &str,
        selector: &ArenaSelector,
        cx: &App,
    ) -> anyhow::Result<Entity<TerminalView>> {
        self.unique_item_by_title(title, selector, cx)?
            .act_as::<TerminalView>(cx)
            .ok_or_else(|| {
                anyhow::anyhow!("tab {title:?} is not a terminal; tab log is not supported")
            })
    }

    fn unique_item_by_title(
        &self,
        title: &str,
        selector: &ArenaSelector,
        cx: &App,
    ) -> anyhow::Result<Box<dyn workspace::ItemHandle>> {
        let arena = self.resolve_arena(selector, cx)?;
        let mut matches = Vec::new();
        for pane in arena.read(cx).center.panes() {
            for item in pane.read(cx).items() {
                if &*item.tab_content_text(0, cx) == title {
                    matches.push(item.boxed_clone());
                }
            }
        }
        let item = match matches.as_slice() {
            [item] => item,
            [] => anyhow::bail!("no tab titled {title:?}"),
            _ => anyhow::bail!("{} tabs titled {title:?}", matches.len()),
        };
        Ok(item.boxed_clone())
    }

    /// The last `lines` lines (all when 0) of the terminal tab titled `title`.
    pub fn tab_log(
        &self,
        title: &str,
        selector: &ArenaSelector,
        lines: usize,
        cx: &App,
    ) -> anyhow::Result<String> {
        let terminal_view = self.unique_terminal_view_by_title(title, selector, cx)?;
        let content = terminal_view.read(cx).terminal().read(cx).get_content();
        Ok(tail_lines(&content, lines))
    }

    pub fn handle_tab_send_message(
        &mut self,
        title: &str,
        selector: &ArenaSelector,
        submit: bool,
        steer: bool,
        from: &str,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<Task<anyhow::Result<()>>> {
        let item = self.unique_item_by_title(title, selector, cx)?;
        anyhow::ensure!(
            !(submit && steer),
            "--steer and --submit cannot be used together"
        );
        let text = with_from_line(from, text);
        if let Some(tab) = item.act_as::<agent_sessions::Sleeping>(cx) {
            anyhow::ensure!(!steer, "Cannot steer a sleeping session");
            return Ok(self.wake(tab, Some((text, submit)), window, cx));
        }
        self.deliver_to_tab(item.as_ref(), &text, submit, steer, window, cx)
    }

    fn deliver_to_tab(
        &self,
        item: &dyn workspace::ItemHandle,
        text: &str,
        submit: bool,
        steer: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> anyhow::Result<Task<anyhow::Result<()>>> {
        if (submit || steer)
            && let Some(tab) = self
                .session_state
                .native_codex
                .borrow()
                .get(&item.item_id())
        {
            return tab.submit_confirmed(text, steer, cx);
        }
        anyhow::ensure!(!steer, "--steer requires a managed Codex tab");
        Ok(Task::ready(self.send_message_to_item(
            item, None, submit, text, window, cx,
        )))
    }

    fn send_message_to_item(
        &self,
        item: &dyn workspace::ItemHandle,
        asker: Option<&InboxAsker>,
        submit: bool,
        text: &str,
        window: &mut Window,
        cx: &mut App,
    ) -> anyhow::Result<()> {
        let title = item.tab_content_text(0, cx).to_string();
        if let Some(tab) = self
            .session_state
            .native_codex
            .borrow()
            .get(&item.item_id())
        {
            if submit {
                let Some(InboxAsker::Codex { thread_id }) = asker else {
                    anyhow::bail!("No Codex conversation was selected");
                };
                return tab.submit(text, *thread_id);
            }
            tab.state().ready()?;
        }
        if let Some(view) = item.act_as::<codex_acp_view::CodexAcpView>(cx) {
            return view.update(cx, |view, cx| view.send_message(text, submit, window, cx));
        }
        let terminal_view = item
            .act_as::<TerminalView>(cx)
            .ok_or_else(|| anyhow::anyhow!("tab {title:?} cannot receive messages"))?;
        let terminal = terminal_view.read(cx).terminal().clone();
        self.ensure_safe_message_target(&title, terminal.read(cx))?;
        if submit
            && let Some(info) = self
                .session_state
                .terminal_pid_cache
                .borrow_mut()
                .get_mut(&item.item_id())
        {
            info.agent_submitted = text.is_empty() || is_agent_message(text);
        }
        terminal.update(cx, |terminal, cx| {
            // `paste` brackets the text only when `last_content` says the
            // program asked for bracketed paste, and `last_content` is
            // refreshed by drawing; a tab that is not drawn (hidden, or the
            // coordinator) would otherwise submit at the first newline.
            terminal.sync(terminal::MouseInputMode::ReportToTerminal, window, cx);
            if !text.is_empty() {
                terminal.paste(&text);
            }
            if submit {
                terminal.input(&b"\r"[..]);
            }
        });
        Ok(())
    }

    /// The CLI socket is reachable from inside agent sandboxes, so pasting into
    /// a shell would run commands outside the sandbox, and pasting into a
    /// permission dialog would answer it without the user.
    fn ensure_safe_message_target(
        &self,
        title: &str,
        terminal: &terminal::Terminal,
    ) -> anyhow::Result<()> {
        let getter = terminal
            .pid_getter()
            .ok_or_else(|| anyhow::anyhow!("tab {title:?} has no process"))?;
        let shell_pid = getter.fallback_pid().as_u32();
        if self
            .session_state
            .permission_shell_pids
            .borrow()
            .contains(&shell_pid)
        {
            anyhow::bail!(
                "tab {title:?} is waiting for a permission answer; ask the user instead"
            );
        }
        let live_pid = terminal
            .pid()
            .ok_or_else(|| anyhow::anyhow!("tab {title:?} has no foreground process"))?;
        let mut system = self.sysinfo_system.borrow_mut();
        system.refresh_processes_specifics(
            sysinfo::ProcessesToUpdate::Some(&[live_pid]),
            true,
            ProcessRefreshKind::nothing().with_cmd(UpdateKind::Always),
        );
        let name = system.process(live_pid).and_then(argv0_name).ok_or_else(|| {
            anyhow::anyhow!("cannot identify the foreground process of tab {title:?}")
        })?;
        // An allowlist rather than a shell denylist: text pasted while any
        // other program (including this CLI, when sending to its own tab) is in
        // the foreground stays in the tty queue and the shell runs it once that
        // program exits.
        if !is_agent_process_name(name) {
            anyhow::bail!(
                "tab {title:?} is running {name}, not a coding agent; refusing to paste"
            );
        }
        Ok(())
    }

    /// Registers a question from the tab whose process tree contains
    /// `peer_ancestor_pids`. Only the kernel-verified peer ancestry is used:
    /// the answer is later pasted into that tab, so a self-reported pid list
    /// would let any process redirect it.
    pub fn todo_ask(
        &mut self,
        peer_ancestor_pids: &[u32],
        question: String,
        context: Option<String>,
        options: Vec<InboxOption>,
        recommended: Option<usize>,
        assumed: bool,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<u64> {
        if question.trim().is_empty() {
            anyhow::bail!("the question is empty");
        }
        if assumed && recommended.is_none() {
            anyhow::bail!("--assume needs --recommended to name the assumed option");
        }
        if let Some(index) = recommended
            && index >= options.len()
        {
            anyhow::bail!("--recommended {} is out of range", index + 1);
        }
        let (arena, pane, item) = self.tab_for_ancestors(peer_ancestor_pids, cx)?;
        let hub_task = self.hub_task_for_arena(&arena);
        let id = self.next_inbox_question_id;
        self.next_inbox_question_id += 1;
        self.inbox_questions.push(InboxQuestion {
            id,
            arena_path: arena.read(cx).working_directory.clone(),
            resolution: None,
            selected_option: None,
            question,
            context,
            options,
            recommended,
            assumed,
            arena_name: arena.read(cx).name.clone(),
            asker: self.inbox_asker(item.as_ref(), cx),
            tab: Some(InboxTab {
                arena: arena.downgrade(),
                pane: pane.downgrade(),
                item: item.downgrade_item(),
            }),
            error: None,
            hub_task,
        });
        self.persist_inbox(cx);
        cx.notify();
        Ok(id)
    }

    /// The caller's tab as a To do actor: the agent session in it, or the
    /// user when the tab is a plain shell. Only the kernel-verified peer
    /// ancestry is used, as for `todo_ask`.
    fn todo_caller(&self, peer_ancestor_pids: &[u32], cx: &App) -> anyhow::Result<TodoCaller> {
        if let Some((task, view)) = self.coordinator_for_ancestors(peer_ancestor_pids, cx) {
            let item = view.item();
            return Ok(TodoCaller {
                asker: self.inbox_asker(item.as_ref(), cx),
                arena_name: task_coordinator::TITLE.to_string(),
                arena_path: None,
                arena_index: None,
                arena: None,
                item,
                coordinator_task: Some(task),
            });
        }
        let (arena, _pane, item) = self.tab_for_ancestors(peer_ancestor_pids, cx)?;
        if let Some(tab) = self
            .session_state
            .native_codex
            .borrow()
            .get(&item.item_id())
        {
            tab.state()
                .thread_id
                .context("Codex is switching conversations")?;
        }
        let arena_index = self.arenas.iter().position(|candidate| *candidate == arena);
        Ok(TodoCaller {
            asker: self.inbox_asker(item.as_ref(), cx),
            arena_name: arena.read(cx).name.clone(),
            arena_path: arena.read(cx).working_directory.clone(),
            arena_index,
            arena: Some(arena),
            item,
            coordinator_task: None,
        })
    }

    fn todo_caller_task(&self, caller: &TodoCaller) -> Option<Uuid> {
        caller.coordinator_task.or_else(|| {
            caller
                .arena_index
                .and_then(|index| self.todo_task_for_arena(index))
        })
    }

    /// The single tab titled `title` among the task's open arenas, for a
    /// Task Coordinator that names a tab without `--arena`.
    fn unique_item_in_task(
        &self,
        task_id: Uuid,
        title: &str,
        cx: &App,
    ) -> anyhow::Result<Box<dyn workspace::ItemHandle>> {
        let arena_ids = self.live_arena_entity_ids_for_task(task_id);
        let mut matches = Vec::new();
        for arena in self.arenas.iter().filter(|arena| arena_ids.contains(&arena.entity_id())) {
            for pane in arena.read(cx).center.panes() {
                for item in pane.read(cx).items() {
                    if &*item.tab_content_text(0, cx) == title {
                        matches.push(item.boxed_clone());
                    }
                }
            }
        }
        match matches.len() {
            1 => Ok(matches.remove(0)),
            0 => anyhow::bail!("no tab titled {title:?} in this task's arenas"),
            count => anyhow::bail!(
                "{count} tabs titled {title:?} in this task's arenas; pick one with --arena <path>"
            ),
        }
    }

    /// The task whose hub gets a record made in `arena`, by the To do rule.
    /// Callers store the result: the selected task may change afterwards.
    fn hub_task_for_arena(&self, arena: &Entity<Arena>) -> Option<Uuid> {
        self.arenas
            .iter()
            .position(|candidate| candidate == arena)
            .and_then(|index| self.todo_task_for_arena(index))
    }

    fn hub_records(&self) -> impl Iterator<Item = (u64, Option<Uuid>, HubRecord)> + '_ {
        let questions = self.inbox_questions.iter().map(|question| {
            (
                question.id,
                question.hub_task,
                HubRecord::Question {
                    resolved: question.resolution.is_some(),
                },
            )
        });
        let completions = self.inbox_completions.iter().map(|record| {
            (
                record.id,
                record.hub_task,
                HubRecord::Completion {
                    has_asker: record.asker.is_some(),
                    confirmed: record.confirmed_at.is_some(),
                    pull_request: record.pull_request.is_some(),
                },
            )
        });
        questions.chain(completions)
    }

    pub(crate) fn hub_has_events(&self, task: Uuid, after: u64, _cx: &App) -> bool {
        self.hub_records()
            .any(|(id, hub_task, record)| hub_record_due(record, id, hub_task, task, after))
    }

    /// The Inbox records due to `task`'s hub, oldest first, as batch events.
    pub(crate) fn hub_events(&self, task: Uuid, after: u64, cx: &App) -> Vec<(u64, serde_json::Value)> {
        let mut events = Vec::new();
        for question in &self.inbox_questions {
            let record = HubRecord::Question {
                resolved: question.resolution.is_some(),
            };
            if !hub_record_due(record, question.id, question.hub_task, task, after) {
                continue;
            }
            let options: Vec<serde_json::Value> = question
                .options
                .iter()
                .enumerate()
                .map(|(index, option)| {
                    serde_json::json!({
                        "number": index + 1,
                        "label": option.label,
                        "description": option.description,
                    })
                })
                .collect();
            events.push((
                question.id,
                serde_json::json!({
                    "type": "question",
                    "id": question.id,
                    "agent": self.hub_agent_json(task, question.tab.as_ref(), question.asker.as_ref(), &question.arena_name, cx),
                    "question": question.question,
                    "context": question.context,
                    "options": options,
                    "recommended": question.recommended.map(|index| index + 1),
                    "assumed": question.assumed,
                }),
            ));
        }
        for completion in &self.inbox_completions {
            let record = HubRecord::Completion {
                has_asker: completion.asker.is_some(),
                confirmed: completion.confirmed_at.is_some(),
                pull_request: completion.pull_request.is_some(),
            };
            if !hub_record_due(record, completion.id, completion.hub_task, task, after) {
                continue;
            }
            let event = match &completion.pull_request {
                Some(pull_request) => serde_json::json!({
                    "type": "ci_failed",
                    "id": completion.id,
                    "arena": pull_request.arena_path,
                    "pull_request": pull_request.number,
                    "title": completion.title,
                    "failure": completion.failure,
                }),
                None => serde_json::json!({
                    "type": if completion.failure.is_some() { "failed" } else { "completed" },
                    "id": completion.id,
                    "agent": self.hub_agent_json(task, completion.tab.as_ref(), completion.asker.as_ref(), &completion.arena_name, cx),
                    "title": completion.title,
                    "detail": completion.detail,
                    "failure": completion.failure,
                }),
            };
            events.push((completion.id, event));
        }
        events.sort_by_key(|(id, _)| *id);
        events
    }

    /// The agent behind a record, from its tab or the tab now hosting its
    /// session. Unknown fields are null: a record whose tab is not open yet
    /// (right after a restart) still goes to the hub.
    fn hub_agent_json(
        &self,
        task: Uuid,
        tab: Option<&InboxTab>,
        asker: Option<&InboxAsker>,
        arena_name: &str,
        cx: &App,
    ) -> serde_json::Value {
        let live = tab.and_then(InboxTab::live).or_else(|| {
            asker
                .and_then(|asker| self.tab_for_asker(asker, cx))
                .and_then(|tab| tab.live())
        });
        let info = live.map(|(arena, _, item)| self.tab_info(item.as_ref(), &arena, cx));
        let plan = asker.and_then(|owner| self.plans.active_for_owner(task, owner));
        let working_todo_ids = match (plan, info.as_ref().and_then(|info| info.state)) {
            (Some(plan), Some("running" | "permission")) => {
                self.inbox_todos.read(cx).working_for(task, &plan.owner)
            }
            _ => Vec::new(),
        };
        serde_json::json!({
            "title": info.as_ref().map(|info| &info.title),
            "arena": info.as_ref().and_then(|info| info.arena.as_ref()),
            "arena_name": arena_name,
            "kind": info.as_ref().map(|info| info.kind),
            "plan_id": plan.map(|plan| plan.id),
            "working_todo_ids": working_todo_ids,
        })
    }

    /// The agent behind a turn's owner (`claude:<session>` /
    /// `codex:<id>`), so the hub can tell whose turn it is.
    pub(crate) fn hub_agent_for_owner(&self, task: Uuid, owner: &str, cx: &App) -> serde_json::Value {
        let asker = match owner.split_once(':') {
            Some(("claude", session_id)) => Some(InboxAsker::ClaudeSession {
                session_id: session_id.to_string(),
            }),
            Some(("codex-thread", id)) => id
                .parse()
                .ok()
                .map(|thread_id| InboxAsker::Codex { thread_id }),
            Some(("codex", saved_id)) => Uuid::parse_str(saved_id)
                .ok()
                .map(|saved_id| InboxAsker::CodexAcp { saved_id }),
            _ => None,
        };
        let arena_name = asker
            .as_ref()
            .and_then(|asker| self.tab_for_asker(asker, cx))
            .and_then(|tab| tab.live())
            .map(|(arena, _, _)| arena.read(cx).name.clone())
            .unwrap_or_default();
        self.hub_agent_json(task, None, asker.as_ref(), &arena_name, cx)
    }

    /// The task as a batch shows it: its id for `task info --task`, and its
    /// open arenas for `tab list --arena` and `todo assign --arena`.
    pub(crate) fn hub_task_json(&self, task: Uuid, cx: &App) -> serde_json::Value {
        let title = self
            .board
            .tasks
            .iter()
            .find(|candidate| candidate.id == task)
            .map(|candidate| candidate.title.clone());
        let live = self.live_arena_entity_ids_for_task(task);
        let arenas: Vec<serde_json::Value> = self
            .arenas
            .iter()
            .filter(|arena| live.contains(&arena.entity_id()))
            .map(|arena| {
                serde_json::json!({
                    "path": arena.read(cx).working_directory,
                    "name": arena.read(cx).name,
                })
            })
            .collect();
        serde_json::json!({ "id": task, "title": title, "arenas": arenas })
    }

    /// The task a To do created in the arena belongs to: the selected task
    /// when it contains the arena, else the first task that does.
    fn todo_task_for_arena(&self, arena_index: usize) -> Option<Uuid> {
        let tasks = self.tasks_with_live_arena(arena_index);
        self.selected_task
            .filter(|selected| tasks.contains(selected))
            .or_else(|| tasks.first().copied())
    }

    fn todo_scope_for_task(&self, task_id: Uuid, cx: &App) -> inbox_todo_view::TodoScope {
        let arena_paths = self
            .board
            .tasks
            .iter()
            .find(|task| task.id == task_id)
            .map(|task| task.worktrees.clone())
            .unwrap_or_default();
        let live_ids = self.live_arena_entity_ids_for_task(task_id);
        let arena_names = self
            .arenas
            .iter()
            .filter(|arena| live_ids.contains(&arena.entity_id()))
            .map(|arena| arena.read(cx).name.clone())
            .collect();
        inbox_todo_view::TodoScope {
            task_id: Some(task_id),
            arena_paths,
            arena_names,
        }
    }

    fn todo_scope_for_arena(&self, arena_index: usize, cx: &App) -> inbox_todo_view::TodoScope {
        if let Some(task_id) = self.todo_task_for_arena(arena_index) {
            return self.todo_scope_for_task(task_id, cx);
        }
        let arena = self.arenas[arena_index].read(cx);
        inbox_todo_view::TodoScope {
            task_id: None,
            arena_paths: arena.working_directory.clone().into_iter().collect(),
            arena_names: vec![arena.name.clone()],
        }
    }

    fn todo_scope_for_overview(
        &self,
        scope: task_overview::OverviewScope,
        cx: &App,
    ) -> inbox_todo_view::TodoScope {
        match scope {
            task_overview::OverviewScope::Task(task_id) => self.todo_scope_for_task(task_id, cx),
            task_overview::OverviewScope::Arena(entity_id) => {
                let arena = self
                    .arenas
                    .iter()
                    .find(|arena| arena.entity_id() == entity_id)
                    .map(|arena| arena.read(cx));
                inbox_todo_view::TodoScope {
                    task_id: None,
                    arena_paths: arena
                        .and_then(|arena| arena.working_directory.clone())
                        .into_iter()
                        .collect(),
                    arena_names: arena.map(|arena| arena.name.clone()).into_iter().collect(),
                }
            }
        }
    }

    pub fn todo_add(
        &mut self,
        peer_ancestor_pids: &[u32],
        kind: InboxTodoKind,
        title: String,
        detail: Option<String>,
        unassigned: bool,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<u64> {
        let caller = self.todo_caller(peer_ancestor_pids, cx)?;
        let task_id = self.todo_caller_task(&caller);
        let branch = caller
            .arena
            .as_ref()
            .and_then(|arena| self.branch_name_for_arena(arena.entity_id(), cx));
        // A coordinator only files work: being an assignee would let it close
        // and edit the item, so it never becomes one.
        let unassigned = unassigned || caller.coordinator_task.is_some();
        let draft = inbox_todo_view::TodoDraft {
            task_id,
            arena_path: caller.arena_path.clone(),
            arena_name: caller.arena_name.clone(),
            branch,
            kind,
            title,
            detail,
            created_by: caller.creator(),
            assignee: if unassigned { None } else { caller.assignee() },
        };
        let mut next_id = self.next_inbox_question_id;
        let id = self
            .inbox_todos
            .update(cx, |todos, cx| todos.add(draft, &mut next_id, cx))?;
        self.next_inbox_question_id = next_id;
        Ok(id)
    }

    pub fn todo_take(
        &mut self,
        peer_ancestor_pids: &[u32],
        todo_id: u64,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let caller = self.todo_caller(peer_ancestor_pids, cx)?;
        anyhow::ensure!(
            caller.coordinator_task.is_none(),
            "the Task Coordinator cannot take items"
        );
        let assignee = caller
            .assignee()
            .context("a plain shell has no session to take an item; assign from Task Overview")?;
        self.inbox_todos
            .update(cx, |todos, cx| todos.take(todo_id, assignee, cx))
    }

    pub fn todo_assign(
        &mut self,
        peer_ancestor_pids: &[u32],
        todo_id: u64,
        target: AssignTarget,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let caller = self.todo_caller(peer_ancestor_pids, cx)?;
        match target {
            AssignTarget::Caller => {
                anyhow::ensure!(
                    caller.coordinator_task.is_none(),
                    "the Task Coordinator cannot be assigned items"
                );
                let assignee = caller.assignee().context(
                    "a plain shell has no session to assign; name a tab with --to <title>",
                )?;
                self.inbox_todos
                    .update(cx, |todos, cx| todos.assign(todo_id, assignee, cx))
            }
            AssignTarget::Unassign => {
                let asker = caller
                    .asker
                    .context("a plain shell has no session to unassign")?;
                self.inbox_todos
                    .update(cx, |todos, cx| todos.unassign(todo_id, &asker, cx))
            }
            AssignTarget::Tab { title, arena } => {
                let item = match (caller.coordinator_task, &arena) {
                    (Some(task_id), ArenaSelector::Caller { .. }) => {
                        self.unique_item_in_task(task_id, &title, cx)?
                    }
                    _ => self.unique_item_by_title(&title, &arena, cx)?,
                };
                let asker = self
                    .inbox_asker(item.as_ref(), cx)
                    .with_context(|| format!("tab {title:?} is not running a coding agent"))?;
                let (tab_arena, _, _) =
                    inbox_todo_view::find_item_location(&self.arenas, item.item_id(), cx)
                        .with_context(|| format!("tab {title:?} is not open"))?;
                let (item_task, item_arena) = self
                    .inbox_todos
                    .read(cx)
                    .item(todo_id)
                    .map(|item| (item.task_id, item.arena_path.clone()))
                    .with_context(|| format!("no To do item #{todo_id}"))?;
                let target_tasks = self
                    .arenas
                    .iter()
                    .position(|candidate| *candidate == tab_arena)
                    .map(|index| self.tasks_with_live_arena(index))
                    .unwrap_or_default();
                check_assignment_scope(
                    todo_id,
                    &title,
                    item_task,
                    item_arena.as_deref(),
                    caller.coordinator_task,
                    &target_tasks,
                    tab_arena.read(cx).working_directory.as_deref(),
                )?;
                let assignee = Assignee {
                    asker,
                    arena_path: tab_arena.read(cx).working_directory.clone(),
                    arena_name: tab_arena.read(cx).name.clone(),
                };
                self.inbox_todos
                    .update(cx, |todos, cx| todos.assign(todo_id, assignee, cx))
            }
        }
    }

    pub fn todo_done(
        &mut self,
        peer_ancestor_pids: &[u32],
        todo_id: u64,
        note: Option<String>,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let by = self.todo_session_caller(peer_ancestor_pids, cx)?;
        self.inbox_todos.update(cx, |todos, cx| {
            todos.done(todo_id, by, TodoOutcome::Completed, note.as_deref(), cx)
        })
    }

    /// Closing and editing from the CLI need an identified session: the
    /// `Human` override is for the overview, where the user acts in person.
    fn todo_session_caller(
        &self,
        peer_ancestor_pids: &[u32],
        cx: &App,
    ) -> anyhow::Result<TodoCreator> {
        let caller = self.todo_caller(peer_ancestor_pids, cx)?;
        let asker = caller.asker.context(
            "this tab is not running Claude Code, Codex or Codex ACP; close or edit the item from Task Overview",
        )?;
        Ok(TodoCreator::Session { asker })
    }

    pub fn todo_update(
        &mut self,
        peer_ancestor_pids: &[u32],
        todo_id: u64,
        title: Option<String>,
        detail: Option<String>,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let by = self.todo_session_caller(peer_ancestor_pids, cx)?;
        self.inbox_todos.update(cx, |todos, cx| {
            todos.update(todo_id, &by, title.as_deref(), detail.as_deref(), cx)
        })
    }

    /// The items of the caller's task (open ones unless `all`), and the
    /// pending questions of its arena.
    /// Orders the task's open To do items. Agents may not: each would order
    /// the list for its own work and undo the others' order.
    pub fn todo_sort(
        &mut self,
        peer_ancestor_pids: &[u32],
        ordered: Vec<u64>,
        aside: Vec<u64>,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let caller = self.todo_caller(peer_ancestor_pids, cx)?;
        anyhow::ensure!(
            caller.coordinator_task.is_some() || caller.asker.is_none(),
            "only the Task Coordinator or your own shell can reorder To do items"
        );
        let scope = match (caller.coordinator_task, caller.arena_index) {
            (Some(task_id), _) => self.todo_scope_for_task(task_id, cx),
            (None, Some(index)) => self.todo_scope_for_arena(index, cx),
            (None, None) => anyhow::bail!("run this from a terminal in an arena"),
        };
        self.inbox_todos
            .update(cx, |todos, cx| todos.sort(&scope, &ordered, &aside, cx))
    }

    pub fn todo_list(
        &self,
        peer_ancestor_pids: &[u32],
        all: bool,
        cx: &App,
    ) -> anyhow::Result<TodoListReply> {
        let caller = self.todo_caller(peer_ancestor_pids, cx)?;
        let scope = match (caller.coordinator_task, caller.arena_index) {
            (Some(task_id), _) => self.todo_scope_for_task(task_id, cx),
            (None, Some(index)) => self.todo_scope_for_arena(index, cx),
            (None, None) => Default::default(),
        };
        let question_arenas = match (caller.coordinator_task, &caller.arena) {
            (Some(task_id), _) => self.live_arena_entity_ids_for_task(task_id),
            (None, Some(arena)) => vec![arena.entity_id()],
            (None, None) => Vec::new(),
        };
        let todos = self.inbox_todos.read(cx);
        let now = chrono::Utc::now();
        let mut items: Vec<&TodoItem> = todos
            .items()
            .iter()
            .filter(|item| scope.contains(item) && (all || item.is_open()))
            .collect();
        // Open items in the order Task Overview shows them, so the Task
        // Coordinator sorts from what the user sees.
        items.sort_by_key(|item| (!item.is_open(), inbox_todo_view::todo_display_key(item, now)));
        let items = items
            .into_iter()
            .map(|item| TodoListEntry {
                id: item.id,
                kind: item.kind,
                state: item.state,
                title: item.title.clone(),
                detail: item.detail.clone(),
                condition: item.request.as_ref().and_then(|request| request.note.clone()),
                arena_name: item.arena_name.clone(),
                assignees: item
                    .assigned
                    .iter()
                    .map(|assignee| self.assignee_label(assignee, cx))
                    .collect(),
                mine: caller
                    .asker
                    .as_ref()
                    .is_some_and(|asker| item.is_assigned_to(asker)),
                aside: item.aside,
                stale: item.is_stale(now),
            })
            .collect();
        let questions = self.inbox_questions.iter()
            .filter(|question| question.resolution.is_none() && self.question_in_scope(question, &question_arenas, &[], cx))
            .map(|question| serde_json::json!({
                "id": question.id, "question": question.question, "context": question.context,
                "options": question.options, "recommended": question.recommended, "assumed": question.assumed,
                "owner": question.live_tab().map(|(_, _, item)| item.tab_content_text(0, cx).to_string()).unwrap_or_else(|| "Agent (not restored)".into()),
                "own": question.belongs_to(caller.item.item_id(), caller.asker.as_ref()),
            })).collect();
        Ok(TodoListReply { items, questions })
    }

    /// Starts an agent tab in the arena for the item and assigns the
    /// item once the tab's session is reported. The arena becomes the item's
    /// default for later sessions.
    fn start_session_for_todo(
        &mut self,
        todo_id: u64,
        arena_index: usize,
        codex: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(arena) = self.arenas.get(arena_index).cloned() else {
            return;
        };
        if let Some(path) = arena.read(cx).working_directory.clone() {
            let name = arena.read(cx).name.clone();
            self.inbox_todos
                .update(cx, |todos, cx| todos.set_arena(todo_id, path, name, cx));
        }
        self.switch_arena(arena_index, window, cx);
        self.todo_session_errors.remove(&todo_id);
        // Registered before the terminal exists, so a Cancel in the meantime
        // can invalidate this launch; a stale completion leaves the tab open
        // but unassigned.
        let token = Uuid::new_v4();
        self.pending_todo_launches
            .entry(todo_id)
            .or_default()
            .push(token);
        let launch = arena.update(cx, |arena, cx| {
            if codex {
                arena.start_codex(None, None, true, window, cx)
            } else {
                arena.start_claude_code(window, cx)
            }
        });
        cx.spawn(async move |this, cx| {
            let result = launch.await;
            this.update(cx, |this, cx| {
                let Some(tokens) = this.pending_todo_launches.get_mut(&todo_id) else {
                    return;
                };
                let Some(position) = tokens.iter().position(|candidate| *candidate == token)
                else {
                    return;
                };
                tokens.remove(position);
                if tokens.is_empty() {
                    this.pending_todo_launches.remove(&todo_id);
                }
                match result {
                    Ok(item_id) => {
                        this.pending_todo_assignments.insert(
                            item_id,
                            PendingAssignment {
                                todo_id,
                                started_at: Instant::now(),
                            },
                        );
                    }
                    Err(error) => {
                        this.todo_session_errors
                            .insert(todo_id, format!("Could not start agent: {error:#}"));
                    }
                }
                cx.notify();
            })
        })
        .detach_and_log_err(cx);
    }

    /// Reopens the arena the item remembers, then starts the session there.
    fn start_session_for_todo_at_path(
        &mut self,
        todo_id: u64,
        arena_path: PathBuf,
        codex: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // `add_arena_with_path` reports failure only through `arena_error`,
        // so success is checked by finding the arena.
        self.add_arena_with_path(arena_path.clone(), window, cx);
        let canonical = std::fs::canonicalize(&arena_path).ok();
        let index = self.arenas.iter().position(|arena| {
            arena.read(cx).working_directory.as_ref().is_some_and(|path| {
                *path == arena_path || Some(path) == canonical.as_ref()
            })
        });
        match index {
            Some(index) => self.start_session_for_todo(todo_id, index, codex, window, cx),
            None => {
                let detail = self.arena_error.clone().unwrap_or_default();
                self.todo_session_errors.insert(
                    todo_id,
                    format!("Could not open {}. {detail}", arena_path.display())
                        .trim()
                        .to_string(),
                );
                cx.notify();
            }
        }
    }

    /// The tab title of an assigned session, or its kind when the tab is
    /// closed.
    fn assignee_label(&self, assignee: &Assignee, cx: &App) -> String {
        match self
            .tab_for_asker(&assignee.asker, cx)
            .and_then(|tab| tab.item.upgrade())
        {
            Some(item) => item.tab_content_text(0, cx).to_string(),
            None => match &assignee.asker {
                InboxAsker::ClaudeSession { .. } => "Claude (closed)".to_string(),
                InboxAsker::Codex { .. } | InboxAsker::CodexAcp { .. } => {
                    "Codex (closed)".to_string()
                }
            },
        }
    }

    /// Lets the user attach one of the task's open agent tabs to the item.
    fn deploy_assign_menu(
        &mut self,
        todo_id: u64,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(item) = self.inbox_todos.read(cx).item(todo_id).cloned() else {
            return;
        };
        let arena_indices: Vec<usize> = match item.task_id {
            Some(task_id) => {
                let live_ids = self.live_arena_entity_ids_for_task(task_id);
                self.arenas
                    .iter()
                    .enumerate()
                    .filter(|(_, arena)| live_ids.contains(&arena.entity_id()))
                    .map(|(index, _)| index)
                    .collect()
            }
            // Task-less items: their arena by path, or by name for items
            // saved before paths were recorded.
            None => self
                .arenas
                .iter()
                .enumerate()
                .filter(|(_, arena)| {
                    let arena = arena.read(cx);
                    match &item.arena_path {
                        Some(path) => arena.working_directory.as_ref() == Some(path),
                        None => arena.name == item.arena_name,
                    }
                })
                .map(|(index, _)| index)
                .collect(),
        };
        let mut candidates: Vec<(String, Assignee)> = Vec::new();
        for index in arena_indices.iter().copied() {
            let arena = &self.arenas[index];
            let arena_name = arena.read(cx).name.clone();
            let arena_path = arena.read(cx).working_directory.clone();
            for pane in arena.read(cx).center.panes() {
                for tab in pane.read(cx).items() {
                    let Some(asker) = self.inbox_asker(tab.as_ref(), cx) else {
                        continue;
                    };
                    if item.is_assigned_to(&asker) {
                        continue;
                    }
                    candidates.push((
                        format!("{} · {arena_name}", tab.tab_content_text(0, cx)),
                        Assignee {
                            asker,
                            arena_path: arena_path.clone(),
                            arena_name: arena_name.clone(),
                        },
                    ));
                }
            }
        }
        // A new Claude Code tab goes to the item's own arena when it has one
        // (reopened if closed); otherwise the user picks the arena once and
        // the item remembers it. Other arenas of the task stay reachable
        // through a submenu that changes the default.
        let own_live = arena_indices.iter().copied().find(|index| {
            item.arena_path.is_some()
                && self.arenas[*index].read(cx).working_directory == item.arena_path
        });
        let own_closed = (own_live.is_none()).then(|| item.arena_path.clone()).flatten();
        let other_arenas: Vec<(usize, String)> = arena_indices
            .iter()
            .filter(|index| Some(**index) != own_live)
            .map(|index| (*index, self.arenas[*index].read(cx).name.clone()))
            .collect();
        let own_live_name = own_live.map(|index| self.arenas[index].read(cx).name.clone());
        let own_closed_name = item.arena_name.clone();
        let this = cx.entity();
        self.badge_menu.take();
        let context_menu = ContextMenu::build(window, cx, |mut menu, window, _| {
            if candidates.is_empty() {
                menu = menu.header("No agent tab is open in this task");
            }
            for (label, assignee) in candidates {
                menu = menu.entry(
                    label,
                    None,
                    window.handler_for(&this, move |this, _window, cx| {
                        let assignee = assignee.clone();
                        this.inbox_todos
                            .update(cx, |todos, cx| todos.assign(todo_id, assignee, cx))
                            .log_err();
                    }),
                );
            }
            menu = menu.separator();
            for (codex, name) in [(false, "Claude Code"), (true, "Codex")] {
                match (own_live, own_closed.clone()) {
                    (Some(arena_index), _) => {
                        menu = menu.entry(
                            format!(
                                "New {name} · {}",
                                own_live_name.as_deref().unwrap_or_default()
                            ),
                            None,
                            window.handler_for(&this, move |this, window, cx| {
                                this.start_session_for_todo(
                                    todo_id,
                                    arena_index,
                                    codex,
                                    window,
                                    cx,
                                );
                            }),
                        );
                    }
                    (None, Some(path)) => {
                        menu = menu.entry(
                            format!("Reopen {own_closed_name} and start {name}"),
                            None,
                            window.handler_for(&this, move |this, window, cx| {
                                this.start_session_for_todo_at_path(
                                    todo_id,
                                    path.clone(),
                                    codex,
                                    window,
                                    cx,
                                );
                            }),
                        );
                    }
                    (None, None) => {
                        for (arena_index, arena_name) in &other_arenas {
                            let arena_index = *arena_index;
                            menu = menu.entry(
                                format!("New {name} · {arena_name}"),
                                None,
                                window.handler_for(&this, move |this, window, cx| {
                                    this.start_session_for_todo(
                                        todo_id,
                                        arena_index,
                                        codex,
                                        window,
                                        cx,
                                    );
                                }),
                            );
                        }
                    }
                }
                if item.arena_path.is_some() && !other_arenas.is_empty() {
                    let submenu_this = this.clone();
                    let other_arenas = other_arenas.clone();
                    menu = menu.submenu(
                        format!("New {name} in another arena…"),
                        move |mut submenu, window, _| {
                            for (arena_index, arena_name) in &other_arenas {
                                let arena_index = *arena_index;
                                submenu = submenu.entry(
                                    arena_name.clone(),
                                    None,
                                    window.handler_for(&submenu_this, move |this, window, cx| {
                                        this.start_session_for_todo(
                                            todo_id,
                                            arena_index,
                                            codex,
                                            window,
                                            cx,
                                        );
                                    }),
                                );
                            }
                            submenu
                        },
                    );
                }
            }
            menu
        });
        window.focus(&context_menu.focus_handle(cx), cx);
        let subscription = cx.subscribe_in(&context_menu, window, |this, _, _: &DismissEvent, _, cx| {
            this.context_menu.take();
            cx.notify();
        });
        self.context_menu = Some((context_menu, position, subscription));
        cx.notify();
    }

    /// Restores the owner before the user sends answers from Overview.
    /// Opens the tab of a session assigned to the item, or brings it back
    /// when it is closed.
    fn open_or_restore_assignee(
        &mut self,
        todo_id: u64,
        asker: InboxAsker,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.focus_session(&asker, window, cx) {
            return;
        }
        match self.pending_todo_restores.get(&todo_id).cloned() {
            Some(inbox_todo_view::PendingRestore::Launched { item_id, .. }) => {
                // Show what the resumed session is doing (asking something,
                // or failing) instead of starting another.
                if let Some((arena, pane, item)) =
                    inbox_todo_view::find_item_location(&self.arenas, item_id, cx)
                    && let Some(index) =
                        self.arenas.iter().position(|candidate| *candidate == arena)
                {
                    self.navigate_to_item(index, &pane, item.as_ref(), window, cx);
                }
                return;
            }
            Some(_) => return,
            None => {}
        }
        let Some(assignee) = self.inbox_todos.read(cx).item(todo_id).and_then(|item| {
            item.assigned
                .iter()
                .find(|assignee| assignee.asker == asker)
                .cloned()
        }) else {
            return;
        };
        let open_arenas: Vec<(String, PathBuf)> = self
            .arenas
            .iter()
            .filter_map(|arena| {
                let arena = arena.read(cx);
                Some((arena.name.clone(), arena.working_directory.clone()?))
            })
            .collect();
        let plan = inbox_todo_view::todo_restore_plan(&assignee, &open_arenas);
        self.todo_restore_errors.remove(&todo_id);
        match plan {
            inbox_todo_view::RestorePlan::Fallback(reason) => {
                self.todo_restore_errors.insert(todo_id, reason);
            }
            plan => self.restore_todo_owner(todo_id, plan, asker, window, cx),
        }
        cx.notify();
    }

    /// Brings back the closed tab of an assignee: `claude --resume` for a
    /// Claude session, its arena (which restores saved ACP tabs) for Codex ACP.
    fn restore_todo_owner(
        &mut self,
        todo_id: u64,
        plan: inbox_todo_view::RestorePlan,
        asker: InboxAsker,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let arena_path = match &plan {
            inbox_todo_view::RestorePlan::ResumeClaude { arena_path, .. }
            | inbox_todo_view::RestorePlan::ResumeCodex { arena_path, .. }
            | inbox_todo_view::RestorePlan::OpenArena { arena_path } => arena_path.clone(),
            inbox_todo_view::RestorePlan::Fallback(_) => return,
        };
        // `add_arena_with_path` reports failure only through `arena_error`, so
        // success is checked by finding the arena, never by the active one.
        self.add_arena_with_path(arena_path.clone(), window, cx);
        let canonical = std::fs::canonicalize(&arena_path).ok();
        let arena = self
            .arenas
            .iter()
            .find(|arena| {
                arena.read(cx).working_directory.as_ref().is_some_and(|path| {
                    *path == arena_path || Some(path) == canonical.as_ref()
                })
            })
            .cloned();
        match plan {
            inbox_todo_view::RestorePlan::ResumeClaude { .. }
            | inbox_todo_view::RestorePlan::ResumeCodex { .. } => {
                let Some(arena) = arena else {
                    let detail = self.arena_error.clone().unwrap_or_default();
                    self.todo_restore_errors.insert(
                        todo_id,
                        format!("Could not open {}. {detail}", arena_path.display())
                            .trim()
                            .to_string(),
                    );
                    return;
                };
                if self.focus_session(&asker, window, cx) {
                    return;
                }
                let launch = agent_sessions::resume(&arena, &asker, true, window, cx);
                self.pending_todo_restores.insert(
                    todo_id,
                    inbox_todo_view::PendingRestore::Launching { asker },
                );
                cx.spawn(async move |this, cx| {
                    let result = launch.await;
                    this.update(cx, |this, cx| {
                        if let Some(error) = inbox_todo_view::record_restore_launch(
                            &mut this.pending_todo_restores,
                            todo_id,
                            result,
                        ) {
                            this.todo_restore_errors.insert(todo_id, error);
                        }
                        cx.notify();
                    })
                })
                .detach_and_log_err(cx);
            }
            inbox_todo_view::RestorePlan::OpenArena { .. } => {
                let asker_tab = self.tab_for_asker(&asker, cx).is_some();
                match inbox_todo_view::acp_restore_outcome(arena.is_some(), asker_tab, asker) {
                    Ok(pending) => {
                        self.pending_todo_restores.insert(todo_id, pending);
                    }
                    Err(error) => {
                        self.todo_restore_errors.insert(todo_id, error);
                    }
                }
            }
            inbox_todo_view::RestorePlan::Fallback(_) => {}
        }
    }

    fn handle_inbox_todo_view_event(
        &mut self,
        view: &Entity<inbox_todo_view::InboxTodoView>,
        event: &inbox_todo_view::InboxTodoViewEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            inbox_todo_view::InboxTodoViewEvent::Send { todo_ids, notes } => {
                let todos = self.inbox_todos.clone();
                let pending_questions = self.pending_questions();
                let result = todos.update(cx, |todos, cx| {
                    todos.send(
                        todo_ids,
                        notes,
                        &pending_questions,
                        |asker, message, cx| {
                            // Located now: the tab may have closed since the
                            // overview rendered its assignees.
                            let item = self
                                .tab_for_asker(asker, cx)
                                .and_then(|tab| tab.item.upgrade())
                                .context("the assigned tab is not open")?;
                            self.send_message_to_item(
                                item.as_ref(),
                                Some(asker),
                                true,
                                message,
                                window,
                                cx,
                            )
                        },
                        cx,
                    )
                });
                match result {
                    Ok(report) => view.update(cx, |view, cx| {
                        view.set_error(None, cx);
                        view.set_report(report, cx);
                    }),
                    Err(error) => {
                        view.update(cx, |view, cx| view.set_error(Some(format!("{error:#}")), cx))
                    }
                }
            }
            inbox_todo_view::InboxTodoViewEvent::ItemMenu {
                todo_id,
                aside,
                stale,
                position,
            } => {
                self.deploy_todo_item_menu(*todo_id, *aside, *stale, *position, view.downgrade(), window, cx);
            }
            inbox_todo_view::InboxTodoViewEvent::Assign { todo_id, position } => {
                self.deploy_assign_menu(*todo_id, *position, window, cx);
            }
            inbox_todo_view::InboxTodoViewEvent::OpenAssignee { todo_id, asker } => {
                self.open_or_restore_assignee(*todo_id, asker.clone(), window, cx);
            }
            inbox_todo_view::InboxTodoViewEvent::Unassign { todo_id, asker } => {
                let result = self
                    .inbox_todos
                    .update(cx, |todos, cx| todos.unassign(*todo_id, asker, cx));
                if let Err(error) = result {
                    view.update(cx, |view, cx| view.set_error(Some(format!("{error:#}")), cx));
                }
            }
            inbox_todo_view::InboxTodoViewEvent::OpenActivity { asker, position } => {
                if let Some(item_id) = self
                    .tab_for_asker(asker, cx)
                    .and_then(|tab| tab.item.upgrade())
                    .map(|item| item.item_id())
                {
                    self.agent_activity = Some((item_id, *position));
                    cx.notify();
                }
            }
            inbox_todo_view::InboxTodoViewEvent::CancelPendingSession { todo_id } => {
                self.pending_todo_assignments
                    .retain(|_, pending| pending.todo_id != *todo_id);
                self.pending_todo_launches.remove(todo_id);
                cx.notify();
            }
            inbox_todo_view::InboxTodoViewEvent::DismissSessionError { todo_id } => {
                self.todo_session_errors.remove(todo_id);
                cx.notify();
            }
        }
    }

    fn inbox_asker(&self, item: &dyn workspace::ItemHandle, cx: &App) -> Option<InboxAsker> {
        if let Some(tab) = self
            .session_state
            .native_codex
            .borrow()
            .get(&item.item_id())
        {
            return tab
                .state()
                .thread_id
                .map(|thread_id| InboxAsker::Codex { thread_id });
        }
        if let Some(view) = item.act_as::<codex_acp_view::CodexAcpView>(cx) {
            return view
                .read(cx)
                .saved_tab()
                .map(|saved| InboxAsker::CodexAcp { saved_id: saved.id });
        }
        let shell_pid = self.terminal_shell_pid(item, cx)?;
        self.session_state
            .pid_to_session_id
            .borrow()
            .get(&shell_pid)
            .map(|session_id| InboxAsker::ClaudeSession {
                session_id: session_id.clone(),
            })
    }

    /// Re-attaches questions and completions whose tab is gone (closed, or
    /// not yet reopened after a restart) to the tab now hosting the same
    /// asker, and drops questions that have lost their tab and have no asker
    /// to wait for. Completions stay until dismissed.
    fn bind_inbox_tabs(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let stale = |tab: &Option<InboxTab>, asker: &Option<InboxAsker>| {
            if let (Some(tab), Some(InboxAsker::Codex { thread_id })) = (tab, asker) {
                return self
                    .session_state
                    .native_codex
                    .borrow()
                    .get(&tab.item.id())
                    .and_then(|tab| tab.state().thread_id)
                    != Some(*thread_id);
            }
            false
        };
        for question in &mut self.inbox_questions {
            if stale(&question.tab, &question.asker) {
                question.tab = None;
            }
        }
        for completion in &mut self.inbox_completions {
            if stale(&completion.tab, &completion.asker) {
                completion.tab = None;
            }
        }
        let mut found = Vec::new();
        for (index, question) in self.inbox_questions.iter().enumerate() {
            if question.live_tab().is_some() {
                continue;
            }
            if let Some(tab) = question
                .asker
                .as_ref()
                .and_then(|asker| self.tab_for_asker(asker, cx))
            {
                found.push((index, tab));
            }
        }
        for (index, tab) in found {
            if let Some(question) = self.inbox_questions.get_mut(index) {
                question.tab = Some(tab);
                question.error = None;
            }
        }
        self.inbox_questions
            .retain(|question| question.asker.is_some() || question.live_tab().is_some());

        let mut found = Vec::new();
        for (index, completion) in self.inbox_completions.iter().enumerate() {
            if completion.live_tab().is_some() {
                continue;
            }
            if let Some(tab) = completion
                .asker
                .as_ref()
                .and_then(|asker| self.tab_for_asker(asker, cx))
            {
                found.push((index, tab));
            }
        }
        for (index, tab) in found {
            if let Some(completion) = self.inbox_completions.get_mut(index) {
                completion.tab = Some(tab);
            }
        }

        // Tabs started from Assign… become assignees as soon as their
        // session is known; a tab closed before that is forgotten.
        let mut assignments = Vec::new();
        let mut session_errors = Vec::new();
        let mut pending_assignments = std::mem::take(&mut self.pending_todo_assignments);
        pending_assignments.retain(|item_id, pending| {
            let todo_id = pending.todo_id;
            let item_open = self
                .inbox_todos
                .read(cx)
                .item(todo_id)
                .is_some_and(|item| item.is_open());
            if !item_open {
                return false;
            }
            let Some((arena, _, item)) =
                inbox_todo_view::find_item_location(&self.arenas, *item_id, cx)
            else {
                session_errors.push((
                    todo_id,
                    "The agent tab closed before its session was reported.".to_string(),
                ));
                return false;
            };
            let Some(asker) = self.inbox_asker(item.as_ref(), cx) else {
                if pending.started_at.elapsed() > PENDING_ASSIGNMENT_TIMEOUT {
                    session_errors.push((
                        todo_id,
                        "The tab reported no session in 3 minutes. Check the agent and retry from Assign….".to_string(),
                    ));
                    return false;
                }
                return true;
            };
            assignments.push((
                todo_id,
                Assignee {
                    asker,
                    arena_path: arena.read(cx).working_directory.clone(),
                    arena_name: arena.read(cx).name.clone(),
                },
            ));
            false
        });
        self.pending_todo_assignments = pending_assignments;
        for (todo_id, error) in session_errors {
            self.todo_session_errors.insert(todo_id, error);
        }
        self.todo_session_errors.retain(|todo_id, _| {
            self.inbox_todos
                .read(cx)
                .item(*todo_id)
                .is_some_and(|item| item.is_open())
        });
        for (todo_id, assignee) in assignments {
            self.inbox_todos
                .update(cx, |todos, cx| todos.assign(todo_id, assignee, cx))
                .log_err();
        }

        let todos = self.inbox_todos.read(cx);
        // Taken out so the observation can read the rest of `self`.
        let mut pending = std::mem::take(&mut self.pending_todo_restores);
        let outcomes = inbox_todo_view::advance_pending_restores(
            &mut pending,
            |todo_id, restore| inbox_todo_view::RestoreObservation {
                item_exists: todos.item(todo_id).is_some(),
                assignee_open: self.tab_for_asker(restore.asker(), cx).is_some(),
                launched_tab_open: match restore {
                    inbox_todo_view::PendingRestore::Launched { item_id, .. } => {
                        inbox_todo_view::find_item_location(&self.arenas, *item_id, cx).is_some()
                    }
                    _ => true,
                },
            },
        );
        self.pending_todo_restores = pending;
        self.todo_restore_errors
            .retain(|todo_id, _| todos.item(*todo_id).is_some());
        for (todo_id, outcome) in outcomes {
            match outcome {
                // The overview column is always visible; the restored tab's
                // row updates on the next render.
                inbox_todo_view::RestoreOutcome::Open => cx.notify(),
                inbox_todo_view::RestoreOutcome::Failed(error) => {
                    self.todo_restore_errors.insert(todo_id, error);
                }
            }
        }
    }

    fn tab_for_asker(&self, asker: &InboxAsker, cx: &App) -> Option<InboxTab> {
        for arena in &self.arenas {
            for pane in arena.read(cx).center.panes() {
                for item in pane.read(cx).items() {
                    if self.inbox_asker(item.as_ref(), cx).as_ref() == Some(asker) {
                        return Some(InboxTab {
                            arena: arena.downgrade(),
                            pane: pane.downgrade(),
                            item: item.downgrade_item(),
                        });
                    }
                }
            }
        }
        None
    }

    /// Records each tab that finished a turn (Completed, or a Codex ACP tab in
    /// Error) since the last sync, then ages the records; see
    /// `record_finished_tabs` and `age_inbox_records`.
    fn sync_inbox_completions(&mut self, cx: &mut Context<Self>) {
        let asking_items: HashSet<EntityId> = self
            .inbox_questions
            .iter()
            .filter(|question| question.resolution.is_none() && !question.assumed)
            .filter_map(|question| question.tab.as_ref().map(|tab| tab.item.id()))
            .collect();
        let mut finished = Vec::new();
        for arena in &self.arenas {
            let arena_name = arena.read(cx).name.clone();
            let completed = self
                .collect_ready_terminal_infos(arena, cx)
                .into_iter()
                .map(|info| (info, None));
            let failed = codex_badge_entries(arena.read(cx), codex_acp_view::CodexAcpState::Error, cx)
                .into_iter()
                .map(|info| (info, Some("Stopped with an error".to_string())));
            for (info, failure) in completed.chain(failed) {
                let item_id = info.item.item_id();
                let acp_view = info.item.act_as::<codex_acp_view::CodexAcpView>(cx);
                let key = FinishKey {
                    failed: failure.is_some(),
                    turn: acp_view
                        .as_ref()
                        .map_or(0, |view| view.read(cx).finished_turns()),
                };
                let notify = info.notify_on_completion
                    && self.coordinator_provider_for_item(info.item.as_ref(), cx).is_none()
                    && !self.is_tab_in_view(&arena.downgrade(), &info.pane, item_id, cx);
                finished.push(FinishedTab {
                    item_id,
                    arena_path: arena.read(cx).working_directory.clone(),
                    key,
                    tab: Some(InboxTab {
                        arena: arena.downgrade(),
                        pane: info.pane.downgrade(),
                        item: info.item.downgrade_item(),
                    }),
                    asker: self.inbox_asker(info.item.as_ref(), cx),
                    arena_name: arena_name.clone(),
                    title: info.primary,
                    detail: info.secondary,
                    failure,
                    notify,
                    hub_task: self.hub_task_for_arena(arena),
                });
            }
        }
        let now = Utc::now();
        let recorded = record_finished_tabs(
            &mut self.inbox_completions,
            &mut self.inbox_finished_items,
            finished,
            &asking_items,
            &mut self.next_inbox_question_id,
            now,
        );
        let mut changed = !recorded.is_empty();
        for (id, notify) in recorded {
            if notify {
                self.notify_inbox_record(id, cx);
            }
        }

        let mut records = std::mem::take(&mut self.inbox_completions);
        changed |= age_inbox_records(&mut records, now, |record| {
            if record.pull_request.is_some() {
                return RecordedTabState::Idle;
            }
            let Some((arena, pane, item)) = record.live_tab() else {
                return RecordedTabState::Gone;
            };
            if matches!(
                self.tab_info(item.as_ref(), &arena, cx).state,
                Some("running" | "permission")
            ) {
                RecordedTabState::Busy
            } else if self.is_active_tab(&arena, &pane, item.item_id(), cx) {
                RecordedTabState::Viewed
            } else {
                RecordedTabState::Idle
            }
        });
        self.inbox_completions = records;
        if changed {
            self.persist_inbox_completions(cx);
        }
    }

    fn notify_inbox_record(&self, id: u64, cx: &mut Context<Self>) {
        let Some(record) = self.inbox_completions.iter().find(|record| record.id == id) else {
            return;
        };
        let title = record.title.clone();
        let caption = record.failure.clone().unwrap_or_else(|| record.detail.clone());
        let arena_name = record.arena_name.clone();
        // Deferred: the sync also runs inside `render`, where opening a window
        // is not safe.
        cx.spawn(async move |this, cx| {
            this.update(cx, |this, cx| {
                this.show_completion_notification(id, title, caption, arena_name, cx);
            })
        })
        .detach_and_log_err(cx);
    }

    /// Applies one CI response. Stale responses (a newer request for the PR
    /// started, or the arena closed or switched branches since) are dropped.
    fn set_ci_status(
        &mut self,
        entity_id: EntityId,
        arena_path: PathBuf,
        pr_number: u32,
        token: u64,
        status: Option<CiInfo>,
        cx: &mut Context<Self>,
    ) {
        let key = (entity_id, pr_number);
        if !self
            .ci_fetch_generations
            .accept(key, token, &mut self.ci_last_checked, Instant::now())
        {
            return;
        }
        let Some(arena) = self
            .arenas
            .iter()
            .find(|arena| arena.entity_id() == entity_id)
        else {
            return;
        };
        let arena_name = arena.read(cx).name.clone();
        let hub_task = self.hub_task_for_arena(arena);
        let title = self
            .pr_info
            .get(&entity_id)
            .and_then(|prs| prs.iter().find(|pr| pr.number == pr_number))
            .map_or_else(|| format!("PR #{pr_number}"), |pr| pr.title.to_string());
        let (changed, recorded) = apply_ci_status(
            &mut self.inbox_completions,
            &InboxPullRequest {
                arena_path,
                number: pr_number,
            },
            self.ci_status.get(&key).map(|info| &info.status),
            status.as_ref(),
            title,
            arena_name,
            &mut self.next_inbox_question_id,
            Utc::now(),
        );
        if let Some(id) = recorded
            && let Some(record) = self.inbox_completions.iter_mut().find(|record| record.id == id)
        {
            record.hub_task = hub_task;
        }
        if changed {
            self.persist_inbox_completions(cx);
        }
        if let Some(id) = recorded {
            self.notify_inbox_record(id, cx);
        }
        match status {
            Some(status) => {
                self.ci_status.insert(key, status);
            }
            None => {
                self.ci_status.remove(&key);
            }
        }
        cx.notify();
    }

    /// Whether the user is looking at the tab: Agentium is the active window
    /// and the tab is the active one in it.
    fn is_tab_in_view(
        &self,
        arena: &WeakEntity<Arena>,
        pane: &Entity<Pane>,
        item_id: EntityId,
        cx: &App,
    ) -> bool {
        cx.active_window()
            .is_some_and(|window| window.downcast::<AgentiumApp>().is_some())
            && arena
                .upgrade()
                .is_some_and(|arena| self.is_active_tab(&arena, pane, item_id, cx))
    }

    /// The completion pop-up for terminal agents; Codex ACP tabs post OS
    /// notifications through `ConversationView` instead. Honors the agent
    /// panel's `notify_when_agent_waiting` setting so one switch controls both.
    fn show_completion_notification(
        &mut self,
        completion_id: u64,
        title: String,
        caption: String,
        arena_name: String,
        cx: &mut Context<Self>,
    ) {
        use agent_settings::AgentSettings;
        use settings::{NotifyWhenAgentWaiting, Settings as _};

        let screens = match AgentSettings::get_global(cx).notify_when_agent_waiting {
            NotifyWhenAgentWaiting::Always => cx.primary_display().into_iter().collect::<Vec<_>>(),
            NotifyWhenAgentWaiting::Never => return,
        };
        // A newer completion replaces the previous pop-up instead of stacking.
        self.dismiss_completion_notifications(cx);
        let (title, caption) = completion_notification_text(&title, &caption);
        let title = SharedString::from(util::truncate_and_trailoff(title, 120));
        let caption = caption.map(|line| SharedString::from(util::truncate_and_trailoff(line, 120)));
        let arena_name = SharedString::from(arena_name);
        let opening_windows = screens
            .into_iter()
            .map(|screen| {
                let options = agent_notification::AgentNotification::window_options(screen, cx);
                let title = title.clone();
                let caption = caption.clone();
                let arena_name = arena_name.clone();
                cx.open_window(options, move |_window, cx| {
                    cx.new(|_cx| {
                        agent_notification::AgentNotification::new(
                            title,
                            caption,
                            IconName::ZedAssistant,
                            Some(arena_name),
                        )
                    })
                })
            })
            .collect::<Vec<_>>();
        // Dropped by the next dismissal, which cancels the windows that have not opened yet.
        self._completion_notification_opening = cx.spawn(async move |this, cx| {
            for opening_window in opening_windows {
                let Some(window) = opening_window.await.log_err() else {
                    continue;
                };
                this.update(cx, |this, cx| {
                    this.track_completion_notification(window, completion_id, cx)
                })
                .log_err();
            }
        });
    }

    fn track_completion_notification(
        &mut self,
        window: WindowHandle<agent_notification::AgentNotification>,
        completion_id: u64,
        cx: &mut Context<Self>,
    ) {
        let Some(pop_up) = window.entity(cx).log_err() else {
            return;
        };
        self._completion_notification_subscriptions.push(cx.subscribe(
            &pop_up,
            move |this, _, event: &agent_notification::AgentNotificationEvent, cx| match event {
                agent_notification::AgentNotificationEvent::Accepted => {
                    this.dismiss_completion_notifications(cx);
                    let Some(app_window) = cx
                        .windows()
                        .into_iter()
                        .find_map(|window| window.downcast::<AgentiumApp>())
                    else {
                        return;
                    };
                    cx.activate(true);
                    // Deferred: this entity is being updated, and the
                    // window update below leases it again.
                    cx.defer(move |cx| {
                        app_window
                            .update(cx, |this, window, cx| {
                                window.activate_window();
                                this.open_inbox_completion(completion_id, window, cx);
                            })
                            .log_err();
                    });
                }
                agent_notification::AgentNotificationEvent::Dismissed => {
                    this.dismiss_completion_notifications(cx);
                }
            },
        ));
        self.completion_notifications.push(window);
    }

    fn dismiss_completion_notifications(&mut self, cx: &mut Context<Self>) {
        self._completion_notification_opening = Task::ready(());
        for window in self.completion_notifications.drain(..) {
            window
                .update(cx, |_, window, _| window.remove_window())
                .log_err();
        }
        self._completion_notification_subscriptions.clear();
    }

    fn dismiss_inbox_completion(&mut self, completion_id: u64, cx: &mut Context<Self>) {
        self.inbox_completions
            .retain(|completion| completion.id != completion_id);
        self.persist_inbox_completions(cx);
        cx.notify();
    }

    fn open_inbox_completion(
        &mut self,
        completion_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(completion) = self
            .inbox_completions
            .iter_mut()
            .find(|completion| completion.id == completion_id)
        else {
            return;
        };
        if let Some(pull_request) = completion.pull_request.clone() {
            // No tab to look at, so opening the row is the confirmation.
            if completion.confirmed_at.is_none() {
                completion.confirmed_at = Some(Utc::now());
                self.persist_inbox_completions(cx);
            }
            if let Some(index) = self.arenas.iter().position(|arena| {
                arena.read(cx).working_directory.as_ref() == Some(&pull_request.arena_path)
            }) {
                self.switch_arena(index, window, cx);
            }
            cx.notify();
            return;
        }
        let Some((arena, pane, item)) = completion.live_tab() else {
            if let (
                Some(asker @ (InboxAsker::ClaudeSession { .. } | InboxAsker::Codex { .. })),
                Some(path),
            ) = (completion.asker.clone(), completion.arena_path.clone())
            {
                self.open_session(asker, path, window, cx);
            }
            return;
        };
        let Some(arena_index) = self
            .arenas
            .iter()
            .position(|candidate| candidate.entity_id() == arena.entity_id())
        else {
            return;
        };
        self.navigate_to_item(arena_index, &pane, item.as_ref(), window, cx);
    }

    fn persist_inbox_completions(&mut self, cx: &mut Context<Self>) {
        let previous = self._inbox_completions_write_task.take();
        let snapshot = serde_json::to_vec_pretty(&self.inbox_completions);
        self._inbox_completions_write_task = Some(cx.background_spawn(async move {
            if let Some(previous) = previous {
                previous.await;
            }
            snapshot
                .map_err(anyhow::Error::from)
                .and_then(|content| write_inbox_file(INBOX_COMPLETIONS_FILE, &content))
                .log_err();
        }));
    }

    fn dismiss_inbox_question(&mut self, question_id: u64, cx: &mut Context<Self>) {
        if let Some(question) = self.inbox_questions.iter_mut().find(|question| question.id == question_id && question.resolution.is_none()) {
            question.resolve("Skipped · no answer sent".into());
        }
        self.inbox_note_editors.remove(&question_id);
        self.persist_inbox(cx);
        cx.notify();
    }

    fn persist_inbox(&mut self, cx: &mut Context<Self>) {
        let snapshot = serde_json::to_vec_pretty(
            &self
                .inbox_questions
                .iter()
                .filter(|question| question.asker.is_some())
                .collect::<Vec<_>>(),
        )
        .map_err(anyhow::Error::from);
        self.inbox_question_writer
            .write(paths::data_dir().join(INBOX_QUESTIONS_FILE), snapshot, cx);
    }

    /// Sends the chosen option, with the note typed under the question as its
    /// condition. A question without options is answered by the note alone,
    /// so `option_index` is `None` only for those.
    fn answer_inbox_question(
        &mut self,
        question_id: u64,
        option_index: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let note = self
            .inbox_note_editors
            .get(&question_id)
            .map(|editor| editor.read(cx).text(cx).trim().to_string())
            .unwrap_or_default();
        // A failed delivery is shown under the question; an answer that does
        // not fit (already answered, no option chosen) leaves it as it is.
        if let Err(error) =
            self.deliver_question_answer(question_id, option_index, &note, Answerer::User, window, cx)
        {
            log::debug!("question #{question_id} was not answered: {error:#}");
        }
    }

    /// Answers a question for the user or for the hub. The answer reaches
    /// only the session that asked: if its tab now runs another session,
    /// the asker's own tab is looked up, so an answer never lands in a
    /// session it was not meant for.
    pub(crate) fn deliver_question_answer(
        &mut self,
        question_id: u64,
        option_index: Option<usize>,
        note: &str,
        answerer: Answerer,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let position = self
            .inbox_questions
            .iter()
            .position(|question| question.id == question_id)
            .with_context(|| format!("no question #{question_id}"))?;
        let (answer, silent) = self.inbox_questions[position].answer(option_index, note)?;
        let resolution_prefix = match answerer {
            Answerer::User => "Answered",
            Answerer::Coordinator => "Answered by Task Coordinator",
        };
        if silent {
            self.inbox_questions[position].resolve(format!(
                "{resolution_prefix}: {answer} · confirmed without notifying the agent"
            ));
            self.inbox_note_editors.remove(&question_id);
            self.persist_inbox(cx);
            cx.notify();
            return Ok(());
        }
        let sender = match answerer {
            Answerer::User => "Task Overview",
            Answerer::Coordinator => task_coordinator::TITLE,
        };
        let text = with_from_line(
            sender,
            &format!(
                "{ANSWER_HEADER}\nQuestion: {}\nAnswer: {answer}",
                self.inbox_questions[position].question
            ),
        );
        let result = self
            .question_target(&self.inbox_questions[position], cx)
            .and_then(|item| {
                self.send_message_to_item(
                    item.as_ref(),
                    self.inbox_questions[position].asker.as_ref(),
                    true,
                    &text,
                    window,
                    cx,
                )
            });
        match &result {
            Ok(()) => {
                self.inbox_questions[position].resolve(format!("{resolution_prefix}: {answer}"));
                self.inbox_note_editors.remove(&question_id);
                self.persist_inbox(cx);
            }
            Err(error) => {
                self.inbox_questions[position].error = Some(format!("{error:#}"));
            }
        }
        cx.notify();
        result
    }

    /// A question from an unmanaged terminal only has its original tab to return to.
    fn question_target(
        &self,
        question: &InboxQuestion,
        cx: &App,
    ) -> anyhow::Result<Box<dyn workspace::ItemHandle>> {
        let live = question.live_tab().map(|(_, _, item)| item);
        let Some(asker) = &question.asker else {
            return live.context("the asking tab is not open");
        };
        if let Some(item) = live
            && self.inbox_asker(item.as_ref(), cx).as_ref() == Some(asker)
        {
            return Ok(item);
        }
        self.tab_for_asker(asker, cx)
            .and_then(|tab| tab.live())
            .map(|(_, _, item)| item)
            .context("the asking session is no longer open")
    }

    fn sync_inbox_note_editors(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let question_ids: HashSet<u64> = self
            .inbox_questions
            .iter()
            .filter(|question| question.resolution.is_none())
            .map(|question| question.id)
            .collect();
        self.inbox_note_editors
            .retain(|question_id, _| question_ids.contains(question_id));
        for question in self.inbox_questions.iter().filter(|question| question.resolution.is_none()) {
            let has_options = !question.options.is_empty();
            self.inbox_note_editors
                .entry(question.id)
                .or_insert_with(|| {
                    let editor = cx.new(|cx| {
                        let mut editor = Editor::auto_height(1, 6, window, cx);
                        editor.set_placeholder_text(
                            if has_options {
                                "Condition or note for the chosen option (optional)"
                            } else {
                                "Answer (Enter to send, Shift-Enter for a new line)"
                            },
                            window,
                            cx,
                        );
                        editor
                    });
                    cx.observe(&editor, |_, _, cx| cx.notify()).detach();
                    editor
                });
        }
    }

    /// Keeps one [`Markdown`] per shown text of each open question. Created
    /// here rather than while rendering: the Agent activity popover renders
    /// questions through `&self`.
    fn sync_inbox_question_texts(&mut self, cx: &mut Context<Self>) {
        let mut wanted: HashMap<(u64, QuestionText), SharedString> = HashMap::new();
        for question in self.inbox_questions.iter().filter(|question| question.resolution.is_none()) {
            wanted.insert((question.id, QuestionText::Title), question.question.clone().into());
            if let Some(context) = &question.context {
                wanted.insert((question.id, QuestionText::Context), context.clone().into());
            }
            for (index, option) in question.options.iter().enumerate() {
                wanted.insert((question.id, QuestionText::OptionLabel(index)), option.label.clone().into());
                if let Some(description) = &option.description {
                    wanted.insert(
                        (question.id, QuestionText::OptionDescription(index)),
                        description.clone().into(),
                    );
                }
            }
        }
        self.inbox_question_texts.retain(|key, _| wanted.contains_key(key));
        for (key, source) in wanted {
            match self.inbox_question_texts.get(&key) {
                Some(markdown) => markdown.update(cx, |markdown, cx| markdown.reset(source, cx)),
                None => {
                    let markdown = cx.new(|cx| Markdown::new_text(source, cx));
                    self.inbox_question_texts.insert(key, markdown);
                }
            }
        }
    }

    fn render_question_text(&self, question_id: u64, part: QuestionText, style: &MarkdownStyle) -> Option<AnyElement> {
        let markdown = self.inbox_question_texts.get(&(question_id, part))?;
        Some(
            div()
                .min_w_0()
                .child(MarkdownElement::new(markdown.clone(), style.clone()))
                .into_any_element(),
        )
    }

    /// A drag that selects an option's text ends in a click on the option,
    /// which must not change the chosen option.
    fn question_option_has_selection(&self, question_id: u64, option_index: usize, cx: &App) -> bool {
        [QuestionText::OptionLabel(option_index), QuestionText::OptionDescription(option_index)]
            .into_iter()
            .filter_map(|part| self.inbox_question_texts.get(&(question_id, part)))
            .any(|markdown| markdown.read(cx).has_selection())
    }

    fn focused_inbox_note(&self, window: &Window, cx: &App) -> Option<u64> {
        self.inbox_note_editors
            .iter()
            .find(|(_, editor)| editor.focus_handle(cx).is_focused(window))
            .map(|(question_id, _)| *question_id)
    }

    fn open_inbox_question(&mut self, question_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(question) = self
            .inbox_questions
            .iter()
            .find(|question| question.id == question_id)
        else {
            return;
        };
        let Some((arena, pane, item)) = question.live_tab() else {
            if let (
                Some(asker @ (InboxAsker::ClaudeSession { .. } | InboxAsker::Codex { .. })),
                Some(path),
            ) = (question.asker.clone(), question.arena_path.clone())
            {
                self.open_session(asker, path, window, cx);
            }
            return;
        };
        let Some(arena_index) = self
            .arenas
            .iter()
            .position(|candidate| candidate.entity_id() == arena.entity_id())
        else {
            return;
        };
        self.navigate_to_item(arena_index, &pane, item.as_ref(), window, cx);
    }

    /// All tasks, active and archived (the CLI's `--json` and non-json list
    /// modes filter differently; that choice is left to the caller).
    pub fn task_list(&self) -> Vec<board::BoardTask> {
        self.board.tasks.clone()
    }

    /// The task selected by `selector` (or, if `None`, the task containing
    /// `cwd`): its issues and worktree PR state. With `update`, re-fetches PR
    /// and issue metadata via `gh` and the Backlog API, applying the result through the same
    /// path as PR polling before replying, instead of just reading the cache.
    pub fn task_info(
        &mut self,
        selector: Option<&str>,
        cwd: Option<&Path>,
        update: bool,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<TaskInfoReply>> {
        let task_id = match self.board.resolve_target(selector, cwd) {
            Ok(task_id) => task_id,
            Err(error) => return Task::ready(Err(error)),
        };

        if !update {
            return Task::ready(self.build_task_info_reply(task_id));
        }
        self.update_task_info(task_id, cx)
    }

    /// Re-fetches the task's PR and issue metadata via `gh` and the Backlog API and applies
    /// it through the same path as PR polling; `task info --update` and the
    /// overview's refresh button.
    pub(crate) fn update_task_info(
        &mut self,
        task_id: Uuid,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<TaskInfoReply>> {
        let Some(task) = self.board.tasks.iter().find(|task| task.id == task_id) else {
            return Task::ready(Err(anyhow::anyhow!("resolved task id not found in board")));
        };
        let gh_available = self.gh_available;
        let backlog = self.backlog.clone();
        let backlog_available = backlog.is_some();

        let mut issue_refs: Vec<board::IssueRef> = Vec::new();
        let mut warnings: Vec<String> = Vec::new();
        for issue in &task.issues {
            let (provider_available, provider) = match &issue.reference {
                board::IssueRef::GitHub { .. } => (gh_available, "gh"),
                board::IssueRef::Backlog { .. } => (backlog_available, "Backlog API key"),
            };
            if provider_available {
                issue_refs.push(issue.reference.clone());
            } else {
                warnings.push(format!(
                    "{provider} unavailable; cached issue {}",
                    issue.reference.short_label()
                ));
            }
        }

        if !gh_available && !backlog_available {
            return match self.build_task_info_reply(task_id) {
                Ok(mut reply) => {
                    warnings.push(
                        "gh and the Backlog API key not available; showing cached values"
                            .to_string(),
                    );
                    reply.warnings.extend(warnings);
                    Task::ready(Ok(reply))
                }
                Err(error) => Task::ready(Err(error)),
            };
        }

        // Snapshot worktree rows from the already-computed board cache: no
        // canonicalize/exists on the foreground (§3.6). `rows` is built in
        // the same order as `task.worktrees` by `rebuild_board_cache`.
        let rows: Vec<WorktreeRow> = self
            .board_cache
            .task_worktrees
            .get(&task_id)
            .cloned()
            .unwrap_or_default();

        struct WorktreeFetch {
            path: PathBuf,
            entity_id: Option<EntityId>,
            task_ids: Vec<Uuid>,
            context: PrFetchContext,
        }

        let mut worktree_fetches: Vec<WorktreeFetch> = Vec::new();
        for (worktree, row) in task.worktrees.iter().zip(rows.iter()) {
            match row {
                WorktreeRow::Missing { .. } => continue,
                WorktreeRow::Live { arena_index } => {
                    let Some(arena) = self.arenas.get(*arena_index) else {
                        continue;
                    };
                    let entity_id = arena.entity_id();
                    let shared_ids = tasks_sharing_arena(&self.board_cache.task_worktrees, *arena_index);
                    worktree_fetches.push(WorktreeFetch {
                        path: worktree.clone(),
                        entity_id: Some(entity_id),
                        context: self.pr_fetch_context_for_tasks(&shared_ids),
                        task_ids: shared_ids,
                    });
                }
                WorktreeRow::Closed { .. } => {
                    let shared_ids: Vec<Uuid> = self
                        .board
                        .active_tasks()
                        .filter(|task| task.worktrees.contains(worktree))
                        .map(|task| task.id)
                        .collect();
                    worktree_fetches.push(WorktreeFetch {
                        path: worktree.clone(),
                        entity_id: None,
                        context: self.pr_fetch_context_for_tasks(&shared_ids),
                        task_ids: shared_ids,
                    });
                }
            }
        }

        cx.spawn(async move |this, cx| {
            let (pr_results, issue_results) = cx
                .background_executor()
                .spawn(async move {
                    let pr_fetch =
                        futures::future::join_all(worktree_fetches.into_iter().map(|fetch| {
                            async move {
                                // Resolved here (background thread), not in the
                                // foreground apply stage below: `task_info` must
                                // not call `canonicalize` on the foreground.
                                let canonical_path = std::fs::canonicalize(&fetch.path)
                                    .unwrap_or_else(|_| fetch.path.clone())
                                    .to_string_lossy()
                                    .to_string();
                                let result = fetch_pr_list(&fetch.path, fetch.context).await;
                                (canonical_path, fetch.entity_id, fetch.task_ids, result)
                            }
                        }));
                    let issue_fetch =
                        futures::future::join_all(issue_refs.into_iter().map(|reference| async {
                            let metadata =
                                fetch_issue_metadata_for(&reference, backlog.as_ref()).await;
                            (reference, metadata)
                        }));
                    futures::join!(pr_fetch, issue_fetch)
                })
                .await;

            this.update(cx, |this, cx| {
                let mut pr_cache_changed = false;
                for (path, entity_id, task_ids, result) in pr_results {
                    match result {
                        Err(error) => {
                            warnings.push(format!("failed to fetch PRs for {path}: {error:#}"));
                        }
                        Ok(mut outcome) if !outcome.failures.is_empty() => {
                            for failure in &outcome.failures {
                                warnings.push(format!("failed to fetch PRs for {path}: {failure}"));
                            }
                            this.absorb_pr_fetch_outcome(&task_ids, &mut outcome, cx);
                        }
                        Ok(outcome) => {
                            // An arena that closed while its fetch was in flight
                            // has no live entity to key `pr_info` by anymore.
                            let live_entity_id = entity_id
                                .filter(|id| this.arenas.iter().any(|arena| arena.entity_id() == *id));
                            let changed = match live_entity_id {
                                Some(entity_id) => this.apply_pr_fetch_result_without_persist_at(
                                    entity_id,
                                    Some(&path),
                                    Ok(outcome),
                                    cx,
                                ),
                                None => {
                                    this.apply_detached_pr_fetch(path, &task_ids, outcome, cx)
                                }
                            };
                            if changed {
                                pr_cache_changed = true;
                            }
                        }
                    }
                }
                if pr_cache_changed {
                    this.persist_pr_cache(cx);
                }

                warnings.extend(this.apply_issue_metadata(issue_results, cx));

                this.build_task_info_reply(task_id).map(|mut reply| {
                    reply.warnings.extend(warnings);
                    reply
                })
            })
            .unwrap_or_else(|error| Err(error))
        })
    }

    /// Builds a `task_info` reply straight from in-memory state (`board` and
    /// `pr_cache`): the non-`--update` path, and the last step of the
    /// `--update` path once fetches have been applied.
    fn build_task_info_reply(&self, task_id: Uuid) -> anyhow::Result<TaskInfoReply> {
        let task = self
            .board
            .tasks
            .iter()
            .find(|task| task.id == task_id)
            .ok_or_else(|| anyhow::anyhow!("resolved task id not found in board"))?;
        // 1-based, matching `task list` output and the `--task <N>` selector.
        let index = self
            .board
            .active_tasks()
            .position(|task| task.id == task_id)
            .map(|index| index + 1);
        let prs = task
            .worktrees
            .iter()
            .map(|worktree| {
                let key = worktree.to_string_lossy().to_string();
                let prs = self.pr_cache.get(&key).cloned().unwrap_or_default();
                (key, prs)
            })
            .collect();
        let status_description = task
            .status
            .as_deref()
            .and_then(|name| self.board.status(name))
            .and_then(|status| status.description.clone());
        Ok(TaskInfoReply {
            index,
            task: task.clone(),
            status_description,
            prs,
            warnings: Vec::new(),
        })
    }

    /// The arena whose worktree contains `path`; the deepest one wins when worktrees nest.
    fn arena_containing_path(&self, path: &Path, cx: &App) -> Option<&Entity<Arena>> {
        self.arenas
            .iter()
            .filter_map(|arena| {
                let directory = arena.read(cx).working_directory.as_deref()?;
                let directory = std::fs::canonicalize(directory).ok()?;
                path.starts_with(&directory)
                    .then_some((directory.components().count(), arena))
            })
            .max_by_key(|(depth, _)| *depth)
            .map(|(_, arena)| arena)
    }

    fn find_arena_entity_id_for_pids(&self, pids: &[u32], cx: &App) -> Option<EntityId> {
        for pid in pids {
            let mut matches = Vec::new();
            for arena in &self.arenas {
                for pane in arena.read(cx).center.panes() {
                    for item in pane.read(cx).items() {
                        if self.tab_has_pid(item.as_ref(), *pid, cx) {
                            matches.push(arena.entity_id());
                        }
                    }
                }
            }
            if matches.len() > 1 {
                return None;
            }
            if let Some(id) = matches.pop() {
                return Some(id);
            }
        }
        None
    }

    fn branch_name_for_arena(&self, entity_id: EntityId, cx: &App) -> Option<String> {
        let working_dir = self
            .arenas
            .iter()
            .find(|a| a.entity_id() == entity_id)?
            .read(cx)
            .working_directory
            .as_ref()?;
        let git_store = self.project.read(cx).git_store().read(cx);
        git_store
            .repositories()
            .values()
            .filter_map(|repo| {
                let repo = repo.read(cx);
                if working_dir.starts_with(repo.work_directory_abs_path.as_ref()) {
                    Some((
                        repo.work_directory_abs_path.clone(),
                        repo.branch.as_ref().map(|b| b.name().to_string()),
                    ))
                } else {
                    None
                }
            })
            .max_by_key(|(path, _)| path.clone())
            .and_then(|(_, name)| name)
    }

    fn session_ids_for_arena(&self, entity_id: EntityId, cx: &App) -> Vec<String> {
        let Some(arena_entity) = self.arenas.iter().find(|a| a.entity_id() == entity_id) else {
            return Vec::new();
        };

        let arena = arena_entity.read(cx);
        let mut terminal_entity_ids = Vec::new();
        for pane in arena.center.panes() {
            for tv in pane.read(cx).items_of_type::<TerminalView>() {
                terminal_entity_ids.push(tv.entity_id());
            }
        }

        let pid_cache = self.session_state.terminal_pid_cache.borrow();
        let sid_map = self.session_state.pid_to_session_id.borrow();
        let mut session_ids = HashSet::new();
        for tv_entity_id in &terminal_entity_ids {
            if let Some(id) = self
                .session_state
                .native_codex
                .borrow()
                .get(tv_entity_id)
                .and_then(|tab| tab.saved_thread())
            {
                session_ids.insert(format!("codex:{id}"));
                continue;
            }
            if let Some(pid_info) = pid_cache.get(tv_entity_id) {
                if let Some(session_id) = sid_map.get(&pid_info.pid) {
                    session_ids.insert(session_id.clone());
                }
            }
        }
        session_ids.into_iter().collect()
    }

    fn save_pr_session_mapping(&mut self, entity_id: EntityId, cx: &mut Context<Self>) {
        let working_dir = self
            .arenas
            .iter()
            .find(|a| a.entity_id() == entity_id)
            .and_then(|a| a.read(cx).working_directory.clone());
        let Some(working_dir) = working_dir else {
            return;
        };
        let branch = self
            .arena_git_info(&working_dir, cx)
            .and_then(|info| info.branch);
        let project_path = std::fs::canonicalize(&working_dir)
            .unwrap_or(working_dir)
            .to_string_lossy()
            .to_string();
        self.save_pr_session_mapping_at(entity_id, &project_path, branch.as_deref(), cx);
    }

    /// Same as `save_pr_session_mapping`, but takes the arena's canonical
    /// working-directory path (the pr.json project key) as an argument
    /// instead of recomputing it via `canonicalize` on the caller's thread.
    /// See `apply_pr_fetch_result_without_persist_at`.
    /// Only PRs whose head is `branch` are mapped: `pr_info` also holds the
    /// task's PRs from earlier branches, which these sessions did not work on.
    fn save_pr_session_mapping_at(
        &mut self,
        entity_id: EntityId,
        project_path: &str,
        branch: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let Some(prs) = self.pr_info.get(&entity_id) else {
            return;
        };
        let pr_numbers: Vec<u32> = prs
            .iter()
            .filter(|pr| branch.is_some_and(|branch| *pr.head_ref == *branch))
            .map(|pr| pr.number)
            .collect();
        if pr_numbers.is_empty() {
            return;
        }

        let session_ids = self.session_ids_for_arena(entity_id, cx);
        if session_ids.is_empty() {
            return;
        }

        let project_entry = self.pr_session_db.entry(project_path.to_string()).or_default();
        for sid in &session_ids {
            let data = project_entry.entry(sid.clone()).or_default();
            data.pr.extend(pr_numbers.iter().copied());
        }

        self.persist_pr_session_db(cx);
    }

    /// Writes `pr_session_db` to disk in the background, chained after any
    /// prior pending write rather than replacing it — same reasoning as
    /// `persist_pr_cache` / `persist_board`: dropping a `Task` does not
    /// cancel the background write it already scheduled, so two writes could
    /// otherwise race on `pr.json.tmp` when `task_info --update` applies
    /// several `pr_dirty` arenas in one tick.
    fn persist_pr_session_db(&mut self, cx: &mut Context<Self>) {
        let previous = self._pr_session_db_write_task.take();
        let snapshot = self.pr_session_db.clone();
        self._pr_session_db_write_task = Some(cx.background_spawn(async move {
            if let Some(previous) = previous {
                previous.await;
            }
            write_pr_session_db(&snapshot).log_err();
        }));
    }

    pub fn handle_task_command(&mut self, command: board::TaskCommand, cx: &mut Context<Self>) {
        let linked_pr_task = match &command {
            board::TaskCommand::AddPr { task_id, .. } => Some(*task_id),
            _ => None,
        };
        if let Err(error) = self.board.apply(command) {
            log::warn!("failed to apply task command: {error:#}");
            return;
        }
        self.board_changed(cx);
        self.fetch_issue_metadata(false, cx);
        if let Some(task_id) = linked_pr_task {
            // Polling only covers the active arena, so a PR linked to an
            // inactive arena would otherwise not show until it is switched to.
            self.refetch_prs_for_task_arenas(task_id, cx);
        }
    }

    fn live_arena_entity_ids_for_task(&self, task_id: Uuid) -> Vec<EntityId> {
        self.board_cache
            .task_worktrees
            .get(&task_id)
            .map(|rows| {
                rows.iter()
                    .filter_map(|row| match row {
                        WorktreeRow::Live { arena_index } => self
                            .arenas
                            .get(*arena_index)
                            .map(|arena| arena.entity_id()),
                        WorktreeRow::Closed { .. } | WorktreeRow::Missing { .. } => None,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn refetch_prs_for_task_arenas(&mut self, task_id: Uuid, cx: &mut Context<Self>) {
        for entity_id in self.live_arena_entity_ids_for_task(task_id) {
            self.fetch_pr_for_arena(entity_id, cx);
        }
    }

    /// Which task, if any, of those containing the arena at `arena_index`
    /// links `pr`. Render-path helper: reads the board cache only, never the
    /// filesystem.
    fn manual_pr_link_for_arena(
        &self,
        arena_index: usize,
        pr: &PrInfo,
    ) -> Option<(Uuid, board::PrRef)> {
        self.board_cache
            .task_worktrees
            .iter()
            .find_map(|(task_id, rows)| {
                let arena_is_in_task = rows.iter().any(|row| {
                    matches!(row, WorktreeRow::Live { arena_index: index } if *index == arena_index)
                });
                if !arena_is_in_task {
                    return None;
                }
                let task = self.board.tasks.iter().find(|task| task.id == *task_id)?;
                task.prs
                    .iter()
                    .find(|reference| pr.is_reference(reference))
                    .map(|reference| (*task_id, reference.clone()))
            })
    }

    fn board_changed(&mut self, cx: &mut Context<Self>) {
        self.rebuild_board_cache(cx);
        self.reconcile_selection(cx);
        self.persist_board(cx);
        cx.notify();
    }

    /// Chained after any prior pending write, for the same reason as
    /// `persist_pr_cache`: dropping a `Task` does not cancel the background
    /// write it already scheduled, so replacing the field would let two
    /// writes race on `board.json.tmp`.
    fn persist_board(&mut self, cx: &mut Context<Self>) {
        let previous = self._board_write_task.take();
        let snapshot = self.board.clone();
        self._board_write_task = Some(cx.background_spawn(async move {
            if let Some(previous) = previous {
                previous.await;
            }
            board::write_board(&snapshot).log_err();
        }));
    }

    fn rebuild_board_cache(&mut self, cx: &App) {
        let canonical_arena_paths: Vec<(PathBuf, usize)> = self
            .arenas
            .iter()
            .enumerate()
            .filter_map(|(index, arena)| {
                let directory = arena.read(cx).working_directory.clone()?;
                let canonical = std::fs::canonicalize(&directory).unwrap_or(directory);
                Some((canonical, index))
            })
            .collect();

        let mut assigned: HashSet<usize> = HashSet::new();
        let mut task_worktrees: HashMap<Uuid, Vec<WorktreeRow>> = HashMap::new();
        for task in self.board.tasks.iter().filter(|task| !task.archived) {
            let mut rows = Vec::new();
            for worktree in &task.worktrees {
                match std::fs::canonicalize(worktree) {
                    Ok(canonical) => {
                        if let Some((_, arena_index)) = canonical_arena_paths
                            .iter()
                            .find(|(path, _)| *path == canonical)
                        {
                            assigned.insert(*arena_index);
                            rows.push(WorktreeRow::Live {
                                arena_index: *arena_index,
                            });
                        } else {
                            rows.push(WorktreeRow::Closed {
                                path: worktree.clone(),
                            });
                        }
                    }
                    Err(_) => rows.push(WorktreeRow::Missing {
                        path: worktree.clone(),
                    }),
                }
            }
            task_worktrees.insert(task.id, rows);
        }

        let unassigned_arenas = (0..self.arenas.len())
            .filter(|index| !assigned.contains(index))
            .collect();
        self.board_cache = BoardCache {
            task_worktrees,
            unassigned_arenas,
        };
    }

    fn arena_canonical_path(&self, arena_index: usize, cx: &App) -> Option<PathBuf> {
        let directory = self
            .arenas
            .get(arena_index)?
            .read(cx)
            .working_directory
            .clone()?;
        Some(std::fs::canonicalize(&directory).unwrap_or(directory))
    }

    fn create_task(&mut self, worktree: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        let id = Uuid::new_v4();
        self.board
            .apply(board::TaskCommand::New {
                id,
                title: "New Task".to_string(),
                issues: Vec::new(),
                worktrees: worktree.into_iter().collect(),
            })
            .log_err();
        self.board_changed(cx);
        self.select_task(id, window, cx);
        self.start_rename_task(id, window, cx);
    }

    fn start_add_issue(&mut self, task_id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        self.finish_rename_arena(false, cx);
        self.finish_rename_task(false, cx);
        if !self.board.tasks.iter().any(|task| task.id == task_id) {
            return;
        }
        self.adding_issue_to_task = Some(task_id);
        self.issue_input_error = None;
        // The input row renders under the task header, so the task must be
        // expanded for the editor to be visible and focusable.
        if let Ok(task) = self.board.task_mut(task_id)
            && task.collapsed
        {
            task.collapsed = false;
            self.persist_board(cx);
        }
        self.issue_input_editor.update(cx, |editor, cx| {
            editor.set_text("", window, cx);
        });
        window.focus(&self.issue_input_editor.focus_handle(cx), cx);
        cx.notify();
    }

    fn finish_add_issue(&mut self, commit: bool, cx: &mut Context<Self>) {
        let Some(task_id) = self.adding_issue_to_task else {
            return;
        };
        if !commit {
            self.adding_issue_to_task = None;
            self.issue_input_error = None;
            cx.notify();
            return;
        }
        let input = self.issue_input_editor.read(cx).text(cx);
        let trimmed = input.trim();
        if trimmed.is_empty() {
            self.adding_issue_to_task = None;
            self.issue_input_error = None;
            cx.notify();
            return;
        }
        match board::parse_issue_ref(trimmed) {
            Ok(issue) => {
                self.adding_issue_to_task = None;
                self.issue_input_error = None;
                self.board
                    .apply(board::TaskCommand::AddIssue { task_id, issue })
                    .log_err();
                self.board_changed(cx);
                self.fetch_issue_metadata(false, cx);
            }
            // Keep the editor open so the input can be corrected.
            Err(error) => {
                self.issue_input_error = Some(SharedString::from(format!("{error:#}")));
                cx.notify();
            }
        }
    }

    fn start_rename_task(&mut self, task_id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        self.finish_rename_arena(false, cx);
        self.finish_add_issue(false, cx);
        let Some(task) = self.board.tasks.iter().find(|task| task.id == task_id) else {
            return;
        };
        let title = task.title.clone();
        self.renaming_task = Some(task_id);
        self.task_rename_editor.update(cx, |editor, cx| {
            editor.set_text(title, window, cx);
            editor.select_all(&Default::default(), window, cx);
        });
        window.focus(&self.task_rename_editor.focus_handle(cx), cx);
        cx.notify();
    }

    fn finish_rename_task(&mut self, commit: bool, cx: &mut Context<Self>) {
        let Some(task_id) = self.renaming_task.take() else {
            return;
        };
        if commit {
            let new_title = self.task_rename_editor.read(cx).text(cx);
            let trimmed = new_title.trim();
            if !trimmed.is_empty() {
                if let Ok(task) = self.board.task_mut(task_id) {
                    task.title = trimmed.to_string();
                }
                self.persist_board(cx);
            }
        }
        cx.notify();
    }

    fn move_task(&mut self, task_id: Uuid, up: bool, cx: &mut Context<Self>) {
        // Move among visible (non-archived) neighbors; archived entries keep
        // their positions in the underlying Vec.
        let visible: Vec<usize> = self
            .board
            .tasks
            .iter()
            .enumerate()
            .filter(|(_, task)| !task.archived)
            .map(|(index, _)| index)
            .collect();
        let Some(position) = visible
            .iter()
            .position(|&index| self.board.tasks[index].id == task_id)
        else {
            return;
        };
        let neighbor = if up {
            position.checked_sub(1)
        } else {
            (position + 1 < visible.len()).then_some(position + 1)
        };
        let Some(neighbor) = neighbor else {
            return;
        };
        self.board.tasks.swap(visible[position], visible[neighbor]);
        self.board_changed(cx);
    }

    fn set_task_status(&mut self, task_id: Uuid, status: Option<String>, cx: &mut Context<Self>) {
        if self.board.set_task_status(task_id, status).log_err().is_none() {
            return;
        }
        self.board_changed(cx);
    }

    fn archive_task(&mut self, task_id: Uuid, cx: &mut Context<Self>) {
        if let Ok(task) = self.board.task_mut(task_id) {
            task.archived = true;
        }
        self.board_changed(cx);
    }

    fn assign_arena_to_task(&mut self, arena_index: usize, task_id: Uuid, cx: &mut Context<Self>) {
        let Some(path) = self.arena_canonical_path(arena_index, cx) else {
            return;
        };
        self.board
            .apply(board::TaskCommand::AddArena { task_id, path })
            .log_err();
        self.board_changed(cx);
    }

    fn remove_arena_from_tasks(&mut self, arena_index: usize, cx: &mut Context<Self>) {
        let Some(path) = self.arena_canonical_path(arena_index, cx) else {
            return;
        };
        for task in &mut self.board.tasks {
            task.worktrees.retain(|worktree| {
                std::fs::canonicalize(worktree)
                    .unwrap_or_else(|_| worktree.clone())
                    != path
            });
        }
        self.board_changed(cx);
    }

    fn remove_issue_from_task(
        &mut self,
        task_id: Uuid,
        reference: &board::IssueRef,
        cx: &mut Context<Self>,
    ) {
        if let Ok(task) = self.board.task_mut(task_id) {
            task.issues.retain(|issue| issue.reference != *reference);
        }
        self.board_changed(cx);
    }

    fn remove_pr_from_task(
        &mut self,
        task_id: Uuid,
        reference: &board::PrRef,
        cx: &mut Context<Self>,
    ) {
        if let Ok(task) = self.board.task_mut(task_id) {
            task.prs.retain(|pr| pr != reference);
        }
        self.board_changed(cx);
        self.refetch_prs_for_task_arenas(task_id, cx);
    }

    fn remove_worktree_from_task(
        &mut self,
        task_id: Uuid,
        path: &std::path::Path,
        cx: &mut Context<Self>,
    ) {
        if let Ok(task) = self.board.task_mut(task_id) {
            task.worktrees.retain(|worktree| worktree != path);
        }
        self.board_changed(cx);
    }

    /// Tasks the given arena is currently assigned to (by canonical path).
    fn tasks_containing_arena(&self, arena_index: usize, cx: &App) -> Vec<Uuid> {
        let Some(path) = self.arena_canonical_path(arena_index, cx) else {
            return Vec::new();
        };
        self.board
            .active_tasks()
            .filter(|task| {
                task.worktrees.iter().any(|worktree| {
                    std::fs::canonicalize(worktree)
                        .unwrap_or_else(|_| worktree.clone())
                        == path
                })
            })
            .map(|task| task.id)
            .collect()
    }

    fn deploy_task_context_menu(
        &mut self,
        task_id: Uuid,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let this = cx.entity();
        self.badge_menu.take();
        let statuses: Vec<String> = self
            .board
            .statuses
            .iter()
            .map(|status| status.name.clone())
            .collect();
        let current_status = self
            .board
            .tasks
            .iter()
            .find(|task| task.id == task_id)
            .and_then(|task| task.status.clone());
        let context_menu = ContextMenu::build(window, cx, |menu, window, _| {
            let status_this = this.clone();
            menu.when(!statuses.is_empty(), |menu| {
                menu.submenu("Status", move |menu, window, _| {
                    let options = std::iter::once(None).chain(statuses.iter().cloned().map(Some));
                    options.fold(menu, |menu, option| {
                        let label = option.clone().unwrap_or_else(|| "No Status".to_string());
                        let toggled = option == current_status;
                        menu.toggleable_entry(
                            label,
                            toggled,
                            IconPosition::Start,
                            None,
                            window.handler_for(&status_this, move |this, _, cx| {
                                this.set_task_status(task_id, option.clone(), cx);
                            }),
                        )
                    })
                })
                .separator()
            })
            .entry(
                "Rename…",
                None,
                window.handler_for(&this, move |this, window, cx| {
                    this.start_rename_task(task_id, window, cx);
                }),
            )
            .entry(
                "Add Issue…",
                None,
                window.handler_for(&this, move |this, window, cx| {
                    this.start_add_issue(task_id, window, cx);
                }),
            )
            .entry(
                "Move Up",
                None,
                window.handler_for(&this, move |this, _window, cx| {
                    this.move_task(task_id, true, cx);
                }),
            )
            .entry(
                "Move Down",
                None,
                window.handler_for(&this, move |this, _window, cx| {
                    this.move_task(task_id, false, cx);
                }),
            )
            .separator()
            .entry(
                "Archive",
                None,
                window.handler_for(&this, move |this, _window, cx| {
                    this.archive_task(task_id, cx);
                }),
            )
        });
        window.focus(&context_menu.focus_handle(cx), cx);
        let subscription =
            cx.subscribe_in(&context_menu, window, |this, _, _: &DismissEvent, _, cx| {
                this.context_menu.take();
                cx.notify();
            });
        self.context_menu = Some((context_menu, position, subscription));
        cx.notify();
    }

    /// Moves a To do item between its group, Stale and Off task.
    fn deploy_todo_item_menu(
        &mut self,
        todo_id: u64,
        aside: bool,
        stale: bool,
        position: Point<Pixels>,
        view: WeakEntity<inbox_todo_view::InboxTodoView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let this = cx.entity();
        self.badge_menu.take();
        let withdrawable = self.inbox_todos.read(cx).item(todo_id).is_some_and(|item| {
            item.kind == InboxTodoKind::Proposal
                && item.state == TodoState::Requested
        });
        let context_menu = ContextMenu::build(window, cx, |menu, window, _| {
            let menu = if withdrawable {
                let view = view.clone();
                menu.entry(
                    "Withdraw Request",
                    None,
                    window.handler_for(&this, move |this, _window, cx| {
                        let result = this
                            .inbox_todos
                            .update(cx, |todos, cx| todos.withdraw(todo_id, cx));
                        if let Err(error) = result {
                            view.update(cx, |view, cx| view.set_error(Some(format!("{error:#}")), cx))
                                .log_err();
                        }
                    }),
                )
            } else {
                menu
            };
            let menu = if stale {
                let view = view.clone();
                menu.entry(
                    "Back to Pick",
                    None,
                    window.handler_for(&this, move |this, _window, cx| {
                        let result = this
                            .inbox_todos
                            .update(cx, |todos, cx| todos.keep(todo_id, cx));
                        if let Err(error) = result {
                            view.update(cx, |view, cx| view.set_error(Some(format!("{error:#}")), cx))
                                .log_err();
                        }
                    }),
                )
            } else {
                menu
            };
            menu.entry(
                if aside { "Back to Task" } else { "Move to Off Task" },
                None,
                window.handler_for(&this, move |this, _window, cx| {
                    let result = this
                        .inbox_todos
                        .update(cx, |todos, cx| todos.set_aside(todo_id, !aside, cx));
                    if let Err(error) = result {
                        view.update(cx, |view, cx| view.set_error(Some(format!("{error:#}")), cx))
                            .log_err();
                    }
                }),
            )
        });
        window.focus(&context_menu.focus_handle(cx), cx);
        let subscription =
            cx.subscribe_in(&context_menu, window, |this, _, _: &DismissEvent, _, cx| {
                this.context_menu.take();
                cx.notify();
            });
        self.context_menu = Some((context_menu, position, subscription));
        cx.notify();
    }

    fn deploy_issue_context_menu(
        &mut self,
        task_id: Uuid,
        reference: board::IssueRef,
        url: Option<String>,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let this = cx.entity();
        self.badge_menu.take();
        let context_menu = ContextMenu::build(window, cx, |menu, window, _| {
            let menu = if let Some(url) = url {
                menu.entry(
                    "Open in Browser",
                    None,
                    window.handler_for(&this, move |_this, _window, cx| {
                        cx.open_url(&url);
                    }),
                )
            } else {
                menu
            };
            menu.entry(
                "Remove from Task",
                None,
                window.handler_for(&this, move |this, _window, cx| {
                    this.remove_issue_from_task(task_id, &reference, cx);
                }),
            )
        });
        window.focus(&context_menu.focus_handle(cx), cx);
        let subscription =
            cx.subscribe_in(&context_menu, window, |this, _, _: &DismissEvent, _, cx| {
                this.context_menu.take();
                cx.notify();
            });
        self.context_menu = Some((context_menu, position, subscription));
        cx.notify();
    }

    fn deploy_pr_context_menu(
        &mut self,
        url: String,
        manual_link: Option<(Uuid, board::PrRef)>,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let this = cx.entity();
        self.badge_menu.take();
        let context_menu = ContextMenu::build(window, cx, |menu, window, _| {
            let menu = menu.entry(
                "Open in Browser",
                None,
                window.handler_for(&this, move |_this, _window, cx| {
                    cx.open_url(&url);
                }),
            );
            match manual_link {
                Some((task_id, reference)) => menu.entry(
                    "Remove from Task",
                    None,
                    window.handler_for(&this, move |this, _window, cx| {
                        this.remove_pr_from_task(task_id, &reference, cx);
                    }),
                ),
                None => menu,
            }
        });
        window.focus(&context_menu.focus_handle(cx), cx);
        let subscription =
            cx.subscribe_in(&context_menu, window, |this, _, _: &DismissEvent, _, cx| {
                this.context_menu.take();
                cx.notify();
            });
        self.context_menu = Some((context_menu, position, subscription));
        cx.notify();
    }

    fn deploy_worktree_context_menu(
        &mut self,
        task_id: Uuid,
        path: PathBuf,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let this = cx.entity();
        self.badge_menu.take();
        let context_menu = ContextMenu::build(window, cx, |menu, window, _| {
            menu.entry(
                "Remove from Task",
                None,
                window.handler_for(&this, move |this, _window, cx| {
                    this.remove_worktree_from_task(task_id, &path, cx);
                }),
            )
        });
        window.focus(&context_menu.focus_handle(cx), cx);
        let subscription =
            cx.subscribe_in(&context_menu, window, |this, _, _: &DismissEvent, _, cx| {
                this.context_menu.take();
                cx.notify();
            });
        self.context_menu = Some((context_menu, position, subscription));
        cx.notify();
    }

    /// Fetch title/state/url for board issues via `gh` / the Backlog API. With
    /// `refresh_all`, already-cached entries are refreshed too (used at
    /// startup so cached states don't go stale forever); otherwise only
    /// unfetched issues are looked up.
    fn fetch_issue_metadata(&mut self, refresh_all: bool, cx: &mut Context<Self>) {
        let mut pending: Vec<board::IssueRef> = Vec::new();
        for task in self.board.tasks.iter().filter(|task| !task.archived) {
            for issue in &task.issues {
                let provider_available = match issue.reference {
                    board::IssueRef::GitHub { .. } => self.gh_available,
                    board::IssueRef::Backlog { .. } => self.backlog.is_some(),
                };
                if !provider_available {
                    continue;
                }
                if !refresh_all && issue.title.is_some() && issue.url.is_some() {
                    continue;
                }
                if !pending.contains(&issue.reference) {
                    pending.push(issue.reference.clone());
                }
            }
        }
        if pending.is_empty() {
            return;
        }

        let backlog = self.backlog.clone();
        self._issue_fetch_task = Some(cx.spawn(async move |this, cx| {
            let results = cx
                .background_executor()
                .spawn(async move {
                    futures::future::join_all(pending.into_iter().map(|reference| async {
                        let metadata = fetch_issue_metadata_for(&reference, backlog.as_ref()).await;
                        (reference, metadata)
                    }))
                    .await
                })
                .await;
            this.update(cx, |this, cx| {
                for failure in this.apply_issue_metadata(results, cx) {
                    log::warn!("{failure}");
                }
            })
            .ok();
        }));
    }

    /// `agentium backlog login`: checks `api_key` against the space, keeps it
    /// in the Keychain and fetches Backlog issues and PRs with it from then on.
    /// Returns the name of the user the key belongs to.
    pub fn backlog_login(
        &mut self,
        space: &str,
        api_key: String,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<String>> {
        let space_host = match backlog::normalize_space_host(space) {
            Ok(space_host) => space_host,
            Err(error) => return Task::ready(Err(error)),
        };
        let client = backlog::BacklogClient::new(
            cx.http_client(),
            backlog::BacklogCredentials {
                space_host,
                api_key,
            },
        );
        cx.spawn(async move |this, cx| {
            let user = client
                .own_user()
                .await
                .with_context(|| format!("cannot sign in to {}", client.space_host()))?;
            let write = this.update(cx, |_, cx| {
                let credentials = client.credentials();
                cx.write_credentials(
                    backlog::CREDENTIALS_URL,
                    &credentials.space_host,
                    credentials.api_key.as_bytes(),
                )
            })?;
            write.await?;
            let user_name = user.name.unwrap_or_else(|| user.id.to_string());
            this.update(cx, |this, cx| {
                this.set_backlog(Some(client), Some(user.id), cx)
            })?;
            Ok(user_name)
        })
    }

    /// `agentium backlog logout`: removes the API key from the Keychain and
    /// stops fetching Backlog issues and PRs.
    pub fn backlog_logout(&mut self, cx: &mut Context<Self>) -> Task<anyhow::Result<()>> {
        let read = cx.read_credentials(backlog::CREDENTIALS_URL);
        cx.spawn(async move |this, cx| {
            // Deleting an absent item fails, and logging out twice is not an error.
            if read.await?.is_some() {
                this.update(cx, |_, cx| cx.delete_credentials(backlog::CREDENTIALS_URL))?
                    .await?;
            }
            this.update(cx, |this, cx| this.set_backlog(None, None, cx))?;
            Ok(())
        })
    }

    fn set_backlog(
        &mut self,
        client: Option<backlog::BacklogClient>,
        viewer_id: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        // Looked up with the previous key, which may belong to another user or
        // another space where the same issue keys name other issues.
        self.backlog_issue_ids.clear();
        self.failed_backlog_issue_keys.clear();
        self.backlog_viewer_ids.clear();
        if let (Some(client), Some(viewer_id)) = (&client, viewer_id) {
            self.backlog_viewer_ids
                .insert(client.space_host().to_string(), viewer_id);
        }
        self.backlog = client;
        if self.backlog.is_some() {
            if self._pr_poll_task.is_none() && !self.pr_polling_timed_out {
                self.start_pr_polling(cx);
            } else if let Some(entity_id) = self.active_arena().map(|arena| arena.entity_id()) {
                self.fetch_pr_for_arena(entity_id, cx);
            }
            self.fetch_issue_metadata(true, cx);
        }
        cx.notify();
    }

    /// Registers resolved Backlog ids and merges title/state/url into every
    /// board issue matching each fetched reference, persisting on change.
    /// Returns one message per issue whose fetch errored (no board mutation
    /// happens for those), so callers can surface them (a `log::warn!` here;
    /// `task_info --update`'s `warnings`).
    fn apply_issue_metadata(
        &mut self,
        results: Vec<(board::IssueRef, anyhow::Result<IssueMetadata>)>,
        cx: &mut Context<Self>,
    ) -> Vec<String> {
        let mut changed = false;
        let mut failures = Vec::new();
        for (reference, metadata) in results {
            let metadata = match metadata {
                Ok(metadata) => metadata,
                Err(error) => {
                    failures.push(format!(
                        "failed to fetch issue {}: {error:#}",
                        reference.short_label()
                    ));
                    continue;
                }
            };
            if let (board::IssueRef::Backlog { issue_key }, Some(id)) =
                (&reference, metadata.backlog_id)
            {
                self.backlog_issue_ids.insert(issue_key.clone(), id);
                self.failed_backlog_issue_keys.remove(issue_key);
            }
            if self.board.merge_issue_metadata(
                &reference,
                metadata.title.as_deref(),
                metadata.state.as_deref(),
                metadata.url.as_deref(),
            ) {
                changed = true;
            }
        }
        if changed {
            self.persist_board(cx);
            cx.notify();
        }
        failures
    }

    fn handle_terminal_title_state(
        &mut self,
        item_id: EntityId,
        shell_pid: u32,
        state: TitleState,
        cx: &mut Context<Self>,
    ) {
        let session_id = self
            .session_state
            .pid_to_session_id
            .borrow()
            .get(&shell_pid)
            .cloned();
        let changed = match session_id {
            // A hook-registered Claude session owns the terminal; its title
            // spinner only overrides the hook state to Running.
            Some(session_id) => {
                let dropped_title_entry = self.title_driven_states.remove(&shell_pid).is_some();
                let busy = state == TitleState::Busy;
                let session_changed = match self.claude_sessions.get_mut(&session_id) {
                    Some(session) if session.title_busy != busy => {
                        session.title_busy = busy;
                        true
                    }
                    _ => false,
                };
                dropped_title_entry || session_changed
            }
            None => {
                let previous = self.title_driven_states.get(&shell_pid).copied();
                match next_title_driven_state(previous, state) {
                    Some(next) => self.title_driven_states.insert(shell_pid, next) != Some(next),
                    None => self.title_driven_states.remove(&shell_pid).is_some(),
                }
            }
        };
        if changed {
            self.sync_session_derived_state();
            self.notify_all_panes(cx);
            // Here rather than only in `render`: a window in the background
            // may not render, and that is when the notification matters.
            self.sync_inbox_completions(cx);
            cx.notify();
        }
        if (state == TitleState::Empty
            || (state == TitleState::Idle
                && self.title_driven_states.get(&shell_pid) == Some(&ClaudeSessionState::Completed)))
            && let Some(info) = self.session_state.terminal_pid_cache.borrow_mut().get_mut(&item_id)
        {
            info.agent_submitted = false;
        }
    }

    fn clear_session_for_shell_pid(&mut self, shell_pid: u32, cx: &mut Context<Self>) {
        let mut changed = false;
        for session in self.claude_sessions.values_mut() {
            if session.state == ClaudeSessionState::Completed
                && session.ancestor_pids.contains(&shell_pid)
            {
                session.state = ClaudeSessionState::Idle;
                changed = true;
            }
        }
        if let Some(state) = self.title_driven_states.get_mut(&shell_pid) {
            if *state == ClaudeSessionState::Completed {
                *state = ClaudeSessionState::Idle;
                changed = true;
            }
        }
        if changed {
            self.sync_session_derived_state();
            self.notify_all_panes(cx);
            cx.notify();
        }
    }

    pub fn update_claude_model(&mut self, session_id: String, model: String, cx: &mut Context<Self>) {
        if self.claude_models.get(&session_id) != Some(&model) {
            self.claude_models.insert(session_id, model);
            cx.notify();
        }
    }

    pub fn update_rate_limits(
        &mut self,
        five_hour_used_pct: f32,
        five_hour_resets_at: i64,
        seven_day_used_pct: f32,
        seven_day_resets_at: i64,
        cx: &mut Context<Self>,
    ) {
        self.rate_limits = Some(RateLimits {
            five_hour: RateLimitEntry {
                used_pct: five_hour_used_pct,
                resets_at: five_hour_resets_at,
            },
            seven_day: RateLimitEntry {
                used_pct: seven_day_used_pct,
                resets_at: seven_day_resets_at,
            },
            received_at: Instant::now(),
        });

        self.refresh_rate_limits(cx);
    }

    fn refresh_rate_limits(&mut self, cx: &mut Context<Self>) {
        self._rate_limits_refresh_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_secs(30))
                    .await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        }));

        cx.notify();
    }

    fn notify_all_panes(&self, cx: &mut Context<Self>) {
        let panes: Vec<_> = self
            .arenas
            .iter()
            .flat_map(|ws| ws.read(cx).center.panes().into_iter().cloned())
            .collect();
        for pane in panes {
            pane.update(cx, |_: &mut Pane, cx| cx.notify());
        }
    }


    fn collect_terminal_infos_for_state(
        &self,
        arena_entity: &Entity<Arena>,
        state: ClaudeSessionState,
        pids: &HashSet<u32>,
        cx: &App,
    ) -> Vec<BadgeEntryInfo> {
        let arena = arena_entity.read(cx);
        let mut infos = Vec::new();
        for pane in arena.center.panes() {
            for tv in pane.read(cx).items_of_type::<TerminalView>() {
                let pid = tv
                    .read(cx)
                    .terminal()
                    .read(cx)
                    .pid_getter()
                    .map(|g| g.fallback_pid().as_u32());
                let pid = match pid {
                    Some(p) if pids.contains(&p) => p,
                    _ => continue,
                };
                let (primary, secondary, notify_on_completion) = self
                    .claude_sessions
                    .iter()
                    .find(|(_, s)| {
                        s.effective_state() == state
                            && s.ancestor_pids.contains(&pid)
                    })
                    .map(|(session_id, session)| {
                        (
                            session.user_prompt.clone(),
                            session.status_message.clone(),
                            !is_agent_message(&session.user_prompt)
                                && !self.is_coordinator_session(session_id, cx),
                        )
                    })
                    .or_else(|| {
                        let native = self.session_state.native_codex.borrow();
                        let source = native.get(&tv.entity_id())?.state().source?;
                        let title = source
                            .request
                            .lines()
                            .find(|line| !line.starts_with("[from:") && !line.trim().is_empty())?;
                        let detail = source.response.lines().next().unwrap_or_default();
                        Some((
                            title.chars().take(160).collect(),
                            detail.chars().take(200).collect(),
                            !is_agent_message(&source.request),
                        ))
                    })
                    .unwrap_or_else(|| {
                        let title = tv.read(cx).terminal().read(cx).breadcrumb_text.clone();
                        let notify = self.session_state.terminal_pid_cache.borrow()
                            .get(&tv.entity_id())
                            .is_none_or(|info| !info.agent_submitted);
                        (title, String::new(), notify)
                    });
                infos.push(BadgeEntryInfo {
                    pane: pane.clone(),
                    item: Box::new(tv),
                    primary,
                    secondary,
                    notify_on_completion,
                });
            }
        }
        let codex_state = match state {
            ClaudeSessionState::Completed => codex_acp_view::CodexAcpState::Completed,
            ClaudeSessionState::WaitingPermission => codex_acp_view::CodexAcpState::Permission,
            ClaudeSessionState::Running => codex_acp_view::CodexAcpState::Running,
            ClaudeSessionState::Idle => codex_acp_view::CodexAcpState::Idle,
        };
        infos.extend(codex_badge_entries(arena, codex_state, cx));
        infos
    }

    fn collect_ready_terminal_infos(
        &self,
        arena_entity: &Entity<Arena>,
        cx: &App,
    ) -> Vec<BadgeEntryInfo> {
        let pids = self.session_state.ready_shell_pids.borrow().clone();
        self.collect_terminal_infos_for_state(
            arena_entity,
            ClaudeSessionState::Completed,
            &pids,
            cx,
        )
    }

    fn collect_permission_terminal_infos(
        &self,
        arena_entity: &Entity<Arena>,
        cx: &App,
    ) -> Vec<BadgeEntryInfo> {
        let pids = self.session_state.permission_shell_pids.borrow().clone();
        self.collect_terminal_infos_for_state(
            arena_entity,
            ClaudeSessionState::WaitingPermission,
            &pids,
            cx,
        )
    }

    fn collect_running_terminal_infos(
        &self,
        arena_entity: &Entity<Arena>,
        cx: &App,
    ) -> Vec<BadgeEntryInfo> {
        let running = self.session_state.running_shell_pids.borrow();
        let permission = self.session_state.permission_shell_pids.borrow();
        let pids: HashSet<u32> = running.difference(&permission).copied().collect();
        self.collect_terminal_infos_for_state(
            arena_entity,
            ClaudeSessionState::Running,
            &pids,
            cx,
        )
    }

    fn collect_busy_terminal_infos(
        &self,
        arena_entity: &Entity<Arena>,
        cx: &App,
    ) -> Vec<BadgeEntryInfo> {
        struct Candidate {
            live_pid: u32,
            pane: Entity<Pane>,
            terminal_view: Entity<TerminalView>,
        }
        let claude_pids = self.session_state.pid_to_session_id.borrow();
        let arena = arena_entity.read(cx);
        let mut candidates: Vec<Candidate> = Vec::new();
        for pane in arena.center.panes() {
            for tv in pane.read(cx).items_of_type::<TerminalView>() {
                let terminal = tv.read(cx).terminal().read(cx);
                let Some(getter) = terminal.pid_getter() else {
                    continue;
                };
                let shell_pid = getter.fallback_pid().as_u32();
                // A title-driven entry settles at Idle instead of being removed,
                // including for non-agent programs whose title once spun.
                if claude_pids.contains_key(&shell_pid)
                    || self
                        .title_driven_states
                        .get(&shell_pid)
                        .is_some_and(|state| *state != ClaudeSessionState::Idle)
                {
                    continue;
                }
                if let Some(live_pid) = terminal.pid() {
                    candidates.push(Candidate {
                        live_pid: live_pid.as_u32(),
                        pane: pane.clone(),
                        terminal_view: tv.clone(),
                    });
                }
            }
        }
        drop(claude_pids);
        if candidates.is_empty() {
            return Vec::new();
        }

        let pids: Vec<sysinfo::Pid> = candidates
            .iter()
            .map(|c| sysinfo::Pid::from_u32(c.live_pid))
            .collect();
        let mut system = self.sysinfo_system.borrow_mut();
        system.refresh_processes_specifics(
            sysinfo::ProcessesToUpdate::Some(&pids),
            true,
            ProcessRefreshKind::nothing().with_cmd(UpdateKind::Always),
        );

        let mut infos = Vec::new();
        for c in candidates {
            let Some(process) = system.process(sysinfo::Pid::from_u32(c.live_pid)) else {
                continue;
            };
            let Some(name) = argv0_name(process) else {
                continue;
            };
            if is_agent_process_name(name) || is_shell_process_name(name) {
                continue;
            }
            infos.push(BadgeEntryInfo {
                pane: c.pane,
                item: Box::new(c.terminal_view),
                primary: name.to_owned(),
                secondary: format!("PID {}", c.live_pid),
                notify_on_completion: false,
            });
        }
        infos
    }

    fn deploy_badge_menu(
        &mut self,
        arena_index: usize,
        terminal_infos: Vec<BadgeEntryInfo>,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entries = terminal_infos
            .into_iter()
            .map(|info| (arena_index, info))
            .collect();
        self.deploy_badge_menu_across_arenas(entries, position, window, cx);
    }

    fn deploy_badge_menu_across_arenas(
        &mut self,
        entries: Vec<(usize, BadgeEntryInfo)>,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let this = cx.entity();
        self.context_menu.take();
        let context_menu = ContextMenu::build(window, cx, |mut menu, window, _cx| {
            for (arena_index, info) in entries {
                let pane = info.pane.clone();
                let item = info.item.clone();
                let primary_label = prompt_label(&info.primary);
                let secondary_label = truncate_for_menu(&info.secondary);

                menu = menu.custom_entry(
                    move |_window, cx| {
                        let colors = cx.theme().colors();
                        v_flex()
                            .w_full()
                            .overflow_hidden()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::BOLD)
                                    .truncate()
                                    .child(primary_label.clone()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(colors.text_muted)
                                    .truncate()
                                    .child(secondary_label.clone()),
                            )
                            .into_any_element()
                    },
                    window.handler_for(&this, move |this, window, cx| {
                        this.navigate_to_item(arena_index, &pane, item.as_ref(), window, cx);
                    }),
                );
            }
            menu
        });
        window.focus(&context_menu.focus_handle(cx), cx);
        let subscription =
            cx.subscribe_in(&context_menu, window, |this, _, _: &DismissEvent, _, cx| {
                this.badge_menu.take();
                cx.notify();
            });
        self.badge_menu = Some((context_menu, position, subscription));
        cx.notify();
    }

    fn navigate_to_item(
        &mut self,
        arena_index: usize,
        target_pane: &Entity<Pane>,
        item: &dyn workspace::ItemHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.switch_arena(arena_index, window, cx);

        if let Some(arena) = self.arenas.get(arena_index) {
            if let Some(zoomed_view) = arena
                .read(cx)
                .zoomed_pane
                .as_ref()
                .and_then(|z| z.upgrade())
            {
                if zoomed_view.entity_id() != target_pane.entity_id() {
                    if let Ok(zoomed_pane) = zoomed_view.downcast::<Pane>() {
                        zoomed_pane.update(cx, |pane, cx| {
                            pane.zoom_out(&ZoomOut, window, cx);
                        });
                    }
                }
            }
        }

        window.focus(&target_pane.focus_handle(cx), cx);
        let item_index = target_pane
            .read(cx)
            .index_for_item(item);
        if let Some(index) = item_index {
            target_pane.update(cx, |pane, cx| {
                pane.activate_item(index, true, true, window, cx);
            });
        }

        if let Some(terminal_view) = item.act_as::<TerminalView>(cx) {
            let shell_pid = terminal_view.read(cx).terminal().read(cx).pid_getter()
                .map(|getter| getter.fallback_pid().as_u32());
            if let Some(pid) = shell_pid { self.clear_session_for_shell_pid(pid, cx); }
        }
        if let Some(view) = item.act_as::<codex_acp_view::CodexAcpView>(cx) {
            view.update(cx, |view, cx| view.acknowledge(cx));
        }
        item.item_focus_handle(cx).focus(window, cx);
    }
}

fn codex_badge_entries(
    arena: &Arena,
    state: codex_acp_view::CodexAcpState,
    cx: &App,
) -> Vec<BadgeEntryInfo> {
    let mut entries = Vec::new();
    for pane in arena.center.panes() {
        for view in pane
            .read(cx)
            .items_of_type::<codex_acp_view::CodexAcpView>()
        {
            if view.read(cx).state() == state {
                entries.push(BadgeEntryInfo {
                    pane: pane.clone(),
                    primary: workspace::Item::tab_content_text(view.read(cx), 0, cx).to_string(),
                    secondary: "Codex (ACP)".to_owned(),
                    // The ACP conversation owns its pop-ups and their View action.
                    notify_on_completion: false,
                    item: Box::new(view),
                });
            }
        }
    }
    entries
}

fn truncate_for_menu(text: &str) -> String {
    let mut lines = content_lines(text);
    let Some(line) = lines.next() else {
        return String::new();
    };
    let end = line
        .char_indices()
        .find_map(|(index, character)| match character {
            '\u{3002}' => Some(index + character.len_utf8()),
            _ if index >= 100 => Some(index),
            _ => None,
        })
        .unwrap_or(line.len());
    if end < line.len() || lines.next().is_some() {
        format!("{} \u{2026}", &line[..end])
    } else {
        line.to_string()
    }
}

fn prompt_label(prompt: &str) -> String {
    let label = truncate_for_menu(prompt);
    if label.is_empty() {
        "(no prompt)".to_string()
    } else {
        label
    }
}

fn render_arena_pill(
    id: impl Into<ElementId>,
    count: usize,
    bg_color: Hsla,
    text_color: Hsla,
) -> Stateful<Div> {
    div()
        .id(id)
        .px_1p5()
        .rounded_full()
        .bg(bg_color)
        .text_color(text_color)
        .text_xs()
        .line_height(relative(1.4))
        .child(format!("{count}"))
}

const BADGE_TOOLTIP_MAX_ENTRIES: usize = 10;

fn render_badge_tooltip(entries: &[BadgeEntryInfo], cx: &App) -> AnyElement {
    let colors = cx.theme().colors();
    let shown = entries.len().min(BADGE_TOOLTIP_MAX_ENTRIES);
    let hidden = entries.len() - shown;
    let mut column = v_flex().gap_1();
    for entry in &entries[..shown] {
        let primary = prompt_label(&entry.primary);
        let secondary = truncate_for_menu(&entry.secondary);
        column = column.child(
            v_flex()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::BOLD)
                        .child(primary),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(colors.text_muted)
                        .child(secondary),
                ),
        );
    }
    if hidden > 0 {
        column = column.child(
            div()
                .text_xs()
                .text_color(colors.text_muted)
                .child(format!("+{hidden} more")),
        );
    }
    column.into_any_element()
}

fn format_resets_in(resets_at: i64) -> String {
    if resets_at <= 0 {
        return "Unknown".to_string();
    }
    let now = chrono::Local::now().timestamp();
    let remaining = resets_at - now;
    if remaining <= 0 {
        return "Session reset".to_string();
    }
    let hours = remaining / 3600;
    let minutes = (remaining % 3600) / 60;
    if hours > 0 {
        format!("Resets in {}h {}m", hours, minutes)
    } else {
        format!("Resets in {}m", minutes)
    }
}

fn format_resets_at_day(resets_at: i64) -> String {
    use chrono::{Local, TimeZone};
    if resets_at <= 0 {
        return "Unknown".to_string();
    }
    let now = chrono::Local::now().timestamp();
    if resets_at <= now {
        return "Weekly reset".to_string();
    }
    if resets_at - now < 24 * 3600 {
        return format_resets_in(resets_at);
    }
    let Some(dt) = Local.timestamp_opt(resets_at, 0).single() else {
        return "Unknown".to_string();
    };
    dt.format("Resets %a %-H:%M").to_string()
}

fn render_rate_limit_row(
    label: &str,
    used_pct: f32,
    resets_at: i64,
    reset_text: &str,
    cx: &App,
) -> impl IntoElement {
    let colors = cx.theme().colors();
    let now = chrono::Local::now().timestamp();
    let expired = resets_at > 0 && resets_at <= now;
    let status = cx.theme().status();
    let fg_color = if used_pct >= 90.0 {
        status.error
    } else if used_pct >= 70.0 {
        status.warning
    } else {
        status.info
    };
    v_flex()
        .id(SharedString::from(format!("rate-limit-row-{label}")))
        .px_1()
        .gap_0p5()
        .child(
            h_flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_xs()
                        .text_color(colors.text_muted)
                        .child(label.to_string()),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(colors.text_muted)
                        .child(reset_text.to_string()),
                ),
        )
        .when(!expired, |row| {
            row.child(
                ui::ProgressBar::new(
                    SharedString::from(format!("rate-limit-{label}")),
                    used_pct,
                    100.0,
                    cx,
                )
                .bg_color(colors.border)
                .fg_color(fg_color),
            )
            .tooltip(Tooltip::text(format!("{:.0}%", used_pct)))
        })
}

fn repo_name_from_url(url: &str) -> Option<&str> {
    let path = url
        .strip_suffix(".git")
        .unwrap_or(url)
        .trim_end_matches('/');
    path.rsplit('/').next()
        .or_else(|| path.rsplit(':').next())
        .filter(|name| !name.is_empty())
}

fn render_pr_tooltip(
    pr: &PrInfo,
    ci: Option<&CiInfo>,
    branch: Option<&str>,
    cx: &App,
) -> AnyElement {
    let colors = cx.theme().colors();
    let status_colors = cx.theme().status();

    let mut content = v_flex().gap_1().max_w_96();

    let (status_label, pr_icon, pill_bg): (SharedString, IconName, Hsla) = match pr.status {
        PrStatus::Draft => ("Draft".into(), IconName::GitPullRequest, colors.text_muted),
        PrStatus::Open => ("Open".into(), IconName::GitPullRequest, status_colors.success),
        PrStatus::Merged => (
            "Merged".into(),
            IconName::GitGraph,
            hsla(286.0 / 360.0, 0.51, 0.64, 1.0),
        ),
        PrStatus::Closed => (
            "Closed".into(),
            IconName::GitPullRequestClosed,
            status_colors.error,
        ),
        PrStatus::Conflicted => (
            "Conflicted".into(),
            IconName::GitMergeConflict,
            status_colors.warning,
        ),
    };

    let pill_bg_dark = Hsla { l: (pill_bg.l * 0.65).min(0.4), ..pill_bg };
    let pill_text = gpui::white();
    let status_pill = h_flex()
        .flex_shrink_0()
        .gap_1()
        .items_center()
        .px_1p5()
        .py_0p5()
        .rounded_full()
        .bg(pill_bg_dark)
        .text_color(pill_text)
        .text_xs()
        .font_weight(FontWeight::SEMIBOLD)
        .child(Icon::new(pr_icon).size(IconSize::XSmall).color(Color::Custom(pill_text)))
        .child(status_label);

    let flow_label = match branch {
        Some(branch) if !pr.base_ref.is_empty() => Some(format!("{branch} → {}", pr.base_ref)),
        Some(branch) => Some(branch.to_string()),
        None if !pr.base_ref.is_empty() => Some(format!("→ {}", pr.base_ref)),
        None => None,
    };

    content = content
        .child(
            div()
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(colors.text)
                .child(format!("{} #{}", pr.title, pr.number)),
        )
        .child(
            h_flex()
                .gap_2()
                .items_center()
                .overflow_hidden()
                .child(status_pill)
                .when_some(flow_label, |d, label| {
                    d.child(
                        div()
                            .min_w_0()
                            .flex_shrink_1()
                            .truncate()
                            .text_xs()
                            .text_color(colors.text_muted)
                            .child(label),
                    )
                }),
        );

    if let Some(ci) = ci {
        if !ci.checks.is_empty() {
            // Sort: fail first, then pending, then pass, then skipping, then alphabetical.
            let mut sorted_checks: Vec<&CiCheckEntry> = ci.checks.iter().collect();
            sorted_checks.sort_by(|a, b| {
                ci_bucket_order(a.bucket.as_ref())
                    .cmp(&ci_bucket_order(b.bucket.as_ref()))
                    .then_with(|| a.name.as_ref().cmp(b.name.as_ref()))
            });

            let mut checks_list = v_flex().gap_0p5().pt_1();
            for check in sorted_checks {
                let (icon, color) = match check.bucket.as_ref() {
                    "pass" => (IconName::Check, status_colors.success),
                    "fail" => (IconName::Circle, status_colors.error),
                    "pending" => (IconName::Circle, status_colors.warning),
                    "skipping" => (IconName::Slash, colors.text_muted),
                    _ => (IconName::Circle, colors.text_muted),
                };
                let is_notable = matches!(check.bucket.as_ref(), "pass" | "fail");
                let text_color = if is_notable { colors.text } else { colors.text_muted };
                checks_list = checks_list.child(
                    h_flex()
                        .gap_1()
                        .items_center()
                        .child(
                            Icon::new(icon)
                                .size(IconSize::XSmall)
                                .color(Color::Custom(color)),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(text_color)
                                .child(check.name.clone()),
                        ),
                );
            }
            content = content.child(checks_list);
        }
    }

    content.into_any_element()
}

fn render_review_tooltip(
    reviews: &[ReviewEntry],
    head_sha: &str,
    cx: &App,
) -> AnyElement {
    let colors = cx.theme().colors();
    let status_colors = cx.theme().status();

    let mut content = v_flex().gap_0p5().max_w_96();

    // Sort: current-commit reviews first, then by state priority, then alphabetical.
    let mut sorted: Vec<&ReviewEntry> = reviews.iter().collect();
    sorted.sort_by(|a, b| {
        let a_current = a.commit_oid.as_ref() == head_sha;
        let b_current = b.commit_oid.as_ref() == head_sha;
        b_current
            .cmp(&a_current)
            .then_with(|| review_state_order(&a.state).cmp(&review_state_order(&b.state)))
            .then_with(|| a.user.as_ref().cmp(b.user.as_ref()))
    });

    for review in sorted {
        let is_current_commit = review.commit_oid.as_ref() == head_sha;

        let name_color = if is_current_commit {
            colors.text
        } else {
            colors.text_muted
        };

        let avatar_url = review.avatar_url.to_string();
        let relative_time = format_relative_time(&review.submitted_at);

        let mut row = h_flex().gap_1().items_center();

        if is_current_commit {
            let (icon, icon_color) = match review.state {
                ReviewState::Approved => (IconName::Check, status_colors.success),
                ReviewState::ChangesRequested => (IconName::XCircleFilled, status_colors.error),
                ReviewState::Commented => (IconName::Circle, status_colors.info),
                ReviewState::Dismissed => (IconName::Circle, colors.text_muted),
                ReviewState::Pending => (IconName::Circle, status_colors.warning),
            };
            row = row.child(
                Icon::new(icon)
                    .size(IconSize::XSmall)
                    .color(Color::Custom(icon_color)),
            );
        } else {
            row = row.child(div().size(IconSize::XSmall.rems()));
        }

        row = row
            .child(
                img(avatar_url)
                    .size(px(16.))
                    .rounded_full()
                    .flex_shrink_0()
                    .with_fallback(|| {
                        Icon::new(IconName::Person)
                            .size(IconSize::XSmall)
                            .color(Color::Muted)
                            .into_any_element()
                    }),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(name_color)
                    .child(review.user.clone()),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(colors.text_muted)
                    .child(relative_time),
            );

        content = content.child(row);
    }

    content.into_any_element()
}

fn review_state_order(state: &ReviewState) -> u8 {
    match state {
        ReviewState::Pending => 0,
        ReviewState::Commented => 1,
        ReviewState::Approved => 2,
        ReviewState::Dismissed => 3,
        ReviewState::ChangesRequested => 4,
    }
}

fn ci_bucket_order(bucket: &str) -> u8 {
    match bucket {
        "pending" => 0,
        "pass" => 1,
        "skipping" => 2,
        "fail" => 3,
        _ => 4,
    }
}

fn format_relative_time(iso: &str) -> String {
    let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(iso) else {
        return iso.to_string();
    };
    let now = chrono::Utc::now();
    let duration = now.signed_duration_since(parsed);

    let total_seconds = duration.num_seconds();
    if total_seconds < 0 {
        return iso.to_string();
    }

    let minutes = duration.num_minutes();
    let hours = duration.num_hours();
    let days = duration.num_days();

    if minutes < 1 {
        "just now".to_string()
    } else if minutes < 60 {
        format!("{}m ago", minutes)
    } else if hours < 24 {
        format!("{}h ago", hours)
    } else if days < 30 {
        format!("{}d ago", days)
    } else if days < 365 {
        format!("{}mo ago", days / 30)
    } else {
        format!("{}y ago", days / 365)
    }
}

pub fn remote_url_to_browser_url(url: &str) -> Option<String> {
    let url = url.strip_suffix(".git").unwrap_or(url).trim_end_matches('/');
    if url.starts_with("https://") || url.starts_with("http://") {
        Some(url.to_string())
    } else if let Some(rest) = url.strip_prefix("git@") {
        // git@github.com:owner/repo → https://github.com/owner/repo
        let browser_url = rest.replacen(':', "/", 1);
        Some(format!("https://{browser_url}"))
    } else {
        None
    }
}

/// Refresh with `ProcessRefreshKind::with_cmd(UpdateKind::Always)` first.
/// `process.name()` is captured once per PID and survives `exec`, so a shell
/// forked for `sbt` would keep reporting "zsh" after it becomes java; argv[0]
/// is re-read on every refresh.
fn argv0_name(process: &sysinfo::Process) -> Option<&str> {
    process
        .cmd()
        .first()
        .and_then(|arg0| Path::new(arg0).file_name())
        .and_then(|name| name.to_str())
}

/// A section heading in the Task Overview column: muted title followed by a
/// rule, matching the sidebar's Unassigned section.
fn overview_section_header(title: &'static str, colors: &theme::ThemeColors) -> impl IntoElement {
    h_flex()
        .pt_1()
        .pb_0p5()
        .gap_1()
        .items_center()
        .child(div().text_xs().text_color(colors.text_muted).child(title))
        .child(div().flex_1().h_px().bg(colors.border))
}

fn arena_agent_icon(
    is_codex_acp: bool,
    has_claude_session: bool,
    process_name: Option<&str>,
) -> Option<IconName> {
    if is_codex_acp {
        Some(IconName::AiOpenAi)
    } else if has_claude_session || process_name == Some("claude") {
        Some(IconName::AiClaude)
    } else if process_name == Some("codex") {
        Some(IconName::AiOpenAi)
    } else {
        None
    }
}

fn is_agent_process_name(name: &str) -> bool {
    matches!(name, "claude" | "codex")
}

fn is_shell_process_name(name: &str) -> bool {
    // Login shells are sometimes reported with a leading '-' (e.g. "-zsh").
    let stripped = name.strip_prefix('-').unwrap_or(name);
    matches!(
        stripped,
        "zsh" | "bash" | "fish" | "sh" | "dash" | "ksh" | "tcsh" | "csh" | "nu" | "pwsh" | "xonsh" | "elvish"
    )
}

// Not the theme's `terminal_ansi_magenta`: several themes map it to a blue
// indistinguishable from the Completed lane's accent.
fn inbox_decision_color() -> Hsla {
    rgb(0xb48ef2).into()
}

/// Fixed for the same reason as `inbox_decision_color`, and kept apart from
/// the In progress lane's `status.success` green.
fn inbox_todo_color() -> Hsla {
    rgb(0x55c4b8).into()
}

/// The one field of a tool call that says what it will touch, falling back to
/// the whole input for tools without one.
fn permission_summary(tool_input: &serde_json::Value) -> String {
    ["command", "file_path", "notebook_path", "url", "path", "pattern"]
        .iter()
        .find_map(|key| tool_input[key].as_str())
        .map(str::to_string)
        .unwrap_or_else(|| tool_input.to_string())
}

fn render_inbox_permission(
    permission: InboxPermissionRow,
    colors: &theme::ThemeColors,
    cx: &mut Context<AgentiumApp>,
) -> impl IntoElement {
    let permission_id = permission.id;
    let button = |label: &'static str, answer: InboxPermissionAnswer, cx: &mut Context<AgentiumApp>| {
        Button::new(
            SharedString::from(format!("inbox-permission-{permission_id}-{label}")),
            label,
        )
        .style(ButtonStyle::Subtle)
        .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
            cx.stop_propagation();
            this.answer_inbox_permission(permission_id, answer, cx);
        }))
    };
    v_flex()
        .gap_1()
        .pt_1()
        .child(
            h_flex()
                .gap_1()
                .text_xs()
                .child(
                    div()
                        .px_1()
                        .rounded_sm()
                        .border_1()
                        .border_color(colors.border)
                        .child(permission.tool_name),
                )
                .child(
                    div()
                        .font_buffer(cx)
                        .truncate()
                        .child(truncate_for_menu(&permission.summary)),
                ),
        )
        .child(
            h_flex()
                .gap_1()
                .justify_end()
                .child(button("Allow", InboxPermissionAnswer::Allow, cx))
                .when(permission.can_always_allow, |d| {
                    d.child(button("Always allow", InboxPermissionAnswer::AlwaysAllow, cx))
                })
                .child(button("Deny", InboxPermissionAnswer::Deny, cx)),
        )
}

const INBOX_QUESTIONS_FILE: &str = "inbox.json";
const INBOX_COMPLETIONS_FILE: &str = "inbox_completions.json";
const INBOX_TODOS_FILE: &str = "todo.json";
const INBOX_CONFIRMED_COMPLETION_TTL: chrono::TimeDelta = chrono::TimeDelta::hours(1);

fn load_inbox_file<T: serde::de::DeserializeOwned>(file_name: &str) -> Vec<T> {
    let path = paths::data_dir().join(file_name);
    match std::fs::read(&path) {
        Ok(content) => serde_json::from_slice(&content)
            .map_err(|error| anyhow::anyhow!("Failed to parse {}: {error}", path.display()))
            .log_err()
            .unwrap_or_default(),
        Err(_) => Vec::new(),
    }
}

fn write_inbox_file(file_name: &str, content: &[u8]) -> anyhow::Result<()> {
    write_file_atomically(&paths::data_dir().join(file_name), content)
}

/// The outcome of one file write, shareable between the writer and every
/// party that waits for it.
pub(crate) type WriteResult = Result<(), Arc<str>>;

/// Writes snapshots of one file in order. Each snapshot holds every earlier
/// change, so the last write's result says whether all of them reached disk:
/// a hub acknowledges a batch only after the To do items and answers it made
/// are on disk.
#[derive(Default)]
pub(crate) struct SerialWriter {
    last: Option<futures::future::Shared<Task<WriteResult>>>,
    /// The number of writes started.
    issued: u64,
    /// The number and failure of the last write that finished, set by the
    /// write itself: a `Shared` future only yields its output once polled.
    finished: Arc<parking_lot::Mutex<(u64, Option<Arc<str>>)>>,
}

impl SerialWriter {
    pub(crate) fn write(
        &mut self,
        path: PathBuf,
        content: anyhow::Result<Vec<u8>>,
        cx: &App,
    ) {
        use futures::FutureExt as _;
        let previous = self.last.take();
        self.issued += 1;
        let generation = self.issued;
        let finished = self.finished.clone();
        let task = cx.background_spawn(async move {
            if let Some(previous) = previous
                && let Err(error) = previous.await
            {
                log::debug!("the previous write of {} failed: {error}", path.display());
            }
            let result = content
                .and_then(|content| write_file_atomically(&path, &content))
                .map_err(|error| {
                    let message = format!("could not write {}: {error:#}", path.display());
                    log::error!("{message}");
                    Arc::<str>::from(message)
                });
            *finished.lock() = (generation, result.clone().err());
            result
        });
        self.last = Some(task.shared());
    }

    pub(crate) fn last(&self) -> Option<futures::future::Shared<Task<WriteResult>>> {
        self.last.clone()
    }

    /// The failure of the last write, once it finished. While a newer write
    /// is still running (a retry), an older failure is no longer the state.
    pub(crate) fn failure(&self) -> Option<Arc<str>> {
        let finished = self.finished.lock();
        if finished.0 == self.issued {
            finished.1.clone()
        } else {
            None
        }
    }
}

fn write_file_atomically(path: &Path, content: &[u8]) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temporary_path = path.with_extension("json.tmp");
    std::fs::write(&temporary_path, content)?;
    std::fs::rename(&temporary_path, &path)?;
    Ok(())
}

fn load_pr_session_db() -> HashMap<String, HashMap<String, PrSessionData>> {
    let db_path = paths::data_dir().join("pr.json");
    match std::fs::read_to_string(&db_path) {
        Ok(content) => serde_json::from_str(&content)
            .map_err(|error| anyhow::anyhow!("Failed to parse {}: {error}", db_path.display()))
            .log_err()
            .unwrap_or_default(),
        Err(_) => HashMap::new(),
    }
}

fn write_pr_session_db(
    db: &HashMap<String, HashMap<String, PrSessionData>>,
) -> anyhow::Result<()> {
    let db_path = paths::data_dir().join("pr.json");
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_path = db_path.with_extension("json.tmp");
    std::fs::write(&tmp_path, serde_json::to_string_pretty(db)?)?;
    std::fs::rename(&tmp_path, &db_path)?;
    Ok(())
}

/// Snapshot of the last-fetched PRs per worktree, keyed by canonical path, so
/// `agentium task info` can show arena PRs without a live app instance.
/// Written only by the app (single-writer, same rule as `board.json`).
pub fn load_pr_cache() -> HashMap<String, Vec<PrInfo>> {
    let path = paths::data_dir().join("pr_cache.json");
    match std::fs::read_to_string(&path) {
        Ok(content) => serde_json::from_str(&content)
            .map_err(|error| anyhow::anyhow!("Failed to parse {}: {error}", path.display()))
            .log_err()
            .unwrap_or_default(),
        Err(_) => HashMap::new(),
    }
}

pub fn write_pr_cache(cache: &HashMap<String, Vec<PrInfo>>) -> anyhow::Result<()> {
    let path = paths::data_dir().join("pr_cache.json");
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_path = path.with_extension("json.tmp");
    std::fs::write(&tmp_path, serde_json::to_string_pretty(cache)?)?;
    std::fs::rename(&tmp_path, &path)?;
    Ok(())
}

/// The tasks, of those containing a worktree, that record the viewer's own
/// PR found from its branch: the only one, or else those whose Backlog
/// issue key the branch or the PR title mentions. A worktree several tasks
/// share is often a checkout reused across them, so its PR is not assumed
/// to belong to all of them.
fn recording_targets(
    tasks: &[(Uuid, Vec<String>)],
    branch: Option<&str>,
    title: &str,
) -> Vec<Uuid> {
    if let [(task_id, _)] = tasks {
        return vec![*task_id];
    }
    tasks
        .iter()
        .filter(|(_, issue_keys)| {
            issue_keys.iter().any(|key| {
                branch.is_some_and(|branch| mentions_issue_key(branch, key))
                    || mentions_issue_key(title, key)
            })
        })
        .map(|(task_id, _)| *task_id)
        .collect()
}

/// Whether `text` contains `key` as a whole key: `BLG-1` is in
/// `fix/BLG-1-typo` but not in `BLG-12` or `XBLG-1`.
fn mentions_issue_key(text: &str, key: &str) -> bool {
    text.match_indices(key).any(|(start, _)| {
        let before = text[..start].chars().next_back();
        let after = text[start + key.len()..].chars().next();
        !before.is_some_and(|character| character.is_ascii_alphanumeric() || character == '_')
            && !after.is_some_and(|character| character.is_ascii_digit())
    })
}

/// `pr_ref_cache`, in a file of its own: `pr_cache.json`'s top level is
/// the worktree map that `agentium task info` reads without the app.
fn load_pr_ref_cache() -> HashMap<String, PrInfo> {
    let path = paths::data_dir().join("pr_refs.json");
    match std::fs::read_to_string(&path) {
        Ok(content) => serde_json::from_str(&content)
            .map_err(|error| anyhow::anyhow!("Failed to parse {}: {error}", path.display()))
            .log_err()
            .unwrap_or_default(),
        Err(_) => HashMap::new(),
    }
}

fn write_pr_ref_cache(cache: &HashMap<String, PrInfo>) -> anyhow::Result<()> {
    let path = paths::data_dir().join("pr_refs.json");
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_path = path.with_extension("json.tmp");
    std::fs::write(&tmp_path, serde_json::to_string_pretty(cache)?)?;
    std::fs::rename(&tmp_path, &path)?;
    Ok(())
}

/// The ids of every task with a `Live { arena_index }` row in
/// `task_worktrees`. Pure over the board cache so it can be unit tested
/// without an `AgentiumApp`.
fn tasks_sharing_arena(
    task_worktrees: &HashMap<Uuid, Vec<WorktreeRow>>,
    arena_index: usize,
) -> Vec<Uuid> {
    task_worktrees
        .iter()
        .filter(|(_, rows)| {
            rows.iter()
                .any(|row| matches!(row, WorktreeRow::Live { arena_index: index } if *index == arena_index))
        })
        .map(|(task_id, _)| *task_id)
        .collect()
}

/// Deduplicated Backlog issue keys and manually linked PR references across
/// `tasks`. Pure so it can be unit tested without an `AgentiumApp`; the order
/// of first occurrence is preserved, matching `contains`-guarded pushes.
fn task_fetch_inputs(
    tasks: &[&board::BoardTask],
    backlog_available: bool,
) -> (Vec<String>, Vec<board::PrRef>) {
    let mut task_issue_keys: Vec<String> = Vec::new();
    let mut task_pr_refs: Vec<board::PrRef> = Vec::new();
    for task in tasks {
        if backlog_available {
            for issue in &task.issues {
                if let board::IssueRef::Backlog { issue_key } = &issue.reference {
                    if !task_issue_keys.contains(issue_key) {
                        task_issue_keys.push(issue_key.clone());
                    }
                }
            }
        }
        for reference in &task.prs {
            if !task_pr_refs.contains(reference) {
                task_pr_refs.push(reference.clone());
            }
        }
    }
    (task_issue_keys, task_pr_refs)
}

/// Per-fetch inputs snapshotted on the main thread so the background fetch
/// never touches app state.
pub struct PrFetchContext {
    pub gh_available: bool,
    pub backlog: Option<backlog::BacklogClient>,
    // Backlog issue keys registered on tasks containing this arena.
    pub task_issue_keys: Vec<String>,
    // PRs manually linked (`agentium task add-pr`) on tasks containing this
    // arena; only those of the arena's own repository are fetched.
    pub task_pr_refs: Vec<board::PrRef>,
    pub known_issue_ids: HashMap<String, u64>,
    pub failed_issue_keys: HashSet<String>,
    // Who a PR found from the branch must be opened by to be recorded on the
    // task. A missing one is looked up during the fetch and handed back in
    // the outcome.
    pub github_viewer: Option<String>,
    pub backlog_viewer_ids: HashMap<String, u64>,
    // Last fetched values of merged `task_pr_refs`, served instead of
    // fetching them again.
    pub merged_prs: Vec<PrInfo>,
}

#[derive(Default)]
pub struct PrFetchOutcome {
    pub prs: Vec<PrInfo>,
    // Issue key -> id pairs resolved during this fetch, for the app-level cache.
    pub resolved_backlog_ids: Vec<(String, u64)>,
    // Keys Backlog reported as nonexistent, for the negative cache.
    pub failed_backlog_keys: Vec<String>,
    // Non-empty means part of this fetch failed to reach its provider, so
    // callers (task_info) must not treat an empty `prs` as "no PRs" and must
    // not overwrite a cached value with it. Polling's `apply_pr_fetch_result`
    // deliberately does not consult this (see §6 in the plan doc).
    pub failures: Vec<String>,
    pub branch: Option<String>,
    // Numbers of the PRs found from the branch rather than from
    // `task_pr_refs`, and of those the ones the viewer opened.
    pub branch_prs: Vec<u32>,
    pub own_branch_prs: Vec<u32>,
    // Viewer identities looked up during this fetch, for the app to keep.
    pub github_viewer: Option<String>,
    pub backlog_viewer: Option<(String, u64)>,
}

pub struct BacklogRemote {
    pub web_host: String,
    pub project: String,
    pub repo: String,
}

/// Whether a manually linked PR belongs to the repository at `remote_url`
/// (a git origin URL). Shared by the arena PR fetch, which uses it to pick
/// the task's linked PRs that concern the arena, and by the CLI, which refuses
/// to link a PR from a repository none of the task's worktrees point at.
pub fn pr_ref_matches_remote(reference: &board::PrRef, remote_url: &str) -> bool {
    match reference {
        board::PrRef::GitHub { repo, .. } => github_owner_repo_from_remote(remote_url)
            .is_some_and(|owner_repo| owner_repo.eq_ignore_ascii_case(repo)),
        board::PrRef::Backlog {
            web_host,
            project,
            repo,
            ..
        } => parse_backlog_remote(remote_url).is_some_and(|remote| {
            remote.web_host == *web_host && remote.project == *project && remote.repo == *repo
        }),
    }
}

/// `owner/repo` of a github.com origin in `https://`, `git@host:` or
/// `ssh://git@host/` form; `None` for any other host or path shape.
pub fn github_owner_repo_from_remote(remote_url: &str) -> Option<String> {
    let url = remote_url.trim().trim_end_matches('/');
    let url = url.strip_suffix(".git").unwrap_or(url);
    let host_and_path = if let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .or_else(|| url.strip_prefix("ssh://"))
    {
        rest.to_string()
    } else if let Some(rest) = url.strip_prefix("git@") {
        rest.replacen(':', "/", 1)
    } else {
        return None;
    };
    let (host, path) = host_and_path.split_once('/')?;
    // Drop a `user@` prefix and a `:port` suffix from the authority.
    let host = host.rsplit('@').next().unwrap_or(host);
    let host = host.split(':').next().unwrap_or(host);
    if !host.eq_ignore_ascii_case("github.com") {
        return None;
    }
    let mut segments = path.split('/').filter(|segment| !segment.is_empty());
    let owner = segments.next()?;
    let repo = segments.next()?;
    if segments.next().is_some() {
        return None;
    }
    Some(format!("{owner}/{repo}"))
}

pub fn parse_backlog_remote(url: &str) -> Option<BacklogRemote> {
    let url = url.trim();
    let (host, path) = if let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    {
        let (host, path) = rest.split_once('/')?;
        (host, path.strip_prefix("git/")?)
    } else if let Some(rest) = url.strip_prefix("ssh://") {
        let (host, path) = rest.split_once('/')?;
        let host = host.rsplit_once('@').map(|(_, host)| host).unwrap_or(host);
        (host, path)
    } else if let Some((user_host, path)) = url.split_once(':') {
        // scp-like syntax: nulab@nulab.git.backlog.jp:/PROJ/repo.git
        let host = user_host
            .rsplit_once('@')
            .map(|(_, host)| host)
            .unwrap_or(user_host);
        (host, path.trim_start_matches('/'))
    } else {
        return None;
    };

    if !host.ends_with(".backlog.jp") && !host.ends_with(".backlog.com") {
        return None;
    }
    // SSH remotes use a dedicated git host (nulab.git.backlog.jp); web URLs
    // live on the space host (nulab.backlog.jp).
    let web_host = host.replace(".git.backlog.", ".backlog.");

    let mut segments = path.split('/');
    let project = segments.next()?;
    let repo = segments.next()?;
    if project.is_empty() || repo.is_empty() {
        return None;
    }
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    Some(BacklogRemote {
        web_host,
        project: project.to_string(),
        repo: repo.to_string(),
    })
}

fn backlog_issue_keys_in_branch(branch: &str) -> Vec<String> {
    let mut keys: Vec<String> = Vec::new();
    for segment in branch.split('/') {
        if board::is_backlog_issue_key(segment) && !keys.iter().any(|key| key == segment) {
            keys.push(segment.to_string());
        }
    }
    keys
}

pub async fn git_remote_url(working_dir: &std::path::Path) -> Option<String> {
    let get_url = |remote: String| async move {
        let output = smol::process::Command::new("git")
            .current_dir(working_dir)
            .args(&["remote", "get-url", &remote])
            .output()
            .await
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let url = String::from_utf8_lossy(&output.stdout).trim().to_string();
        (!url.is_empty()).then_some(url)
    };

    if let Some(url) = get_url("origin".to_string()).await {
        return Some(url);
    }
    let output = smol::process::Command::new("git")
        .current_dir(working_dir)
        .args(&["remote"])
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let first = stdout.lines().next()?.trim().to_string();
    if first.is_empty() {
        return None;
    }
    get_url(first).await
}

#[derive(serde::Deserialize)]
struct GhPr {
    number: u32,
    title: String,
    state: String,
    mergeable: String,
    #[serde(rename = "isDraft")]
    is_draft: bool,
    url: String,
    #[serde(rename = "reviewDecision")]
    review_decision: String,
    #[serde(rename = "headRefOid")]
    head_ref_oid: String,
    #[serde(rename = "baseRefName")]
    base_ref_name: String,
    #[serde(rename = "headRefName", default)]
    head_ref_name: String,
    #[serde(default)]
    author: Option<GhAuthor>,
}

#[derive(serde::Deserialize)]
struct GhAuthor {
    login: String,
}

const JSON_FIELDS: &str =
    "number,title,state,mergeable,isDraft,url,reviewDecision,headRefOid,baseRefName,headRefName,author";

fn pr_info_from_gh(pr: GhPr, reviews: Vec<ReviewEntry>) -> PrInfo {
    let status = if pr.mergeable == "CONFLICTING" {
        PrStatus::Conflicted
    } else if pr.is_draft {
        PrStatus::Draft
    } else {
        match pr.state.as_str() {
            "MERGED" => PrStatus::Merged,
            "CLOSED" => PrStatus::Closed,
            _ => PrStatus::Open,
        }
    };

    let review_decision = match pr.review_decision.as_str() {
        "APPROVED" => Some(ReviewDecision::Approved),
        "CHANGES_REQUESTED" => Some(ReviewDecision::ChangesRequested),
        "REVIEW_REQUIRED" => Some(ReviewDecision::ReviewRequired),
        _ => None,
    };

    let review_count = reviews
        .iter()
        .filter(|entry| entry.commit_oid.as_ref() == pr.head_ref_oid)
        .count();

    PrInfo {
        number: pr.number,
        title: pr.title.into(),
        status,
        html_url: pr.url.into(),
        review_decision,
        review_count,
        head_sha: pr.head_ref_oid.into(),
        reviews,
        base_ref: pr.base_ref_name.into(),
        provider: PrProvider::GitHub,
        reference: None,
        head_ref: pr.head_ref_name.into(),
    }
}

pub async fn fetch_pr_list(
    working_dir: &std::path::Path,
    mut context: PrFetchContext,
) -> anyhow::Result<PrFetchOutcome> {
    let branch_output = smol::process::Command::new("git")
        .current_dir(working_dir)
        .args(&["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .await?;
    let branch = if branch_output.status.success() {
        let name = String::from_utf8_lossy(&branch_output.stdout)
            .trim()
            .to_string();
        // "HEAD" means detached; fall back to `gh pr view` resolution below.
        (name != "HEAD" && !name.is_empty()).then_some(name)
    } else {
        None
    };

    let remote_url = git_remote_url(working_dir).await;
    let backlog_remote = remote_url.as_deref().and_then(parse_backlog_remote);
    let provider_failure = match &backlog_remote {
        Some(remote) => backlog_client_for(context.backlog.as_ref(), &remote.web_host)
            .err()
            .map(|error| format!("{error:#}")),
        None => (!context.gh_available).then(|| "gh not available".to_string()),
    };
    if let Some(failure) = provider_failure {
        return Ok(PrFetchOutcome {
            failures: vec![failure],
            ..PrFetchOutcome::default()
        });
    }

    // PRs linked with `agentium task add-pr` that belong to this repository.
    // Fetched alongside the branch-driven discovery rather than after it: the
    // PR polling loop disables itself when one pass exceeds 5 seconds.
    let merged_prs = std::mem::take(&mut context.merged_prs);
    let mut reused_prs: Vec<PrInfo> = Vec::new();
    let mut manual_refs: Vec<board::PrRef> = Vec::new();
    if let Some(remote_url) = remote_url.as_deref() {
        for reference in &context.task_pr_refs {
            if !pr_ref_matches_remote(reference, remote_url) {
                continue;
            }
            match merged_prs.iter().find(|pr| pr.is_reference(reference)) {
                Some(merged) => reused_prs.push(merged.clone()),
                None => manual_refs.push(reference.clone()),
            }
        }
    }
    let backlog = context.backlog.clone();
    let backlog = backlog.as_ref();
    let manual_fetch = futures::future::join_all(manual_refs.iter().map(|reference| async move {
        match fetch_pr_by_ref(reference, backlog).await {
            Ok(pr) => Ok(pr),
            // Isolated per PR: an error here must not become an `Err` for the
            // whole fetch, which would wipe the arena's discovered PRs.
            Err(error) => {
                let message = format!(
                    "failed to fetch linked PR {}: {error:#}",
                    reference.short_label()
                );
                log::warn!("{message}");
                Err(message)
            }
        }
    }));
    let discovered_fetch = {
        let branch = branch.clone();
        async move {
            match backlog_remote {
                Some(remote) => fetch_backlog_pr_list(branch, remote, context).await,
                None => {
                    fetch_github_pr_list(working_dir, branch, context.github_viewer).await
                }
            }
        }
    };
    let (discovered, manual_prs) = futures::join!(discovered_fetch, manual_fetch);

    let mut outcome = discovered?;
    outcome.branch = branch;
    outcome.branch_prs = outcome.prs.iter().map(|pr| pr.number).collect();
    for pr in &mut outcome.prs {
        pr.reference = branch_pr_reference(remote_url.as_deref(), pr);
    }
    let manual_prs = manual_prs.into_iter().filter_map(|result| match result {
        Ok(pr) => Some(pr),
        Err(message) => {
            outcome.failures.push(message);
            None
        }
    });
    for pr in reused_prs.into_iter().chain(manual_prs.collect::<Vec<_>>()) {
        if !outcome.prs.iter().any(|existing| existing.number == pr.number) {
            outcome.prs.push(pr);
        }
    }
    outcome.prs.sort_by_key(|pr| pr.number);
    Ok(outcome)
}

/// The reference a PR found from a worktree's branch is recorded under. It
/// is named after the origin, as `agentium task add-pr <number>` names it,
/// so that `pr_ref_matches_remote` keeps fetching it in that worktree after
/// the repository is renamed. A PR of another owner (found through the
/// `upstream` remote of a fork) keeps the name in its URL.
fn branch_pr_reference(remote_url: Option<&str>, pr: &PrInfo) -> Option<board::PrRef> {
    let from_url = board::parse_pr_ref(&pr.html_url).ok()?;
    let board::PrRef::GitHub { repo: url_repo, .. } = &from_url else {
        return Some(from_url);
    };
    let owner = |repo: &str| repo.split('/').next().unwrap_or_default().to_ascii_lowercase();
    match remote_url.and_then(github_owner_repo_from_remote) {
        Some(origin_repo) if owner(&origin_repo) == owner(url_repo) => Some(board::PrRef::GitHub {
            repo: origin_repo,
            number: pr.number,
        }),
        _ => Some(from_url),
    }
}

/// The login `gh` is authenticated as. `None` records nothing, and the next
/// fetch asks again.
async fn github_viewer_login() -> Option<String> {
    let output = smol::process::Command::new("gh")
        .args(&["api", "user", "--jq", ".login"])
        .output()
        .await
        .log_err()?;
    if !output.status.success() {
        log::warn!(
            "gh api user failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        return None;
    }
    let login = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!login.is_empty()).then_some(login)
}

/// The client for the space at `web_host`. Agentium keeps a single API key, so
/// the repositories and PRs of any other space are left unfetched.
fn backlog_client_for<'a>(
    backlog: Option<&'a backlog::BacklogClient>,
    web_host: &str,
) -> anyhow::Result<&'a backlog::BacklogClient> {
    let client = backlog
        .ok_or_else(|| anyhow::anyhow!("Backlog API key not set; run `agentium backlog login`"))?;
    anyhow::ensure!(
        client.space_host() == web_host,
        "the Backlog API key is for {}, not {web_host}",
        client.space_host()
    );
    Ok(client)
}

async fn fetch_github_pr_list(
    working_dir: &std::path::Path,
    branch: Option<String>,
    viewer: Option<String>,
) -> anyhow::Result<PrFetchOutcome> {
    let needs_viewer = viewer.is_none();
    let viewer_lookup = async move {
        if needs_viewer {
            github_viewer_login().await
        } else {
            None
        }
    };
    let (branch_prs, looked_up_viewer) =
        futures::join!(github_branch_prs(working_dir, branch), viewer_lookup);
    let (mut gh_prs, failures) = branch_prs?;
    let viewer = viewer.or_else(|| looked_up_viewer.clone());
    let own_branch_prs = gh_prs
        .iter()
        .filter(|pr| {
            viewer.is_some()
                && pr.author.as_ref().map(|author| &author.login) == viewer.as_ref()
        })
        .map(|pr| pr.number)
        .collect();

    gh_prs.sort_by_key(|pr| pr.number);

    // Fetch individual reviews via REST API to get avatar URLs, concurrently for
    // all PRs: the PR polling loop permanently disables itself when one pass
    // exceeds 5 seconds, so the cost must not grow linearly with the PR count.
    let reviews_per_pr = futures::future::join_all(
        gh_prs
            .iter()
            .map(|pr| fetch_reviews(Some(working_dir), &pr.url, &pr.head_ref_oid)),
    )
    .await;

    let prs = gh_prs
        .into_iter()
        .zip(reviews_per_pr)
        .map(|(pr, reviews)| {
            let reviews = match reviews {
                Ok(entries) => entries,
                Err(err) => {
                    log::warn!("failed to fetch reviews: {err}");
                    Vec::new()
                }
            };
            pr_info_from_gh(pr, reviews)
        })
        .collect();
    Ok(PrFetchOutcome {
        prs,
        failures,
        own_branch_prs,
        github_viewer: looked_up_viewer,
        ..PrFetchOutcome::default()
    })
}

/// The PRs whose head is `branch`, with the failures met finding them.
async fn github_branch_prs(
    working_dir: &std::path::Path,
    branch: Option<String>,
) -> anyhow::Result<(Vec<GhPr>, Vec<String>)> {
    let mut failures: Vec<String> = Vec::new();
    let mut gh_prs: Vec<GhPr> = Vec::new();
    if let Some(branch) = branch {
        let output = smol::process::Command::new("gh")
            .current_dir(working_dir)
            .args(&[
                "pr",
                "list",
                "--head",
                branch.as_str(),
                "--state",
                "all",
                "--limit",
                "10",
                "--json",
                JSON_FIELDS,
            ])
            .output()
            .await?;
        if output.status.success() {
            gh_prs = serde_json::from_slice(&output.stdout)?;
        } else {
            let message = format!(
                "gh pr list failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            log::warn!("{message}");
            failures.push(message);
        }
    }

    if gh_prs.is_empty() {
        // Detached HEAD, list failure, or no same-repo PR for this branch (e.g. a
        // cross-fork PR that only `gh pr view`'s own branch resolution can find).
        let output = smol::process::Command::new("gh")
            .current_dir(working_dir)
            .args(&["pr", "view", "--json", JSON_FIELDS])
            .output()
            .await?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if !stderr.contains("no pull requests found") {
                let message = format!("gh pr view failed: {stderr}");
                log::warn!("{message}");
                failures.push(message);
            }
            return Ok((Vec::new(), failures));
        }
        gh_prs = vec![serde_json::from_slice(&output.stdout)?];
    }
    Ok((gh_prs, failures))
}

fn pr_info_from_backlog(pr: backlog::BacklogPullRequest, remote: &BacklogRemote) -> PrInfo {
    let status = match pr.status.name.as_str() {
        "Merged" => PrStatus::Merged,
        "Closed" => PrStatus::Closed,
        "Open" => PrStatus::Open,
        other => {
            log::warn!("unknown backlog PR status {other:?}, treating as open");
            PrStatus::Open
        }
    };
    PrInfo {
        number: pr.number,
        title: pr.summary.into(),
        status,
        html_url: format!(
            "https://{}/git/{}/{}/pullRequests/{}",
            remote.web_host, remote.project, remote.repo, pr.number
        )
        .into(),
        review_decision: None,
        review_count: 0,
        head_sha: "".into(),
        reviews: Vec::new(),
        base_ref: pr.base.into(),
        provider: PrProvider::Backlog,
        reference: None,
        head_ref: pr.branch.into(),
    }
}

async fn fetch_backlog_pr_list(
    branch: Option<String>,
    remote: BacklogRemote,
    context: PrFetchContext,
) -> anyhow::Result<PrFetchOutcome> {
    // Detached HEAD: Backlog has no equivalent of `gh pr view`'s branch resolution.
    let Some(branch) = branch else {
        return Ok(PrFetchOutcome::default());
    };
    let client = backlog_client_for(context.backlog.as_ref(), &remote.web_host)?;

    let mut issue_keys = backlog_issue_keys_in_branch(&branch);
    for key in &context.task_issue_keys {
        if !issue_keys.contains(key) {
            issue_keys.push(key.clone());
        }
    }

    let mut issue_ids: Vec<u64> = Vec::new();
    let mut unknown_keys: Vec<String> = Vec::new();
    for key in issue_keys {
        if let Some(id) = context.known_issue_ids.get(&key) {
            issue_ids.push(*id);
        } else if !context.failed_issue_keys.contains(&key) {
            unknown_keys.push(key);
        }
    }

    let resolutions =
        futures::future::join_all(unknown_keys.iter().map(|key| client.issue(key))).await;
    let mut outcome = PrFetchOutcome::default();
    for (key, resolution) in unknown_keys.into_iter().zip(resolutions) {
        match resolution {
            Ok(issue) => {
                issue_ids.push(issue.id);
                outcome.resolved_backlog_ids.push((key, issue.id));
            }
            // Only these go to the negative cache, so that transient failures
            // (network, auth) retry on the next poll.
            Err(backlog::IssueLookupError::NoSuchIssue(message)) => {
                log::warn!("backlog issue {key} does not exist, skipping: {message}");
                outcome.failed_backlog_keys.push(key);
            }
            Err(backlog::IssueLookupError::Other(error)) => {
                let message = format!("failed to resolve backlog issue id for {key}: {error:#}");
                log::warn!("{message}");
                outcome.failures.push(message);
            }
        }
    }

    if issue_ids.is_empty() {
        return Ok(outcome);
    }

    // Listed by issue rather than all at once: Backlog lists PRs oldest-first
    // and caps a page at 100, so an unfiltered listing would miss recent PRs
    // in large repos.
    let known_viewer = context.backlog_viewer_ids.get(&remote.web_host).copied();
    let viewer_lookup = async {
        match known_viewer {
            Some(_) => None,
            // `None` records nothing, and the next fetch asks again.
            None => client.own_user().await.log_err().map(|user| user.id),
        }
    };
    let (listing, looked_up_viewer) = futures::join!(
        client.pull_requests_for_issues(&remote.project, &remote.repo, &issue_ids),
        viewer_lookup
    );
    let viewer = known_viewer.or(looked_up_viewer);
    outcome.backlog_viewer = looked_up_viewer.map(|id| (remote.web_host.clone(), id));
    let backlog_prs = match listing {
        Ok(prs) => prs,
        Err(error) => {
            let message = format!("failed to list Backlog PRs: {error:#}");
            log::warn!("{message}");
            outcome.failures.push(message);
            return Ok(outcome);
        }
    };

    let branch_prs: Vec<backlog::BacklogPullRequest> = backlog_prs
        .into_iter()
        .filter(|pr| pr.branch == branch)
        .collect();
    outcome.own_branch_prs = branch_prs
        .iter()
        .filter(|pr| viewer.is_some() && pr.created_user.as_ref().map(|user| user.id) == viewer)
        .map(|pr| pr.number)
        .collect();
    outcome.prs = branch_prs
        .into_iter()
        .map(|pr| pr_info_from_backlog(pr, &remote))
        .collect();
    outcome.prs.sort_by_key(|pr| pr.number);
    Ok(outcome)
}

/// Fetch per-reviewer data via the REST API (`gh api repos/{owner}/{repo}/pulls/{number}/reviews`).
/// Deduplicates by author, keeping only the latest review per user.
pub async fn fetch_reviews(
    working_dir: Option<&std::path::Path>,
    pr_url: &str,
    _head_ref_oid: &str,
) -> anyhow::Result<Vec<ReviewEntry>> {
    // Parse "https://github.com/{owner}/{repo}/pull/{number}" into an API path.
    let url_path = pr_url
        .strip_prefix("https://github.com/")
        .ok_or_else(|| anyhow::anyhow!("unexpected PR URL format: {pr_url}"))?;
    let parts: Vec<&str> = url_path.splitn(4, '/').collect();
    if parts.len() < 4 {
        anyhow::bail!("unexpected PR URL format: {pr_url}");
    }
    let (owner, repo, number) = (parts[0], parts[1], parts[3]);
    let api_path = format!("repos/{owner}/{repo}/pulls/{number}/reviews");

    let mut command = smol::process::Command::new("gh");
    if let Some(working_dir) = working_dir {
        command.current_dir(working_dir);
    }
    let output = command.args(&["api", &api_path]).output().await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("gh api reviews failed: {stderr}");
    }

    #[derive(serde::Deserialize)]
    struct RestReview {
        user: RestUser,
        state: String,
        commit_id: String,
        submitted_at: String,
    }

    #[derive(serde::Deserialize)]
    struct RestUser {
        login: String,
        avatar_url: String,
    }

    let all_reviews: Vec<RestReview> = serde_json::from_slice(&output.stdout)?;

    // Deduplicate per author, keeping the latest (reviews are chronologically ordered).
    let mut latest_by_author: HashMap<String, RestReview> = HashMap::new();
    for review in all_reviews {
        latest_by_author.insert(review.user.login.clone(), review);
    }

    Ok(latest_by_author
        .into_values()
        .map(|review| {
            let state = match review.state.as_str() {
                "APPROVED" => ReviewState::Approved,
                "CHANGES_REQUESTED" => ReviewState::ChangesRequested,
                "COMMENTED" => ReviewState::Commented,
                "DISMISSED" => ReviewState::Dismissed,
                _ => ReviewState::Pending,
            };
            ReviewEntry {
                user: SharedString::from(review.user.login),
                state,
                commit_oid: SharedString::from(review.commit_id),
                avatar_url: SharedString::from(review.user.avatar_url),
                submitted_at: SharedString::from(review.submitted_at),
            }
        })
        .collect())
}

pub async fn fetch_ci_status(
    working_dir: Option<&std::path::Path>,
    pr_number: u32,
    repo: Option<&str>,
) -> anyhow::Result<Option<CiInfo>> {
    let mut command = smol::process::Command::new("gh");
    if let Some(working_dir) = working_dir {
        command.current_dir(working_dir);
    }
    let mut args: Vec<String> = vec![
        "pr".into(),
        "checks".into(),
        pr_number.to_string(),
        "--json".into(),
        "name,bucket".into(),
    ];
    if let Some(repo) = repo {
        args.push("--repo".into());
        args.push(repo.to_string());
    }
    let output = command.args(&args).output().await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !stderr.is_empty() {
            log::warn!("gh pr checks failed: {stderr}");
        }
        return Ok(None);
    }

    #[derive(serde::Deserialize)]
    struct GhCheckEntry {
        name: String,
        bucket: String,
    }

    let checks: Vec<GhCheckEntry> = serde_json::from_slice(&output.stdout)?;
    if checks.is_empty() {
        return Ok(None);
    }

    let has_pending = checks.iter().any(|c| c.bucket == "pending");
    let has_fail = checks.iter().any(|c| c.bucket == "fail");
    let all_passed = checks
        .iter()
        .all(|c| c.bucket == "pass" || c.bucket == "skipping");

    let status = if has_pending {
        if has_fail {
            CiStatus::PendingWithFailure
        } else {
            CiStatus::PendingClean
        }
    } else if all_passed {
        CiStatus::AllPassed
    } else {
        CiStatus::Failed
    };

    let entries = checks
        .into_iter()
        .map(|c| CiCheckEntry {
            name: c.name.into(),
            bucket: c.bucket.into(),
        })
        .collect();

    Ok(Some(CiInfo {
        status,
        checks: entries,
    }))
}

/// Fetch a single PR by reference, independent of any branch/worktree. Used
/// by manually-linked PRs (`agentium task add-pr`), where there is no local
/// checkout to derive the branch from.
///
/// Unlike `fetch_pr_list`, subprocess failures are propagated with `bail!`
/// rather than logged and swallowed: this is also called from the CLI, where
/// `log::warn!` output is otherwise invisible, so an expired `gh` login or
/// Backlog API key must not silently look like "no PR found".
pub async fn fetch_pr_by_ref(
    reference: &board::PrRef,
    backlog: Option<&backlog::BacklogClient>,
) -> anyhow::Result<PrInfo> {
    match reference {
        board::PrRef::GitHub { repo, number } => {
            let output = smol::process::Command::new("gh")
                .args(&[
                    "pr",
                    "view",
                    &number.to_string(),
                    "--repo",
                    repo,
                    "--json",
                    JSON_FIELDS,
                ])
                .output()
                .await?;
            if !output.status.success() {
                anyhow::bail!(
                    "gh pr view failed: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            let pr: GhPr = serde_json::from_slice(&output.stdout)?;
            let reviews = match fetch_reviews(None, &pr.url, &pr.head_ref_oid).await {
                Ok(entries) => entries,
                Err(err) => {
                    log::warn!("failed to fetch reviews: {err}");
                    Vec::new()
                }
            };
            Ok(PrInfo {
                reference: Some(reference.clone()),
                ..pr_info_from_gh(pr, reviews)
            })
        }
        board::PrRef::Backlog {
            web_host,
            project,
            repo,
            number,
        } => {
            let pr = backlog_client_for(backlog, web_host)?
                .pull_request(project, repo, *number)
                .await?;
            let remote = BacklogRemote {
                web_host: web_host.clone(),
                project: project.clone(),
                repo: repo.clone(),
            };
            Ok(PrInfo {
                reference: Some(reference.clone()),
                ..pr_info_from_backlog(pr, &remote)
            })
        }
    }
}

async fn version_check_succeeds(program: &str) -> bool {
    smol::process::Command::new(program)
        .args(&["--version"])
        .output()
        .await
        .map(|output| output.status.success())
        .unwrap_or(false)
}

pub struct IssueMetadata {
    pub title: Option<String>,
    pub state: Option<String>,
    pub url: Option<String>,
    // Numeric Backlog issue id, needed to list PRs by issue. None for GitHub.
    pub backlog_id: Option<u64>,
}

pub async fn fetch_issue_metadata_for(
    reference: &board::IssueRef,
    backlog: Option<&backlog::BacklogClient>,
) -> anyhow::Result<IssueMetadata> {
    match reference {
        board::IssueRef::GitHub { repo, number } => fetch_github_issue(repo, *number).await,
        board::IssueRef::Backlog { issue_key } => {
            let client = backlog.ok_or_else(|| {
                anyhow::anyhow!("Backlog API key not set; run `agentium backlog login`")
            })?;
            fetch_backlog_issue(client, issue_key).await
        }
    }
}

async fn fetch_github_issue(repo: &str, number: u64) -> anyhow::Result<IssueMetadata> {
    let output = smol::process::Command::new("gh")
        .args(&[
            "issue",
            "view",
            &number.to_string(),
            "--repo",
            repo,
            "--json",
            "title,state,url",
        ])
        .output()
        .await?;
    if !output.status.success() {
        anyhow::bail!(
            "gh issue view failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[derive(serde::Deserialize)]
    struct GhIssue {
        title: String,
        state: String,
        url: String,
    }
    let issue: GhIssue = serde_json::from_slice(&output.stdout)?;
    Ok(IssueMetadata {
        title: Some(issue.title),
        state: Some(issue.state.to_lowercase()),
        url: Some(issue.url),
        backlog_id: None,
    })
}

/// The issue is looked up in the API key's space: a board issue records only
/// its key, not the space it belongs to.
async fn fetch_backlog_issue(
    client: &backlog::BacklogClient,
    issue_key: &str,
) -> anyhow::Result<IssueMetadata> {
    let issue = client.issue(issue_key).await.map_err(|error| match error {
        backlog::IssueLookupError::NoSuchIssue(message) => anyhow::anyhow!(message),
        backlog::IssueLookupError::Other(error) => error,
    })?;
    Ok(IssueMetadata {
        title: issue.summary,
        state: issue.status.map(|status| status.name),
        url: Some(client.issue_url(issue_key)),
        backlog_id: Some(issue.id),
    })
}

/// The small green "b" square used to mark a Backlog issue or PR row where
/// the provider isn't otherwise obvious (task rows can mix GitHub and
/// Backlog; arena rows don't need it since the provider is implied by the
/// arena's remote).
fn backlog_badge() -> AnyElement {
    h_flex()
        .flex_shrink_0()
        .w(px(14.0))
        .h(px(14.0))
        .rounded_sm()
        // Backlog brand green
        .bg(hsla(160.0 / 360.0, 0.55, 0.42, 1.0))
        .items_center()
        .justify_center()
        .text_xs()
        .text_color(gpui::white())
        .child("b")
        .into_any_element()
}

impl Focusable for AgentiumApp {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl AgentiumApp {
    /// Shows the overview that contains `scope`: the task, or the arena when
    /// it belongs to no task.
    fn show_overview_scope(
        &mut self,
        scope: task_overview::OverviewScope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match scope {
            task_overview::OverviewScope::Task(task_id) => self.select_task(task_id, window, cx),
            task_overview::OverviewScope::Arena(entity_id) => {
                if let Some(index) = self
                    .arenas
                    .iter()
                    .position(|arena| arena.entity_id() == entity_id)
                {
                    self.switch_arena(index, window, cx);
                }
            }
        }
        self.set_overview_collapsed(false, cx);
    }

    fn overview_collapsed(&self, cx: &App) -> bool {
        self.collapsed_overviews
            .contains(&self.overview.read(cx).scope)
    }

    /// Applies to the scope shown now, so other tasks keep their own state.
    fn set_overview_collapsed(&mut self, collapsed: bool, cx: &mut Context<Self>) {
        let scope = self.overview.read(cx).scope;
        if collapsed {
            self.collapsed_overviews.insert(scope);
        } else {
            self.collapsed_overviews.remove(&scope);
        }
        cx.notify();
    }

    /// The overview an item belongs to: its task, else the open arena it
    /// was created in.
    fn overview_scope_for_todo(&self, item: &TodoItem, cx: &App) -> Option<task_overview::OverviewScope> {
        if let Some(task_id) = item.task_id {
            return Some(task_overview::OverviewScope::Task(task_id));
        }
        self.arenas
            .iter()
            .find(|arena| {
                let arena = arena.read(cx);
                match &item.arena_path {
                    Some(path) => arena.working_directory.as_ref() == Some(path),
                    None => arena.name == item.arena_name,
                }
            })
            .map(|arena| task_overview::OverviewScope::Arena(arena.entity_id()))
    }

    fn refresh_task(&mut self, task_id: Uuid, cx: &mut Context<Self>) {
        if !self.refreshing_tasks.insert(task_id) {
            return;
        }
        self.task_refresh_notes.remove(&task_id);
        let update = self.update_task_info(task_id, cx);
        cx.spawn(async move |this, cx| {
            let result = update.await;
            if let Err(error) = this.update(cx, |this, cx| {
                this.refreshing_tasks.remove(&task_id);
                match result {
                    Ok(reply) if reply.warnings.is_empty() => {}
                    Ok(reply) => {
                        this.task_refresh_notes
                            .insert(task_id, reply.warnings.join("\n"));
                    }
                    Err(error) => {
                        this.task_refresh_notes
                            .insert(task_id, format!("Update failed: {error:#}"));
                    }
                }
                cx.notify();
            }) {
                log::debug!("Agentium closed during a task refresh: {error:#}");
            }
        })
        .detach();
        cx.notify();
    }

    fn render_task_refresh_button(&self, task_id: Uuid, cx: &mut Context<Self>) -> AnyElement {
        if self.refreshing_tasks.contains(&task_id) {
            return div()
                .id("overview-refreshing")
                .tooltip(Tooltip::text("Updating issues and pull requests…"))
                .child(
                    Icon::new(IconName::ArrowCircle)
                        .size(IconSize::Small)
                        .color(Color::Muted)
                        .with_rotate_animation(2),
                )
                .into_any_element();
        }
        IconButton::new("overview-refresh", IconName::RotateCw)
            .icon_size(IconSize::Small)
            .tooltip(Tooltip::text("Update issues and pull requests"))
            .on_click(cx.listener(move |this, _, _, cx| this.refresh_task(task_id, cx)))
            .into_any_element()
    }

    fn render_task_refresh_note(&self, task_id: Uuid, cx: &mut Context<Self>) -> Option<AnyElement> {
        let note = self.task_refresh_notes.get(&task_id)?.clone();
        Some(
            h_flex()
                .items_start()
                .gap_1()
                .child(div().flex_1().min_w_0().child(Label::new(note).size(LabelSize::Small).color(Color::Warning)))
                .child(
                    IconButton::new("overview-refresh-note-dismiss", IconName::Close)
                        .icon_size(IconSize::XSmall)
                        .tooltip(Tooltip::text("Dismiss"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.task_refresh_notes.remove(&task_id);
                            cx.notify();
                        })),
                )
                .into_any_element(),
        )
    }

    /// "Overview | Coordinator" under the heading of every task.
    fn render_overview_tabs(
        &self,
        task_id: Uuid,
        showing_coordinator: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        h_flex()
            .gap_1()
            .child(
                Button::new("overview-tab-overview", "Overview")
                    .toggle_state(!showing_coordinator)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.release_coordinator_focus(task_id, window, cx);
                        this.coordinator_tab_open.remove(&task_id);
                        cx.notify();
                    })),
            )
            .child(self.render_coordinator_tab(task_id, showing_coordinator, cx))
            .into_any_element()
    }

    fn render_task_overview(
        &mut self,
        overview: &mut task_overview::TaskOverview,
        overview_entity: Entity<task_overview::TaskOverview>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors().clone();
        let Some(scope) = overview.scope else {
            return div()
                .p_4()
                .text_color(colors.text_muted)
                .child("Select a task or open an arena.")
                .into_any_element();
        };
        let (title, status, paths, arena_ids) = match scope {
            task_overview::OverviewScope::Task(id) => {
                let Some(task) = self.board.tasks.iter().find(|task| task.id == id) else {
                    return div()
                        .p_4()
                        .child("This task was removed.")
                        .into_any_element();
                };
                (
                    task.title.clone(),
                    task.status.clone(),
                    task.worktrees.clone(),
                    self.live_arena_entity_ids_for_task(id),
                )
            }
            task_overview::OverviewScope::Arena(id) => {
                let Some(arena) = self.arenas.iter().find(|arena| arena.entity_id() == id) else {
                    return div()
                        .p_4()
                        .child("This arena is closed.")
                        .into_any_element();
                };
                let arena = arena.read(cx);
                (
                    arena.name.clone(),
                    None,
                    arena.working_directory.clone().into_iter().collect(),
                    vec![id],
                )
            }
        };
        let (refresh_button, refresh_note) = match scope {
            task_overview::OverviewScope::Task(task_id) => (
                Some(self.render_task_refresh_button(task_id, cx)),
                self.render_task_refresh_note(task_id, cx),
            ),
            task_overview::OverviewScope::Arena(_) => (None, None),
        };
        let heading = h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_2()
                            .items_center()
                            .child(div().min_w_0().truncate().text_xl().child(title))
                            .children(status.map(|status| {
                                div()
                                    .flex_none()
                                    .text_sm()
                                    .text_color(colors.text_muted)
                                    .child(status)
                            })),
                    )
                    .children(refresh_button)
                    .child(
                        IconButton::new("overview-collapse", IconName::ChevronLeft)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::text("Hide Task Overview"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                // Focus may sit in a note editor inside the
                                // column; leaving it in a removed subtree
                                // would hand focus to the unrendered
                                // Workspace pane.
                                let fallback = this
                                    .active_arena()
                                    .map(|arena| arena.focus_handle(cx))
                                    .unwrap_or_else(|| this.focus_handle.clone());
                                fallback.focus(window, cx);
                                this.set_overview_collapsed(true, cx);
                            })),
                    );
        let coordinator_task = match scope {
            task_overview::OverviewScope::Task(task_id) => Some(task_id),
            task_overview::OverviewScope::Arena(_) => None,
        };
        let coordinator_error =
            coordinator_task.and_then(|task_id| self.render_coordinator_error(task_id, cx));
        let coordinator_tabs = coordinator_task
            .map(|task_id| {
                let showing_coordinator = self.coordinator_tab_open.contains(&task_id);
                (task_id, showing_coordinator, self.render_overview_tabs(task_id, showing_coordinator, cx))
            });
        if let Some((task_id, true, tabs)) = coordinator_tabs {
            overview.plans = Default::default();
            return v_flex()
                .id("task-overview")
                .size_full()
                .bg(colors.editor_background)
                .child(
                    v_flex()
                        .p_4()
                        .gap_4()
                        .child(heading)
                        .children(refresh_note)
                        .child(tabs)
                        .children(coordinator_error),
                )
                .child(self.render_coordinator_panel(task_id, cx))
                .into_any_element();
        }
        let mut content = v_flex()
            .id("task-overview")
            .size_full()
            .track_scroll(&overview.plans.scroll)
            .overflow_y_scroll()
            .p_4()
            .gap_4()
            .bg(colors.editor_background)
            .child(heading)
            .children(refresh_note)
            .children(coordinator_tabs.map(|(_, _, tabs)| tabs))
            .children(coordinator_error);
        let mut linked_prs = Vec::new();
        let mut overview_task_id = None;
        if let task_overview::OverviewScope::Task(task_id) = scope {
            if let Some(task) = self
                .board
                .tasks
                .iter()
                .find(|task| task.id == task_id)
                .cloned()
            {
                for issue in &task.issues {
                    content = content.child(self.render_issue_row(task_id, issue, &colors, cx));
                }
                content = content.children(self.render_plans(task_id, overview, &overview_entity, window, cx));
                linked_prs = task.prs;
                overview_task_id = Some(task_id);
            }
        }
        // Each shown live arena's branch and directory name.
        let checkouts: Vec<(Option<String>, Option<String>)> = arena_ids
            .iter()
            .filter_map(|id| {
                let arena = self.arenas.iter().find(|arena| arena.entity_id() == *id)?;
                let working_directory = arena.read(cx).working_directory.clone()?;
                let branch = self
                    .arena_git_info(&working_directory, cx)
                    .and_then(|info| info.branch);
                let directory = working_directory
                    .file_name()
                    .map(|name| name.to_string_lossy().to_string());
                Some((branch, directory))
            })
            .collect();
        // Live values first, so they win over cached ones of the same PR.
        let fetched: Vec<PrInfo> = arena_ids
            .iter()
            .flat_map(|arena_id| self.pr_info.get(arena_id).into_iter().flatten())
            .chain(paths.iter().flat_map(|path| {
                self.pr_cache
                    .get(&path.to_string_lossy().to_string())
                    .into_iter()
                    .flatten()
            }))
            .cloned()
            .collect();
        // The task's PRs in the order they were linked, then the ones only
        // found from a branch: another author's, or an arena's that no task
        // records into.
        let mut entries: Vec<(PrInfo, Option<(Uuid, board::PrRef)>)> = Vec::new();
        let mut unfetched_prs = Vec::new();
        for reference in linked_prs {
            let pr = fetched
                .iter()
                .find(|pr| pr.is_reference(&reference))
                .or_else(|| self.pr_ref_cache.get(&reference.key()))
                .cloned();
            match pr {
                Some(pr) => {
                    entries.push((pr, overview_task_id.map(|task_id| (task_id, reference))))
                }
                None => unfetched_prs.push(reference),
            }
        }
        for pr in fetched {
            if !entries.iter().any(|(entry, _)| entry.is_same_pr(&pr)) {
                entries.push((pr, None));
            }
        }
        if !entries.is_empty() || !unfetched_prs.is_empty() {
            content = content.child(overview_section_header("Pull requests", &colors));
            for reference in unfetched_prs {
                let url = reference.html_url();
                content = content.child(
                    div().pl_5().child(
                        Button::new(
                            SharedString::from(format!("overview-linked-{url}")),
                            reference.short_label(),
                        )
                        .on_click(move |_, _, cx| cx.open_url(&url)),
                    ),
                );
            }
            for (pr, task_link) in entries {
                let ci = arena_ids
                    .iter()
                    .filter(|id| {
                        self.pr_info
                            .get(id)
                            .is_some_and(|prs| prs.iter().any(|candidate| candidate.is_same_pr(&pr)))
                    })
                    .find_map(|id| self.ci_status.get(&(*id, pr.number)));
                let checked_out_in = checkouts
                    .iter()
                    .find(|(branch, _)| {
                        !pr.head_ref.is_empty() && branch.as_deref() == Some(&*pr.head_ref)
                    })
                    .map(|(_, directory)| directory.clone().unwrap_or_default());
                // The next fetch of the checkout would record the PR again.
                let task_link = task_link.filter(|_| checked_out_in.is_none());
                let (status, review) =
                    self.render_pr_elements("overview-pr", &pr, ci, None, true, true, task_link, cx);
                content = content.child(
                    v_flex()
                        .pl_5()
                        .gap_1()
                        .child(div().text_sm().child(pr.title.clone()))
                        .child(
                            h_flex()
                                .gap_1()
                                .child(status)
                                .children(review)
                                .children(checked_out_in.map(|directory| {
                                    h_flex()
                                        .gap_0p5()
                                        .items_center()
                                        .text_color(colors.text_muted)
                                        .child(
                                            Icon::new(IconName::Folder)
                                                .size(IconSize::XSmall)
                                                .color(Color::Muted),
                                        )
                                        .child(directory)
                                })),
                        ),
                );
            }
        } else {
            content = content.child(Label::new("No pull requests found.").color(Color::Muted));
        }
        let arenas: Vec<_> = self
            .arenas
            .iter()
            .enumerate()
            .filter(|(_, arena)| arena_ids.contains(&arena.entity_id()))
            .map(|(index, arena)| (index, arena.clone()))
            .collect();
        let closed_rows: Vec<_> = match scope {
            task_overview::OverviewScope::Task(task_id) => self
                .board_cache
                .task_worktrees
                .get(&task_id)
                .into_iter()
                .flatten()
                .filter_map(|row| match row {
                    WorktreeRow::Live { .. } => None,
                    WorktreeRow::Closed { path } => Some((task_id, path.clone(), false)),
                    WorktreeRow::Missing { path } => Some((task_id, path.clone(), true)),
                })
                .collect(),
            _ => Vec::new(),
        };
        if !arenas.is_empty() || !closed_rows.is_empty() {
            content = content.child(overview_section_header("Arenas", &colors));
        }
        let mut cards = Vec::new();
        for (arena_index, arena) in arenas {
            content = content.child(self.render_overview_arena_row(arena_index, &arena, cx));
            cards.extend(self.session_cards(arena_index, &arena, cx));
        }
        for (task_id, path, missing) in closed_rows {
            content = content.child(self.render_closed_worktree_row(task_id, path, missing, &colors, cx));
        }
        // Every agent keeps its card here, assigned or not: the To do list
        // shows only an assignee's name and state.
        let agent_cards: Vec<_> = cards.iter().filter(|card| !card.coordinator).collect();
        if !agent_cards.is_empty() {
            content = content.child(overview_section_header("Agents", &colors));
        }
        for card in agent_cards {
            content = content.child(self.render_session_card(card, window, cx));
        }
        // Questions stand on their own: a session with a pending question is
        // listed here whether or not an item is assigned to it.
        let mut question_askers = HashMap::new();
        for card in &cards {
            for question_id in &card.question_ids {
                question_askers.insert(
                    *question_id,
                    QuestionAsker {
                        icon: Some(card.icon),
                        label: card.title.clone(),
                        tab: Some((card.arena_index, card.pane.clone(), card.item.boxed_clone())),
                    },
                );
            }
        }
        // A proposal may refer to a question even after its agent moved to another arena.
        let (todos, requested_questions) = self.render_scope_todos(scope, overview, window, cx);
        // One pass over the questions keeps them in the order they were
        // asked, and lists once a question whose tab closed while its session
        // went on in another tab.
        let question_ids: Vec<u64> = self
            .inbox_questions
            .iter()
            .filter(|question| {
                question_askers.contains_key(&question.id)
                    || requested_questions.contains(&question.id)
                    || (question.hub_task.is_some() && question.hub_task == overview_task_id
                        && overview.plans.links.anchor(question.id).is_some())
                    || (question.live_tab().is_none()
                        && self.question_in_scope(question, &arena_ids, &paths, cx))
            })
            .map(|question| question.id)
            .collect();
        // Before To do while one waits for an answer: a proposal below may
        // depend on it, and the user would otherwise reach its Go first.
        let questions_first = self
            .inbox_questions
            .iter()
            .any(|question| question.resolution.is_none() && question_ids.contains(&question.id));
        let mut questions_section = Vec::new();
        if !question_ids.is_empty() {
            questions_section
                .push(overview_section_header("Questions", &colors).into_any_element());
            questions_section.push(
                v_flex()
                    .min_w_0()
                    .flex_shrink_0()
                    .gap_2()
                    .children(self.render_scope_questions(
                        &question_ids,
                        question_askers,
                        overview,
                        &overview_entity,
                        window,
                        cx,
                    ))
                    .into_any_element(),
            );
        }
        if questions_first {
            content = content.children(questions_section.drain(..));
        }
        content = content.child(overview_section_header("To do", &colors));
        content = content.child(todos);
        content = content.children(questions_section);
        content.into_any_element()
    }

    /// What the overview knows about one agent tab: its latest turn, state
    /// and pending questions.
    fn session_cards(
        &self,
        arena_index: usize,
        arena: &Entity<Arena>,
        cx: &App,
    ) -> Vec<SessionCard> {
        let mut cards = Vec::new();
        for pane in arena.read(cx).center.panes() {
            for item in pane.read(cx).items().cloned() {
                let asker = self.inbox_asker(item.as_ref(), cx).or_else(|| {
                    Some(
                        item.act_as::<agent_sessions::Sleeping>(cx)?
                            .read(cx)
                            .session
                            .asker
                            .clone(),
                    )
                });
                let process = item.act_as::<TerminalView>(cx).and_then(|view| {
                    view.read(cx).terminal().read(cx).foreground_process_name()
                });
                let Some(icon) = arena_agent_icon(
                    matches!(asker, Some(InboxAsker::Codex { .. }))
                        || self
                            .session_state
                            .native_codex
                            .borrow()
                            .contains_key(&item.item_id())
                        || item.act_as::<codex_acp_view::CodexAcpView>(cx).is_some(),
                    matches!(asker, Some(InboxAsker::ClaudeSession { .. })),
                    process.as_deref(),
                ) else {
                    continue;
                };
                let info = self.tab_info(item.as_ref(), arena, cx);
                let coordinator_provider = self.coordinator_provider_for_item(item.as_ref(), cx);
                let model = item
                    .act_as::<codex_acp_view::CodexAcpView>(cx)
                    .and_then(|view| view.read(cx).current_model_name(cx))
                    .or_else(|| match asker.as_ref() {
                        Some(InboxAsker::ClaudeSession { session_id }) => self.claude_models.get(session_id).cloned(),
                        Some(InboxAsker::Codex { .. }) => self.session_state.native_codex.borrow().get(&item.item_id())?.state().model,
                        _ => None,
                    });
                let model_label = model.map(|model| {
                    if coordinator_provider.is_some() {
                        format!("Coordinator · {model}")
                    } else {
                        model
                    }
                }).or_else(|| coordinator_provider.map(|provider| {
                    let (agent, model) = provider.names();
                    format!("Coordinator · {agent} / {model} (configured)")
                }));
                let item_id = item.item_id();
                let awaiting_answer = self.inbox_questions.iter().any(|question| {
                    question.resolution.is_none()
                        && !question.assumed
                        && question.tab.as_ref().is_some_and(|tab| tab.item.id() == item_id)
                });
                let status = if awaiting_answer {
                    "Awaiting answer"
                } else {
                    match info.state {
                        Some("sleeping") => "Sleeping",
                        Some("running") => "Running",
                        Some("ready") => "Completed",
                        Some("permission") => "Permission",
                        Some("error") => "Failed",
                        _ => "Idle",
                    }
                };
                let question_ids: Vec<_> = self.inbox_questions.iter()
                    .filter(|question| question.belongs_to(item_id, asker.as_ref()))
                    .map(|question| question.id).collect();
                cards.push(SessionCard {
                    arena_index,
                    arena: arena.clone(),
                    pane: pane.clone(),
                    item,
                    icon,
                    title: if coordinator_provider.is_some() {
                        task_coordinator::TITLE.to_string()
                    } else {
                        info.title.split_whitespace().collect::<Vec<_>>().join(" ")
                    },
                    status,
                    question_ids,
                    coordinator: coordinator_provider.is_some(),
                    model: model_label,
                });
            }
        }
        cards
    }

    fn render_session_card(
        &mut self,
        card: &SessionCard,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors().clone();
        let item_id = card.item.item_id();
        let arena_index = card.arena_index;
        let focused = window.is_window_active()
            && self.is_active_tab(&card.arena, &card.pane, item_id, cx)
            && card.item.item_focus_handle(cx).contains_focused(window, cx);
        let open_pane = card.pane.clone();
        let open_item = card.item.clone();
        v_flex()
            .flex_shrink_0()
            .min_w_0()
            .gap_2()
            .child(
                h_flex()
                    .id(("overview-session", item_id))
                    .min_w_0()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .border_1()
                    .border_color(if focused { colors.text_accent } else { gpui::transparent_black() })
                    .cursor_pointer()
                    .hover(|row| row.bg(colors.element_hover))
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        this.navigate_to_item(arena_index, &open_pane, open_item.as_ref(), window, cx);
                    }))
                    .child(Icon::new(card.icon).size(IconSize::Small))
                    .child(div().flex_shrink_0().max_w(px(160.)).truncate().child(card.title.clone()))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .text_color(colors.text_muted)
                            .children(card.model.clone()),
                    )
                    .child(
                        Button::new(("overview-status", item_id), card.status).on_click(cx.listener(
                            move |this, event: &ClickEvent, _, cx| {
                                this.agent_activity = Some((item_id, event.position()));
                                cx.notify();
                            },
                        )),
                    )
            )
            .into_any_element()
    }

    fn question_in_scope(&self, question: &InboxQuestion, arena_ids: &[EntityId], paths: &[PathBuf], cx: &App) -> bool {
        if let Some((arena, _, _)) = question.live_tab() {
            return arena_ids.contains(&arena.entity_id())
                || arena.read(cx).working_directory.as_ref().is_some_and(|path| paths.contains(path));
        }
        if let Some(path) = &question.arena_path {
            return paths.contains(path) || self.arenas.iter().any(|arena| arena_ids.contains(&arena.entity_id()) && arena.read(cx).working_directory.as_ref() == Some(path));
        }
        let mut matching = self.arenas.iter().filter(|arena| arena.read(cx).name == question.arena_name);
        let Some(arena) = matching.next() else { return false; };
        matching.next().is_none() && arena_ids.contains(&arena.entity_id())
    }

    /// The scope's questions as one list, like To do: those awaiting an
    /// answer, then those the agent went on assuming, then the answered ones
    /// folded like Done.
    fn render_scope_questions(
        &mut self,
        question_ids: &[u64],
        mut askers: HashMap<u64, QuestionAsker>,
        overview: &task_overview::TaskOverview,
        overview_entity: &Entity<task_overview::TaskOverview>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let styles = QuestionTextStyles::new(window, cx);
        let mut pending: Vec<_> = self
            .collect_inbox_entries(cx)
            .questions
            .into_iter()
            .filter(|row| question_ids.contains(&row.id))
            .collect();
        pending.sort_by_key(|row| row.assumed);
        let answered: Vec<_> = self
            .inbox_questions
            .iter()
            .filter(|question| question_ids.contains(&question.id))
            .filter_map(|question| {
                Some((
                    question.id,
                    question.question.clone(),
                    question.resolution.clone()?,
                ))
            })
            .collect();
        let mut elements = Vec::new();
        for row in pending {
            let asked_by = self.question_asker(row.id, &mut askers);
            let id = row.id;
            elements.push(
                v_flex()
                    .id(SharedString::from(format!("overview-question-{id}")))
                    .anchor_scroll(overview.plans.links.anchor(id))
                    .min_w_0()
                    .flex_shrink_0()
                    .child(self.render_inbox_question(row, asked_by, Some(&styles), Some(&overview.plans.links), cx))
                    .into_any_element()
            );
        }
        if answered.is_empty() {
            return elements;
        }
        let shown = overview.show_answered_questions;
        let overview_entity = overview_entity.clone();
        elements.push(
            Button::new(
                "answered-questions",
                format!(
                    "{} Answered · {}",
                    inbox_todo_view::fold_arrow(shown),
                    answered.len()
                ),
            )
            .on_click(move |_, _, cx| {
                overview_entity.update(cx, |overview, cx| {
                    overview.show_answered_questions = !overview.show_answered_questions;
                    cx.notify();
                })
            })
            .into_any_element(),
        );
        if !shown {
            return elements;
        }
        let border = cx.theme().colors().border_variant;
        for (question_id, question, resolution) in answered.into_iter().rev() {
            let asker_line = self
                .question_asker(question_id, &mut askers)
                .map(|asked_by| self.render_question_asker(question_id, asked_by, cx));
            elements.push(
                v_flex()
                    .id(SharedString::from(format!("answered-question-{question_id}")))
                    .anchor_scroll(overview.plans.links.anchor(question_id))
                    .children(overview.plans.links.buttons(question_id))
                    .gap_1()
                    .p_2()
                    .border_1()
                    .border_color(border)
                    .rounded_md()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(format!("#{question_id} {question}")),
                    )
                    .child(div().text_sm().child(resolution))
                    .children(asker_line)
                    .into_any_element(),
            );
        }
        elements
    }

    /// The live tab's card when the overview has one, otherwise the closed
    /// tab, named the way To do names a closed assignee.
    fn question_asker(
        &self,
        question_id: u64,
        askers: &mut HashMap<u64, QuestionAsker>,
    ) -> Option<QuestionAsker> {
        if let Some(asker) = askers.remove(&question_id) {
            return Some(asker);
        }
        let question = self
            .inbox_questions
            .iter()
            .find(|question| question.id == question_id)?;
        let (icon, name) = match question.asker.as_ref()? {
            InboxAsker::ClaudeSession { .. } => (IconName::AiClaude, "Claude (closed)"),
            InboxAsker::Codex { .. } | InboxAsker::CodexAcp { .. } => {
                (IconName::AiOpenAi, "Codex (closed)")
            }
        };
        Some(QuestionAsker {
            icon: Some(icon),
            label: format!("{name} · {}", question.arena_name),
            tab: None,
        })
    }

    /// The scope's To do list, created once per scope and fed the live state
    /// of its assignees on every render.
    fn render_scope_todos(
        &mut self,
        scope: task_overview::OverviewScope,
        overview: &mut task_overview::TaskOverview,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (AnyElement, HashSet<u64>) {
        let todo_scope = self.todo_scope_for_overview(scope, cx);
        let view = match overview.todo_view.clone() {
            Some(view) => {
                view.update(cx, |view, cx| view.set_scope(todo_scope, window, cx));
                view
            }
            None => {
                let todos = self.inbox_todos.clone();
                let view = cx.new(|cx| {
                    inbox_todo_view::InboxTodoView::new(todos, todo_scope, window, cx)
                });
                cx.subscribe_in(&view, window, Self::handle_inbox_todo_view_event)
                    .detach();
                overview.todo_view = Some(view.clone());
                view
            }
        };
        let assignees = self.assignee_rows(&view, cx);
        let mut pending_sessions: HashMap<u64, inbox_todo_view::PendingSession> = HashMap::new();
        let waiting_ids = self
            .pending_todo_assignments
            .values()
            .map(|pending| pending.todo_id)
            .chain(self.pending_todo_launches.keys().copied());
        for todo_id in waiting_ids {
            pending_sessions.entry(todo_id).or_default().waiting =
                Some("Starting Claude Code… assigned once its session is reported.".to_string());
        }
        for (todo_id, error) in &self.todo_session_errors {
            pending_sessions.entry(*todo_id).or_default().error = Some(error.clone());
        }
        let pending_questions = self.pending_questions();
        let requested_questions = view.update(cx, |view, cx| {
            view.set_assignees(assignees, pending_sessions, cx);
            view.set_overview_links(&mut overview.plans, &pending_questions, cx)
        });
        (view.into_any_element(), requested_questions)
    }

    /// Unanswered `todo ask` questions, for To do to show beside the
    /// proposals of the agents that asked them.
    fn pending_questions(&self) -> Vec<inbox_todo_view::PendingQuestion> {
        self.inbox_questions
            .iter()
            .filter(|question| question.resolution.is_none() && !question.assumed)
            .filter_map(|question| {
                Some(inbox_todo_view::PendingQuestion {
                    id: question.id,
                    asker: question.asker.clone()?,
                    question: question.question.clone(),
                })
            })
            .collect()
    }

    /// Where each assignee of the view's open items is now: its tab title
    /// and agent state, or closed.
    fn assignee_rows(
        &self,
        view: &Entity<inbox_todo_view::InboxTodoView>,
        cx: &App,
    ) -> HashMap<u64, Vec<inbox_todo_view::AssigneeRow>> {
        let colors = cx.theme().colors();
        let status_colors = cx.theme().status();
        let mut rows = HashMap::new();
        for item in view.read(cx).open_items(chrono::Utc::now(), cx) {
            let restoring = self
                .pending_todo_restores
                .get(&item.id)
                .map(|pending| pending.asker().clone());
            let error = self.todo_restore_errors.get(&item.id).cloned();
            let mut entries = Vec::new();
            for assignee in &item.assigned {
                let icon = match &assignee.asker {
                    InboxAsker::ClaudeSession { .. } => Some(IconName::AiClaude),
                    InboxAsker::Codex { .. } | InboxAsker::CodexAcp { .. } => {
                        Some(IconName::AiOpenAi)
                    }
                };
                let live = self
                    .tab_for_asker(&assignee.asker, cx)
                    .and_then(|tab| Some((tab.arena.upgrade()?, tab.item.upgrade()?)));
                let (label, state_color, state_label, status, busy) = match live {
                    Some((arena, tab)) => {
                        let info = self.tab_info(tab.as_ref(), &arena, cx);
                        let (color, label) = match info.state {
                            Some("permission") => (status_colors.warning, "waiting for permission"),
                            Some("running") => (status_colors.success, "running"),
                            Some("ready") => (colors.text_accent, "completed"),
                            Some("error") => (status_colors.error, "error"),
                            _ => (colors.text, "idle"),
                        };
                        let tab_id = tab.item_id();
                        let awaiting_answer = self.inbox_questions.iter().any(|question| {
                            question.resolution.is_none()
                                && !question.assumed
                                && question.tab.as_ref().is_some_and(|tab| tab.item.id() == tab_id)
                        });
                        let status = if awaiting_answer {
                            "Awaiting answer"
                        } else {
                            match info.state {
                                Some("running") => "Running",
                                Some("ready") => "Completed",
                                Some("permission") => "Permission",
                                Some("error") => "Failed",
                                _ => "Idle",
                            }
                        };
                        let busy = matches!(info.state, Some("running" | "permission"));
                        (info.title, Some(color), label, status, busy)
                    }
                    None => (
                        format!("{} · {}", self.assignee_label(assignee, cx), assignee.arena_name),
                        None,
                        "closed",
                        "Closed",
                        false,
                    ),
                };
                entries.push(inbox_todo_view::AssigneeRow {
                    asker: assignee.asker.clone(),
                    label,
                    icon,
                    state_color,
                    state_label,
                    restoring: restoring.as_ref() == Some(&assignee.asker),
                    error: error.clone().filter(|_| restoring.is_none()),
                    status,
                    busy,
                });
            }
            rows.insert(item.id, entries);
        }
        rows
    }

    fn render_arena_row(&mut self, i: usize, cx: &mut Context<Self>) -> AnyElement {
        let Some(arena_entity) = self.arenas.get(i).cloned() else {
            return div().into_any_element();
        };
        let todo_count = self.pending_todo_count(
            &self.todo_scope_for_arena(i, cx),
            &[arena_entity.entity_id()],
            &[],
            cx,
        );
        let arena_entity = &arena_entity;
        let colors = cx.theme().colors();
        let active_index = self.active_arena_index;
                            let arena = arena_entity.read(cx);
                            let is_active = Some(i) == active_index;
                            let status_colors = cx.theme().status();

                            let effective_path = arena.working_directory.clone().or_else(|| {
                                self.project
                                    .read(cx)
                                    .worktrees(cx)
                                    .next()
                                    .map(|wt| wt.read(cx).abs_path().to_path_buf())
                            });

                            let display_path = effective_path.as_ref().and_then(|path| {
                                path.file_name().map(|name| name.to_string_lossy().to_string())
                            });

                            let git_info = effective_path
                                .as_ref()
                                .and_then(|working_dir| self.arena_git_info(working_dir, cx));

                            let entity_id = arena_entity.entity_id();
                            let prs = self.pr_info.get(&entity_id);
                            let multiple_prs = prs.map_or(false, |prs| prs.len() > 1);
                            let tooltip_branch = git_info.as_ref().and_then(|info| info.branch.clone());

                            let mut pr_rows: Vec<(AnyElement, Option<AnyElement>)> = Vec::new();
                            for pr in prs.map(|prs| prs.as_slice()).unwrap_or_default() {
                                let ci_info = self.ci_status.get(&(entity_id, pr.number));
                                let (pr_el, review_el) = self.render_pr_elements(
                                    &format!("arena-pr-{}", arena.id),
                                    pr,
                                    ci_info,
                                    tooltip_branch.as_deref(),
                                    multiple_prs,
                                    is_active,
                                    self.manual_pr_link_for_arena(i, pr),
                                    cx,
                                );
                                pr_rows.push((pr_el, review_el));
                            }
                            let mut pr_rows = pr_rows.into_iter();
                            let first_pr_row = pr_rows.next();
                            let extra_pr_rows: Vec<_> = pr_rows.collect();

                            let project_url = git_info.as_ref().and_then(|info| info.browser_url.clone());

                            div()
                                .id(("arena", arena.id))
                                .px_2()
                                .py_1()
                                .mx_1()
                                .my_px()
                                .rounded_md()
                                .text_color(colors.text)
                                .cursor_pointer()
                                .when(is_active, |d| d.bg(colors.element_selected))
                                .when(!is_active, |d: Stateful<Div>| {
                                    d.hover(|d| d.bg(colors.element_hover))
                                })
                                .child({
                                    let is_renaming = self.renaming_arena.as_ref() == Some(arena_entity);
                                    let permission_infos = self.collect_permission_terminal_infos(arena_entity, cx);
                                    let running_infos = self.collect_running_terminal_infos(arena_entity, cx);
                                    let ready_infos = self.collect_ready_terminal_infos(arena_entity, cx);
                                    let busy_infos = self.collect_busy_terminal_infos(arena_entity, cx);
                                    let error_infos = codex_badge_entries(arena, codex_acp_view::CodexAcpState::Error, cx);
                                    let has_pills = !permission_infos.is_empty()
                                        || !running_infos.is_empty()
                                        || !ready_infos.is_empty()
                                        || !busy_infos.is_empty()
                                        || !error_infos.is_empty() || todo_count > 0;
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .justify_between()
                                        .text_size(rems(0.9375))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .when(is_renaming, |d| d.child(self.rename_editor.clone()))
                                        .when(!is_renaming, |d| {
                                            if is_active {
                                                let arena_for_rename = arena_entity.clone();
                                                d.child(
                                                    div()
                                                        .id(("arena-name", arena.id))
                                                        .cursor_pointer()
                                                        .rounded_sm()
                                                        .hover(|d| d.bg(colors.element_hover))
                                                        .child(arena.name.clone())
                                                        .on_click(cx.listener(
                                                            move |this, _event: &ClickEvent, window, cx| {
                                                                cx.stop_propagation();
                                                                this.start_rename_arena(
                                                                    arena_for_rename.clone(),
                                                                    window,
                                                                    cx,
                                                                );
                                                            },
                                                        ))
                                                )
                                            } else {
                                                d.child(arena.name.clone())
                                            }
                                        })
                                        .when(has_pills, |d| {
                                            d.child(
                                                h_flex()
                                                    .gap_0p5()
                                                    .when(todo_count > 0, |d| {
                                                        d.child(render_arena_pill(("arena-todo-badge", arena.id), todo_count, inbox_todo_color(), colors.surface_background)
                                                            .tooltip(Tooltip::text("Show in Task Overview"))
                                                            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                                                                cx.stop_propagation();
                                                                this.switch_arena(i, window, cx);
                                                                this.set_overview_collapsed(false, cx);
                                                            })))
                                                    })
                                                    .when(!permission_infos.is_empty(), |d| {
                                                        let entries = permission_infos.clone();
                                                        let tooltip_entries = entries.clone();
                                                        d.child(
                                                            render_arena_pill(
                                                                ("arena-permission-badge", arena.id),
                                                                entries.len(),
                                                                status_colors.warning,
                                                                colors.surface_background,
                                                            )
                                                            .cursor_pointer()
                                                            .tooltip(Tooltip::element(move |_window, cx| {
                                                                render_badge_tooltip(&tooltip_entries, cx)
                                                            }))
                                                            .on_click(cx.listener(
                                                                move |this, event: &ClickEvent, window, cx| {
                                                                    cx.stop_propagation();
                                                                    this.switch_arena(i, window, cx);
                                                                    this.deploy_badge_menu(
                                                                        i, entries.clone(), event.position(), window, cx,
                                                                    );
                                                                },
                                                            ))
                                                        )
                                                    })
                                                    .when(!running_infos.is_empty(), |d| {
                                                        let entries = running_infos.clone();
                                                        let tooltip_entries = entries.clone();
                                                        d.child(
                                                            render_arena_pill(
                                                                ("arena-running-badge", arena.id),
                                                                entries.len(),
                                                                status_colors.success,
                                                                colors.surface_background,
                                                            )
                                                            .cursor_pointer()
                                                            .tooltip(Tooltip::element(move |_window, cx| {
                                                                render_badge_tooltip(&tooltip_entries, cx)
                                                            }))
                                                            .on_click(cx.listener(
                                                                move |this, event: &ClickEvent, window, cx| {
                                                                    cx.stop_propagation();
                                                                    this.switch_arena(i, window, cx);
                                                                    this.deploy_badge_menu(
                                                                        i, entries.clone(), event.position(), window, cx,
                                                                    );
                                                                },
                                                            ))
                                                        )
                                                    })
                                                    .when(!ready_infos.is_empty(), |d| {
                                                        let entries = ready_infos.clone();
                                                        let tooltip_entries = entries.clone();
                                                        d.child(
                                                            render_arena_pill(
                                                                ("arena-ready-badge", arena.id),
                                                                entries.len(),
                                                                colors.text_accent,
                                                                colors.surface_background,
                                                            )
                                                            .cursor_pointer()
                                                            .tooltip(Tooltip::element(move |_window, cx| {
                                                                render_badge_tooltip(&tooltip_entries, cx)
                                                            }))
                                                            .on_click(cx.listener(
                                                                move |this, event: &ClickEvent, window, cx| {
                                                                    cx.stop_propagation();
                                                                    this.switch_arena(i, window, cx);
                                                                    this.deploy_badge_menu(
                                                                        i, entries.clone(), event.position(), window, cx,
                                                                    );
                                                                },
                                                            ))
                                                        )
                                                    })
                                                    .when(!error_infos.is_empty(), |d| {
                                                        let entries = error_infos.clone();
                                                        let tooltip_entries = entries.clone();
                                                        d.child(
                                                            render_arena_pill(
                                                                ("arena-acp-error-badge", arena.id),
                                                                entries.len(),
                                                                status_colors.error,
                                                                colors.surface_background,
                                                            )
                                                            .cursor_pointer()
                                                            .tooltip(Tooltip::element(move |_window, cx| {
                                                                render_badge_tooltip(&tooltip_entries, cx)
                                                            }))
                                                            .on_click(cx.listener(
                                                                move |this, event: &ClickEvent, window, cx| {
                                                                    cx.stop_propagation();
                                                                    this.switch_arena(i, window, cx);
                                                                    this.deploy_badge_menu(
                                                                        i, entries.clone(), event.position(), window, cx,
                                                                    );
                                                                },
                                                            ))
                                                        )
                                                    })
                                                    .when(!busy_infos.is_empty(), |d| {
                                                        let entries = busy_infos.clone();
                                                        let tooltip_entries = entries.clone();
                                                        d.child(
                                                            render_arena_pill(
                                                                ("arena-busy-badge", arena.id),
                                                                entries.len(),
                                                                colors.text,
                                                                colors.surface_background,
                                                            )
                                                            .cursor_pointer()
                                                            .tooltip(Tooltip::element(move |_window, cx| {
                                                                render_badge_tooltip(&tooltip_entries, cx)
                                                            }))
                                                            .on_click(cx.listener(
                                                                move |this, event: &ClickEvent, window, cx| {
                                                                    cx.stop_propagation();
                                                                    this.switch_arena(i, window, cx);
                                                                    this.deploy_badge_menu(
                                                                        i, entries.clone(), event.position(), window, cx,
                                                                    );
                                                                },
                                                            ))
                                                        )
                                                    })
                                            )
                                        })
                                })
                                // Row 2: branch/tag/sha (left) + diff stats (right)
                                .child({
                                    let (ref_icon, ref_label) = git_reference_label(git_info.as_ref());
                                    let diff_stats = git_info
                                        .as_ref()
                                        .map(|info| (info.lines_added, info.lines_deleted));
                                    h_flex()
                                        .items_center()
                                        .gap_1()
                                        .text_xs()
                                        .min_h(px(16.0))
                                        .when(!ref_label.is_empty(), |d| {
                                            d.child(
                                                h_flex()
                                                    .min_w_0()
                                                    .flex_shrink_1()
                                                    .items_center()
                                                    .gap_0p5()
                                                    .text_color(colors.text_muted)
                                                    .when_some(ref_icon, |d, icon| {
                                                        d.child(
                                                            Icon::new(icon)
                                                                .size(IconSize::XSmall)
                                                                .color(Color::Muted),
                                                        )
                                                    })
                                                    .child(
                                                        div().min_w_0().truncate().child(ref_label),
                                                    ),
                                            )
                                        })
                                        .child(div().flex_grow_1())
                                        .when_some(diff_stats, |d, (added, deleted)| {
                                            d.child(
                                                h_flex()
                                                    .flex_shrink_0()
                                                    .gap_1()
                                                    .when(added > 0, |d| {
                                                        d.child(
                                                            div()
                                                                .text_color(status_colors.created)
                                                                .child(format!("+{added}")),
                                                        )
                                                    })
                                                    .when(deleted > 0, |d| {
                                                        d.child(
                                                            div()
                                                                .text_color(status_colors.deleted)
                                                                .child(format!("-{deleted}")),
                                                        )
                                                    }),
                                            )
                                        })
                                })
                                // Row 3: directory name (if different from arena name) + PR element (right)
                                .child({
                                    let show_dir = display_path.as_ref()
                                        .map_or(false, |path| path != &arena.name);
                                    h_flex()
                                        .items_center()
                                        .gap_1()
                                        .text_xs()
                                        .min_h(px(16.0))
                                        .when(show_dir, |d| {
                                            let path = display_path.as_ref().cloned().unwrap_or_default();
                                            d.child(
                                                Icon::new(IconName::Folder)
                                                    .size(IconSize::XSmall)
                                                    .color(Color::Muted),
                                            )
                                            .child(
                                                div()
                                                    .text_color(colors.text_muted)
                                                    .child(path),
                                            )
                                        })
                                        .when(first_pr_row.is_some(), |d| {
                                            d.child(div().flex_grow_1())
                                        })
                                        .when_some(first_pr_row, |d, (pr_el, review_el)| {
                                            d.child(pr_el).children(review_el)
                                        })
                                })
                                // Rows 4..N: one row per additional PR when the
                                // branch has several (e.g. develop + master bases).
                                .children(extra_pr_rows.into_iter().map(|(pr_el, review_el)| {
                                    h_flex()
                                        .items_center()
                                        .gap_1()
                                        .text_xs()
                                        .min_h(px(16.0))
                                        .child(div().flex_grow_1())
                                        .child(pr_el)
                                        .children(review_el)
                                }))

                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        this.switch_arena(i, window, cx)
                                    },
                                ))
                                .on_mouse_down(MouseButton::Right, {
                                    let arena_entity = arena_entity.clone();
                                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                                        this.deploy_arena_context_menu(
                                            arena_entity.clone(),
                                            project_url.clone(),
                                            event.position,
                                            window,
                                            cx,
                                        );
                                    })
                                })
            .into_any_element()
    }

    /// Build the PR pill and (optional) review pill for one `PrInfo`. Shared
    /// between arena rows (`show_base` for multi-PR branches, tooltips always
    /// on) and manually-linked task PR rows (no base column, tooltip only
    /// once real status is known — see `render_task_pr_row`).
    fn render_pr_elements(
        &self,
        id_prefix: &str,
        pr: &PrInfo,
        ci: Option<&CiInfo>,
        branch: Option<&str>,
        show_base: bool,
        clickable: bool,
        manual_link: Option<(Uuid, board::PrRef)>,
        cx: &Context<Self>,
    ) -> (AnyElement, Option<AnyElement>) {
        let colors = cx.theme().colors();
        let status_colors = cx.theme().status();
        let is_pr_merged = matches!(pr.status, PrStatus::Merged);

        let ci_icon_element = if is_pr_merged {
            None
        } else {
            ci.map(|ci| {
                let (icon, color) = match &ci.status {
                    CiStatus::AllPassed => (IconName::Check, status_colors.success),
                    CiStatus::Failed => (IconName::XCircleFilled, status_colors.error),
                    CiStatus::PendingWithFailure => (IconName::Circle, status_colors.error),
                    CiStatus::PendingClean => (IconName::Circle, status_colors.warning),
                };
                Icon::new(icon).size(IconSize::Small).color(Color::Custom(color))
            })
        };

        let tooltip_pr = pr.clone();
        let tooltip_ci = ci.cloned();
        let tooltip_branch = branch.map(|branch| branch.to_string());

        let pr_color = match pr.status {
            PrStatus::Draft => colors.text_muted,
            PrStatus::Open => status_colors.success,
            // No semantic purple in StatusColors; matches GitHub's merge color
            PrStatus::Merged => hsla(286.0 / 360.0, 0.51, 0.64, 1.0),
            PrStatus::Closed => status_colors.error,
            PrStatus::Conflicted => status_colors.warning,
        };
        let pr_icon = match pr.status {
            PrStatus::Draft | PrStatus::Open => IconName::GitPullRequest,
            PrStatus::Merged => IconName::GitGraph,
            PrStatus::Closed => IconName::GitPullRequestClosed,
            PrStatus::Conflicted => IconName::GitMergeConflict,
        };
        let url = pr.html_url.clone();
        let pr_el = h_flex()
            .id(SharedString::from(format!("{id_prefix}-{}", pr.number)))
            .gap_1()
            .items_center()
            .px_1()
            .rounded_sm()
            .when(clickable, |d| {
                d.cursor_pointer().hover(|d| d.bg(colors.element_hover))
            })
            .when(pr.provider == PrProvider::Backlog, |d| d.child(backlog_badge()))
            .child(
                Icon::new(pr_icon)
                    .size(IconSize::Small)
                    .color(Color::Custom(pr_color)),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(colors.text_muted)
                    .child(format!("#{}", pr.number)),
            )
            .when_some(ci_icon_element, |d, icon| d.child(icon))
            .when(show_base, |d| {
                d.child(
                    div()
                        .text_xs()
                        .text_color(colors.text_muted)
                        .max_w_20()
                        .truncate()
                        .child(pr.base_ref.clone()),
                )
            })
            .tooltip(Tooltip::element({
                move |_window, cx| {
                    render_pr_tooltip(
                        &tooltip_pr,
                        tooltip_ci.as_ref(),
                        tooltip_branch.as_deref(),
                        cx,
                    )
                }
            }))
            .when(clickable, |d| {
                d.on_click(cx.listener({
                    let url = url.clone();
                    move |_this, _event: &ClickEvent, _window, cx| {
                        cx.stop_propagation();
                        cx.open_url(&url);
                    }
                }))
            })
            .on_mouse_down(
                MouseButton::Right,
                cx.listener({
                    let url = url.clone();
                    move |this, event: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        this.deploy_pr_context_menu(
                            url.to_string(),
                            manual_link.clone(),
                            event.position,
                            window,
                            cx,
                        );
                    }
                }),
            )
            .into_any_element();

        let review_el = if is_pr_merged {
            None
        } else {
            match &pr.review_decision {
                Some(ReviewDecision::Approved) => {
                    Some((IconName::Check, status_colors.success, None))
                }
                Some(ReviewDecision::ChangesRequested) => {
                    Some((IconName::Circle, status_colors.error, None))
                }
                Some(ReviewDecision::ReviewRequired) => {
                    Some((IconName::Circle, status_colors.warning, None))
                }
                None if pr.review_count > 0 => {
                    Some((IconName::Eye, colors.text_muted, Some(pr.review_count.to_string())))
                }
                None => None,
            }
            .map(|(review_icon, review_color, review_label)| {
                let tooltip_reviews = pr.reviews.clone();
                let tooltip_head_sha = pr.head_sha.clone();
                h_flex()
                    .id(SharedString::from(format!("{id_prefix}-review-{}", pr.number)))
                    .gap_0p5()
                    .items_center()
                    .px_1()
                    .rounded_sm()
                    .when(clickable, |d| {
                        d.cursor_pointer().hover(|d| d.bg(colors.element_hover))
                    })
                    .child(
                        Icon::new(review_icon)
                            .size(IconSize::Small)
                            .color(Color::Custom(review_color)),
                    )
                    .when_some(review_label, |d, label| {
                        d.child(
                            div()
                                .text_xs()
                                .text_color(colors.text_muted)
                                .child(label),
                        )
                    })
                    .tooltip(Tooltip::element(move |_window, cx| {
                        render_review_tooltip(&tooltip_reviews, &tooltip_head_sha, cx)
                    }))
                    .when(clickable, |d| {
                        d.on_click(cx.listener(
                            move |_this, _event: &ClickEvent, _window, cx| {
                                cx.stop_propagation();
                                cx.open_url(&url);
                            },
                        ))
                    })
                    .into_any_element()
            })
        };

        (pr_el, review_el)
    }

    /// Whether `item_id` is the tab the user is looking at: the active item of
    /// the active pane of the active arena.
    fn is_active_tab(
        &self,
        arena: &Entity<Arena>,
        pane: &Entity<Pane>,
        item_id: EntityId,
        cx: &App,
    ) -> bool {
        self.active_arena_index.and_then(|index| self.arenas.get(index)) == Some(arena)
            && arena.read(cx).active_pane == *pane
            && pane
                .read(cx)
                .active_item()
                .is_some_and(|item| item.item_id() == item_id)
    }

    fn pending_permission_row(
        &self,
        item: &dyn workspace::ItemHandle,
        cx: &App,
    ) -> Option<InboxPermissionRow> {
        let shell_pid = self.terminal_shell_pid(item, cx)?;
        let session_ids = self.session_state.pid_to_session_id.borrow();
        let session_id = session_ids.get(&shell_pid)?;
        self.inbox_permissions
            .iter()
            .find(|permission| &permission.session_id == session_id)
            .map(|permission| InboxPermissionRow {
                id: permission.id,
                tool_name: permission.tool_name.clone(),
                summary: permission.summary.clone(),
                can_always_allow: permission
                    .suggestions
                    .as_array()
                    .is_some_and(|suggestions| !suggestions.is_empty()),
            })
    }

    fn collect_inbox_entries(&self, cx: &App) -> InboxEntries {
        let mut entries = InboxEntries::default();
        for question in self.inbox_questions.iter().filter(|question| question.resolution.is_none()) {
            let can_resume = question.arena_path.is_some()
                && matches!(
                    question.asker,
                    Some(InboxAsker::ClaudeSession { .. } | InboxAsker::Codex { .. })
                );
            let resume_hint = match (question.live_tab(), &question.asker) {
                (None, _) if can_resume => {
                    Some("Click the question number to resume the session.".to_string())
                }
                (Some(_), _) | (None, None) => None,
                (None, Some(InboxAsker::ClaudeSession { session_id })) => Some(format!(
                    "Tab not open. Resume it with `claude --resume {session_id}`."
                )),
                (None, Some(InboxAsker::Codex { thread_id })) => Some(format!(
                    "Tab not open. Resume it with `agentium tab new --type codex --resume {thread_id}`."
                )),
                (None, Some(InboxAsker::CodexAcp { .. })) => {
                    Some("Tab not open. Open its arena to restore it.".to_string())
                }
            };
            entries.questions.push(InboxQuestionRow {
                id: question.id,
                is_active: question.live_tab().is_some_and(|(arena, pane, item)| {
                    self.is_active_tab(&arena, &pane, item.item_id(), cx)
                }),
                has_tab: question.live_tab().is_some() || can_resume,
                arena_name: question.arena_name.clone(),
                resume_hint,
                question: question.question.clone(),
                context: question.context.clone(),
                options: question
                    .options
                    .iter()
                    .map(|option| (option.label.clone(), option.description.clone()))
                    .collect(),
                recommended: question.recommended,
                assumed: question.assumed,
                error: question.error.clone(),
            });
        }
        let todos = self.inbox_todos.read(cx);
        for completion in &self.inbox_completions {
            let note = (completion.pull_request.is_none() && completion.live_tab().is_none())
                .then_some(
                    if completion.arena_path.is_some()
                        && matches!(
                            completion.asker,
                            Some(InboxAsker::Codex { .. } | InboxAsker::ClaudeSession { .. })
                        )
                    {
                        "click to resume"
                    } else {
                        "tab not open"
                    },
                );
            let lane = if completion.failure.is_some() {
                &mut entries.failed
            } else {
                &mut entries.completed
            };
            lane.push(InboxCompletionRow {
                id: completion.id,
                is_active: completion.live_tab().is_some_and(|(arena, pane, item)| {
                    self.is_active_tab(&arena, &pane, item.item_id(), cx)
                }),
                title: completion.title.clone(),
                detail: completion.detail.clone(),
                arena_name: completion.arena_name.clone(),
                completed_at: completion.completed_at,
                confirmed: completion.confirmed_at.is_some(),
                note,
                failure: completion.failure.clone(),
                todo_count: completion.asker.as_ref().map_or(0, |asker| {
                    todos
                        .items()
                        .iter()
                        .filter(|item| item.is_open() && item.is_assigned_to(asker))
                        .count()
                }),
            });
        }
        // One row per task (or task-less arena) that has open items.
        let mut todo_rows: Vec<(task_overview::OverviewScope, InboxTodoRow)> = Vec::new();
        let now = chrono::Utc::now();
        for item in todos.items().iter().filter(|item| item.counts_as_pending(now)) {
            let Some(scope) = self.overview_scope_for_todo(item, cx) else {
                continue;
            };
            let note = self.todo_restore_errors.get(&item.id).cloned().or_else(|| {
                self.pending_todo_restores
                    .contains_key(&item.id)
                    .then(|| "restoring a tab…".to_string())
            });
            match todo_rows.iter_mut().find(|(candidate, _)| *candidate == scope) {
                Some((_, row)) => {
                    row.item_count += 1;
                    row.updated_at = row.updated_at.max(item.updated_at);
                    row.note = row.note.take().or(note);
                }
                None => {
                    let title = match scope {
                        task_overview::OverviewScope::Task(task_id) => self
                            .board
                            .tasks
                            .iter()
                            .find(|task| task.id == task_id)
                            .map(|task| task.title.clone())
                            .unwrap_or_else(|| item.arena_name.clone()),
                        task_overview::OverviewScope::Arena(_) => item.arena_name.clone(),
                    };
                    todo_rows.push((
                        scope,
                        InboxTodoRow {
                            scope,
                            title,
                            item_count: 1,
                            updated_at: item.updated_at,
                            note,
                        },
                    ));
                }
            }
        }
        entries.todos.extend(todo_rows.into_iter().map(|(_, row)| row));
        for (arena_index, arena_entity) in self.arenas.iter().enumerate() {
            let arena_name = arena_entity.read(cx).name.clone();
            let to_entry = |info: BadgeEntryInfo| InboxEntry {
                arena_index,
                arena_name: arena_name.clone(),
                is_active: self.is_active_tab(arena_entity, &info.pane, info.item.item_id(), cx),
                permission: self.pending_permission_row(info.item.as_ref(), cx),
                info,
            };
            entries.permission.extend(
                self.collect_permission_terminal_infos(arena_entity, cx)
                    .into_iter()
                    .map(to_entry),
            );
            entries.in_progress.extend(
                self.collect_running_terminal_infos(arena_entity, cx)
                    .into_iter()
                    .map(to_entry),
            );
        }
        entries
    }

    fn render_agent_activity_popover(
        &self,
        item_id: EntityId,
        position: Point<Pixels>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let colors = cx.theme().colors().clone();
        let mut entries = self.collect_inbox_entries(cx);
        entries.questions.retain(|row| {
            self.inbox_questions.iter().any(|question| {
                question.id == row.id
                    && question
                        .tab
                        .as_ref()
                        .is_some_and(|tab| tab.item.id() == item_id)
            })
        });
        entries
            .permission
            .retain(|entry| entry.info.item.item_id() == item_id);
        entries
            .in_progress
            .retain(|entry| entry.info.item.item_id() == item_id);
        entries.completed.retain(|row| {
            self.inbox_completions.iter().any(|completion| {
                completion.id == row.id
                    && completion
                        .tab
                        .as_ref()
                        .is_some_and(|tab| tab.item.id() == item_id)
            })
        });
        entries.failed.retain(|row| {
            self.inbox_completions.iter().any(|completion| {
                completion.id == row.id
                    && completion
                        .tab
                        .as_ref()
                        .is_some_and(|tab| tab.item.id() == item_id)
            })
        });
        entries.todos.clear();
        let empty = entries.questions.is_empty()
            && entries.permission.is_empty()
            && entries.in_progress.is_empty()
            && entries.completed.is_empty()
            && entries.failed.is_empty();
        let title = inbox_todo_view::find_item_location(&self.arenas, item_id, cx)
            .map(|(_, _, item)| item.tab_content_text(0, cx))
            .unwrap_or_else(|| "Agent activity".into());
        deferred(
            anchored().position(position).anchor(Anchor::TopLeft).child(
                v_flex()
                    .id("agent-activity")
                    .occlude()
                    .w(px(440.0))
                    .max_h(px(600.0))
                    .p_2()
                    .border_1()
                    .border_color(colors.border)
                    .rounded_md()
                    .bg(colors.elevated_surface_background)
                    .shadow_lg()
                    .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                        this.agent_activity = None;
                        cx.notify();
                    }))
                    .child(h_flex().justify_between().child(Label::new(title)).child(
                        Button::new("close-agent-activity", "Close").on_click(cx.listener(
                            |this, _, _, cx| {
                                this.agent_activity = None;
                                cx.notify();
                            },
                        )),
                    ))
                    .when(empty, |element| {
                        element.child(Label::new("No pending activity").color(Color::Muted))
                    })
                    .child(self.render_agent_activity(entries, cx)),
            ),
        )
        .with_priority(1)
    }

    fn render_agent_activity(&self, entries: InboxEntries, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().colors().clone();
        let status_colors = cx.theme().status().clone();

        let lane_header = |label: &'static str, count: usize, swatch: Hsla| {
            h_flex()
                .gap_1p5()
                .px_1()
                .pt_2()
                .pb_0p5()
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .child(div().size_2().rounded_sm().bg(swatch))
                .child(label)
                .child(
                    div()
                        .text_color(colors.text_muted)
                        .child(count.to_string()),
                )
        };
        let render_rows = |lane: &'static str, lane_entries: Vec<InboxEntry>, cx: &mut Context<Self>| {
            let is_in_progress = lane == "in-progress";
            lane_entries
                .into_iter()
                .enumerate()
                .map(|(row_index, entry)| {
                    let InboxEntry {
                        arena_index,
                        arena_name,
                        info,
                        is_active,
                        permission,
                    } = entry;
                    let primary = prompt_label(&info.primary);
                    let secondary = if info.secondary.is_empty() {
                        arena_name
                    } else {
                        format!("{arena_name} · {}", truncate_for_menu(&info.secondary))
                    };
                    v_flex()
                        .id(SharedString::from(format!("inbox-{lane}-{row_index}")))
                        .when(is_in_progress, |d| d.opacity(0.7))
                        .mx_1()
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .bg(if is_active {
                            colors.element_selected
                        } else {
                            colors.element_background
                        })
                        .cursor_pointer()
                        .hover(|d| d.bg(colors.element_hover))
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::SEMIBOLD)
                                .truncate()
                                .child(primary),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(colors.text_muted)
                                .truncate()
                                .child(secondary),
                        )
                        .when_some(permission, |d, permission| {
                            d.child(render_inbox_permission(permission, &colors, cx))
                        })
                        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                            this.navigate_to_item(
                                arena_index,
                                &info.pane,
                                info.item.as_ref(),
                                window,
                                cx,
                            );
                        }))
                        .into_any_element()
                })
                .collect::<Vec<_>>()
        };

        let question_count = entries.questions.len();
        let question_rows = entries
            .questions
            .into_iter()
            .map(|row| {
                div()
                    .mx_1()
                    .child(self.render_inbox_question(row, None, None, None, cx))
                    .into_any_element()
            })
            .collect::<Vec<_>>();
        let permission_count = entries.permission.len();
        let failed_count = entries.failed.len();
        let failed_rows = entries
            .failed
            .into_iter()
            .map(|row| self.render_inbox_completion(row, cx))
            .collect::<Vec<_>>();
        let todo_count = entries.todos.len();
        let todo_rows = entries
            .todos
            .into_iter()
            .map(|row| self.render_inbox_todo(row, cx))
            .collect::<Vec<_>>();
        let completed_count = entries.completed.len();
        let permission_rows = render_rows("permission", entries.permission, cx);
        let in_progress_count = entries.in_progress.len();
        let in_progress_rows = render_rows("in-progress", entries.in_progress, cx);
        let completed_rows = entries
            .completed
            .into_iter()
            .map(|row| self.render_inbox_completion(row, cx))
            .collect::<Vec<_>>();

        v_flex()
            .id("agent-activity-list")
            .flex_1()
            .overflow_y_scroll()
            .gap_1()
            .px_1()
            .when(!question_rows.is_empty(), |d| {
                d.child(lane_header("Needs decision", question_count, inbox_decision_color()))
                    .children(question_rows)
            })
            .when(!permission_rows.is_empty(), |d| {
                d.child(lane_header("Needs permission", permission_count, status_colors.warning))
                    .children(permission_rows)
            })
            .when(!failed_rows.is_empty(), |d| {
                d.child(lane_header("Failed", failed_count, status_colors.error))
                    .children(failed_rows)
            })
            .when(!todo_rows.is_empty(), |d| {
                d.child(lane_header("To do", todo_count, inbox_todo_color()))
                    .children(todo_rows)
            })
            .when(!completed_rows.is_empty(), |d| {
                d.child(lane_header("Completed", completed_count, colors.text_accent))
                    .children(completed_rows)
            })
            .when(!in_progress_rows.is_empty(), |d| {
                d.child(lane_header("In progress", in_progress_count, status_colors.success))
                    .children(in_progress_rows)
            })
            .into_any_element()
    }

    fn render_inbox_todo(&self, row: InboxTodoRow, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().colors().clone();
        let scope = row.scope;
        let title = truncate_for_menu(&row.title);
        let detail = format!(
            "{} {} · {}",
            row.item_count,
            if row.item_count == 1 { "item" } else { "items" },
            row.updated_at.with_timezone(&chrono::Local).format("%m-%d %H:%M"),
        );
        let row_id = match scope {
            task_overview::OverviewScope::Task(task_id) => format!("inbox-todo-task-{task_id}"),
            task_overview::OverviewScope::Arena(entity_id) => format!("inbox-todo-arena-{entity_id:?}"),
        };
        h_flex()
            .id(SharedString::from(row_id))
            .mx_1()
            .px_2()
            .py_1()
            .gap_1()
            .rounded_md()
            .bg(colors.element_background)
            .cursor_pointer()
            .hover(|d| d.bg(colors.element_hover))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .truncate()
                            .child(title),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(colors.text_muted)
                            .truncate()
                            .child(detail),
                    )
                    .when_some(row.note, |d, note| {
                        d.child(div().text_xs().text_color(colors.text_accent).child(note))
                    }),
            )
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                this.show_overview_scope(scope, window, cx);
            }))
            .into_any_element()
    }

    fn render_inbox_completion(&self, row: InboxCompletionRow, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().colors().clone();
        let error_color = cx.theme().status().error;
        let completion_id = row.id;
        let title = prompt_label(&row.title);
        let mut detail = format!(
            "{} · {}",
            row.completed_at.with_timezone(&chrono::Local).format("%m-%d %H:%M"),
            row.arena_name
        );
        if !row.detail.is_empty() {
            detail.push_str(" · ");
            detail.push_str(&truncate_for_menu(&row.detail));
        }
        h_flex()
            .id(SharedString::from(format!("inbox-completion-{completion_id}")))
            .when(row.confirmed, |d| d.opacity(0.6))
            .mx_1()
            .px_2()
            .py_1()
            .gap_1()
            .rounded_md()
            .bg(if row.is_active {
                colors.element_selected
            } else {
                colors.element_background
            })
            .cursor_pointer()
            .hover(|d| d.bg(colors.element_hover))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        h_flex()
                            .gap_1()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .truncate()
                                    .child(title),
                            )
                            .when(row.todo_count > 0, |d| {
                                d.child(
                                    div()
                                        .flex_none()
                                        .px_1p5()
                                        .rounded_md()
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(inbox_todo_color())
                                        .bg(inbox_todo_color().opacity(0.15))
                                        .child(format!("To do {}", row.todo_count)),
                                )
                            }),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(colors.text_muted)
                            .truncate()
                            .child(detail),
                    )
                    .when_some(row.failure, |d, failure| {
                        d.child(
                            div()
                                .text_xs()
                                .text_color(error_color)
                                .truncate()
                                .child(failure),
                        )
                    })
                    .when_some(row.note, |d, note| {
                        d.child(div().text_xs().text_color(colors.text_accent).child(note))
                    }),
            )
            .child(
                IconButton::new(
                    SharedString::from(format!("inbox-completion-{completion_id}-dismiss")),
                    IconName::Close,
                )
                .icon_size(IconSize::Small)
                .tooltip(Tooltip::text("Dismiss"))
                .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
                    cx.stop_propagation();
                    this.dismiss_inbox_completion(completion_id, cx);
                })),
            )
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                this.open_inbox_completion(completion_id, window, cx);
            }))
            .into_any_element()
    }

    fn render_inbox_question(
        &self,
        row: InboxQuestionRow,
        asked_by: Option<QuestionAsker>,
        // `None` shows plain text. The Agent activity popover passes it: a
        // question it shows may be in Task Overview too, and two elements of
        // one Markdown entity would both move its selection.
        styles: Option<&QuestionTextStyles>,
        plan_links: Option<&task_overview::PlanLinks>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors().clone();
        let status_colors = cx.theme().status().clone();
        let question_id = row.id;
        let selectable = styles.is_some();
        let text = |part: QuestionText, plain: Div, source: String| {
            styles
                .and_then(|styles| self.render_question_text(question_id, part, styles.for_part(part)))
                .unwrap_or_else(|| plain.min_w_0().child(source).into_any_element())
        };
        let has_options = !row.options.is_empty();
        let selected = self.inbox_questions.iter().find(|question| question.id == question_id).and_then(|question| question.selected_option);
        let has_note = self.inbox_note_editors.get(&question_id).is_some_and(|editor| !editor.read(cx).text(cx).trim().is_empty());
        let option_buttons = row
            .options
            .into_iter()
            .enumerate()
            .map(|(option_index, (label, description))| {
                let is_recommended = row.recommended == Some(option_index);
                v_flex()
                    .id(SharedString::from(format!(
                        "inbox-question-{question_id}-option-{option_index}"
                    )))
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .border_1()
                    .border_color(if selected == Some(option_index) {
                        inbox_decision_color()
                    } else {
                        colors.border
                    })
                    .cursor_pointer()
                    .hover(|d| d.bg(colors.element_hover))
                    .child(
                        h_flex()
                            .gap_1()
                            .text_sm()
                            .child(
                                div()
                                    .flex_none()
                                    .text_color(colors.text_muted)
                                    .child(format!("{}.", option_index + 1)),
                            )
                            .child(text(QuestionText::OptionLabel(option_index), div(), label))
                            .when(is_recommended, |d| {
                                d.child(
                                    div()
                                        .flex_none()
                                        .text_xs()
                                        .text_color(inbox_decision_color())
                                        .child(if row.assumed {
                                            "assumed · agent continues"
                                        } else {
                                            "recommended"
                                        }),
                                )
                            }),
                    )
                    .when_some(description, |d, description| {
                        d.child(text(
                            QuestionText::OptionDescription(option_index),
                            div().text_xs().text_color(colors.text_muted),
                            description,
                        ))
                    })
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        if selectable && this.question_option_has_selection(question_id, option_index, cx) {
                            return;
                        }
                        if let Some(question) = this.inbox_questions.iter_mut().find(|question| question.id == question_id) {
                            question.selected_option = Some(option_index);
                        }
                        cx.notify();
                    }))
                    .into_any_element()
            })
            .collect::<Vec<_>>();

        v_flex()
            .px_2()
            .py_1()
            .gap_1()
            .rounded_md()
            .border_1()
            .border_color(if row.is_active {
                colors.text_accent
            } else {
                gpui::transparent_black()
            })
            .bg(colors.element_background)
            .child(
                h_flex()
                    .gap_2()
                    .items_start()
                    .when_some(plan_links, |row, links| row.children(links.buttons(question_id)))
                    .child({
                        // The number, not the title, opens the asking tab:
                        // a click on the title would also end every drag
                        // that selects it.
                        let number = h_flex()
                            .id(SharedString::from(format!("inbox-question-{question_id}")))
                            .flex_none()
                            .when_some(styles, |d, styles| d.h(styles.title_line_height))
                            .text_xs()
                            .text_color(colors.text_muted)
                            .child(format!("#{question_id}"));
                        if row.has_tab {
                            number
                                .cursor_pointer()
                                .hover(|d| d.text_color(colors.text_accent))
                                .tooltip(Tooltip::text("Open the asking tab"))
                                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                                    this.open_inbox_question(question_id, window, cx);
                                }))
                        } else {
                            number
                        }
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(text(
                                QuestionText::Title,
                                div().text_sm().font_weight(FontWeight::SEMIBOLD),
                                row.question,
                            )),
                    )
                    .child(
                        Button::new(
                            SharedString::from(format!("inbox-question-{question_id}-send")),
                            "Go",
                        )
                        .label_size(LabelSize::Small)
                        .disabled(if has_options {
                            selected.is_none()
                        } else {
                            !has_note
                        })
                        .on_click(cx.listener(
                            move |this, _: &ClickEvent, window, cx| {
                                this.answer_inbox_question(question_id, selected, window, cx);
                            },
                        )),
                    )
                    .child({
                        // Skip closes the question at once, with nothing to
                        // undo it, unlike a To do item's Skip that waits for
                        // the batch button; the menu asks a second time.
                        let app = cx.entity().downgrade();
                        PopoverMenu::new(SharedString::from(format!(
                            "inbox-question-{question_id}-skip-menu"
                        )))
                        .menu(move |window, cx| {
                            let app = app.clone();
                            Some(ContextMenu::build(window, cx, move |menu, _, _| {
                                menu.entry("Skip without answering", None, move |_, cx| {
                                    app.update(cx, |this, cx| {
                                        this.dismiss_inbox_question(question_id, cx)
                                    })
                                    .log_err();
                                })
                            }))
                        })
                        .trigger(
                            Button::new(
                                SharedString::from(format!("inbox-question-{question_id}-dismiss")),
                                "Skip",
                            )
                            .label_size(LabelSize::Small),
                        )
                        .anchor(Anchor::TopRight)
                        .attach(Anchor::BottomRight)
                    }),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(colors.text_muted)
                    .child(row.arena_name),
            )
            .when_some(row.context, |d, context| {
                d.child(text(QuestionText::Context, div().text_xs(), context))
            })
            .children(option_buttons)
            .when_some(self.inbox_note_editors.get(&question_id).cloned(), |d, editor| {
                d.child(
                    div()
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .border_1()
                        .border_color(colors.border)
                        .text_sm()
                        .child(editor),
                )
            })
            .when_some(row.resume_hint, |d, hint| {
                d.child(
                    div()
                        .text_xs()
                        .text_color(status_colors.warning)
                        .child(hint),
                )
            })
            .when_some(row.error, |d, error| {
                d.child(
                    div()
                        .text_xs()
                        .text_color(status_colors.error)
                        .child(error),
                )
            })
            .when_some(asked_by, |d, asked_by| {
                d.child(self.render_question_asker(question_id, asked_by, cx))
            })
            .into_any_element()
    }

    fn render_question_asker(
        &self,
        question_id: u64,
        asked_by: QuestionAsker,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let hover = cx.theme().colors().element_hover;
        let chip = inbox_todo_view::agent_chip(
            SharedString::from(format!("inbox-question-{question_id}-asker")),
            None,
            asked_by.icon,
            asked_by.label,
            asked_by.tab.is_some(),
            if asked_by.tab.is_some() {
                "Click to open the tab".to_string()
            } else {
                "Tab closed".to_string()
            },
            cx,
        );
        let chip = match asked_by.tab {
            Some((arena_index, pane, item)) => chip
                .cursor_pointer()
                .hover(move |d| d.bg(hover))
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.navigate_to_item(arena_index, &pane, item.as_ref(), window, cx);
                }))
                .into_any_element(),
            None => chip.into_any_element(),
        };
        inbox_todo_view::asked_by_line(cx).child(chip)
    }

    /// Presence of each agent state across the task's open arenas, for the
    /// sidebar dots.
    fn task_status_dots(&self, worktrees: &[WorktreeRow], cx: &App) -> TaskStatusDots {
        let mut dots = TaskStatusDots::default();
        for row in worktrees {
            let WorktreeRow::Live { arena_index } = row else {
                continue;
            };
            let Some(arena_entity) = self.arenas.get(*arena_index) else {
                continue;
            };
            let index = *arena_index;
            dots.permission
                .add(index, self.collect_permission_terminal_infos(arena_entity, cx));
            dots.running
                .add(index, self.collect_running_terminal_infos(arena_entity, cx));
            dots.ready
                .add(index, self.collect_ready_terminal_infos(arena_entity, cx));
            dots.busy
                .add(index, self.collect_busy_terminal_infos(arena_entity, cx));
            dots.error.add(
                index,
                codex_badge_entries(
                    arena_entity.read(cx),
                    codex_acp_view::CodexAcpState::Error,
                    cx,
                ),
            );
        }
        dots
    }

    /// The dot left of a task's name: only its most urgent agent state, so
    /// the eye lands on the tasks that need the user. Its slot is kept when
    /// there is no dot, so task names line up.
    fn render_task_state_dot(
        &self,
        task_id: Uuid,
        dots: &TaskStatusDots,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let colors = cx.theme().colors().clone();
        let status_colors = cx.theme().status().clone();
        let dot = dots.most_urgent().and_then(|state| {
            let color = match state {
                TaskDotState::Permission => status_colors.warning,
                TaskDotState::Error => status_colors.error,
                TaskDotState::Ready => colors.text_accent,
                TaskDotState::Running => status_colors.success,
            };
            self.render_task_dot(
                task_id,
                state.name(),
                dots.get(state),
                color,
                dots.others_than(state),
                cx,
            )
        });
        div().size(px(18.0)).flex_shrink_0().children(dot)
    }

    /// Clicking a dot shows the task and opens the same terminal menu as
    /// the per-arena badge.
    fn render_task_dot(
        &self,
        task_id: Uuid,
        name: &'static str,
        dot: &TaskStateDot,
        color: Hsla,
        others: Option<String>,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let first_arena = dot.entries.first().map(|(index, _)| *index)?;
        let spans_arenas = dot.entries.iter().any(|(index, _)| *index != first_arena);
        let entries: Vec<(usize, BadgeEntryInfo)> = dot
            .entries
            .iter()
            .map(|(index, info)| {
                let mut info = info.clone();
                if spans_arenas && let Some(arena) = self.arenas.get(*index) {
                    info.secondary =
                        secondary_with_arena_name(&arena.read(cx).name, &info.secondary);
                }
                (*index, info)
            })
            .collect();
        let tooltip_entries: Vec<BadgeEntryInfo> =
            entries.iter().map(|(_, info)| info.clone()).collect();
        let hover = cx.theme().colors().element_hover;
        // The hit area is larger than the dot: an 8px target was too small
        // to click reliably.
        Some(
            div()
                .id(SharedString::from(format!("task-dot-{name}-{task_id}")))
                .size(px(18.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded_sm()
                .hover(|hit_area| hit_area.bg(hover))
                .cursor_pointer()
                .child(div().size(px(10.0)).rounded_full().bg(color))
                .tooltip(Tooltip::element(move |_window, cx| {
                    v_flex()
                        .gap_1()
                        .child(render_badge_tooltip(&tooltip_entries, cx))
                        .when_some(others.clone(), |column, others| {
                            column.child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().colors().text_muted)
                                    .child(others),
                            )
                        })
                        .into_any_element()
                }))
                .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                    cx.stop_propagation();
                    // The arena changes only when an entry is picked: the
                    // entries can live in any of the task's arenas.
                    this.select_task(task_id, window, cx);
                    this.deploy_badge_menu_across_arenas(
                        entries.clone(),
                        event.position(),
                        window,
                        cx,
                    );
                }))
                .into_any_element(),
        )
    }

    /// Open To do items in `todo_scope` plus unanswered questions of the
    /// arenas; the same count the per-arena badge shows.
    fn pending_todo_count(
        &self,
        todo_scope: &inbox_todo_view::TodoScope,
        arena_ids: &[EntityId],
        paths: &[PathBuf],
        cx: &App,
    ) -> usize {
        let now = chrono::Utc::now();
        self.inbox_todos
            .read(cx)
            .items()
            .iter()
            .filter(|item| item.counts_as_pending(now) && todo_scope.contains(item))
            .count()
            + self
                .inbox_questions
                .iter()
                .filter(|question| {
                    question.resolution.is_none()
                        && self.question_in_scope(question, arena_ids, paths, cx)
                })
                .count()
    }

    /// The row heading one arena in the overview column: name (click to
    /// rename while active), branch, directory and PRs. Replaces the arena
    /// rows the sidebar used to show under each task.
    fn render_overview_arena_row(
        &mut self,
        arena_index: usize,
        arena_entity: &Entity<Arena>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors().clone();
        let arena = arena_entity.read(cx);
        let arena_id = arena.id;
        let entity_id = arena_entity.entity_id();
        let name = arena.name.clone();
        let is_active = Some(arena_index) == self.active_arena_index;
        let is_renaming = self.renaming_arena.as_ref() == Some(arena_entity);
        let directory = arena
            .working_directory
            .as_ref()
            .and_then(|path| path.file_name().map(|name| name.to_string_lossy().to_string()));
        let git_info = arena
            .working_directory
            .as_ref()
            .and_then(|working_dir| self.arena_git_info(working_dir, cx));
        let (ref_icon, ref_label) = git_reference_label(git_info.as_ref());
        let diff_stats = git_info
            .as_ref()
            .map(|info| (info.lines_added, info.lines_deleted))
            .filter(|(added, deleted)| *added > 0 || *deleted > 0);
        let changes_arena = arena_entity.clone();
        let menu_arena = arena_entity.clone();
        let rename_arena = arena_entity.clone();

        v_flex()
            .id(("overview-arena", arena_id))
            .flex_shrink_0()
            .min_w_0()
            .gap_1()
            .px_2()
            .py_1()
            .rounded_md()
            .when(is_active, |d| d.bg(colors.element_background))
            .when(!is_active, |d| d.hover(|d| d.bg(colors.element_hover)))
            .cursor_pointer()
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(if is_renaming {
                        div().flex_1().child(self.rename_editor.clone()).into_any_element()
                    } else if is_active {
                        div()
                            .id(("overview-arena-name", arena_id))
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_lg()
                            .rounded_sm()
                            .hover(|d| d.bg(colors.element_hover))
                            .tooltip(Tooltip::text("Click to rename"))
                            .child(name)
                            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                                cx.stop_propagation();
                                this.start_rename_arena(rename_arena.clone(), window, cx);
                            }))
                            .into_any_element()
                    } else {
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_lg()
                            .child(name)
                            .into_any_element()
                    })
                    .child(
                        Button::new(("overview-changes", entity_id), "Changes").on_click(
                            cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.switch_arena(arena_index, window, cx);
                                changes_arena
                                    .update(cx, |arena, cx| arena.add_diff_view(window, cx));
                            }),
                        ),
                    )
                    .child({
                        // The same menu as the tab bar's +, anchored to this
                        // row. Opening it switches to the arena first, so the
                        // actions reach that arena's handlers once the menu
                        // entry is picked (by then the arena has rendered).
                        let app = cx.entity().downgrade();
                        let menu_arena = arena_entity.clone();
                        PopoverMenu::new(("overview-arena-new-menu", entity_id))
                            .menu(move |window, cx| {
                                if let Some(app) = app.upgrade() {
                                    app.update(cx, |this, cx| {
                                        this.switch_arena(arena_index, window, cx);
                                    });
                                }
                                let focus_handle = menu_arena.read(cx).active_pane.focus_handle(cx);
                                Some(ContextMenu::build(window, cx, |menu, _, _| {
                                    menu.key_context("AgentiumNewItemMenu")
                                        .context(focus_handle)
                                        .action("Claude Code", NewClaudeCode.boxed_clone())
                                        .action("Codex", NewCodex.boxed_clone())
                                        .action("Codex (ACP)", NewCodexAcp.boxed_clone())
                                        .action("Resume Agent Session…", ResumeAgentSession.boxed_clone())
                                        .action("Resume Codex (ACP)…", ResumeCodexConversation.boxed_clone())
                                        .action("Terminal", workspace::NewTerminal::default().boxed_clone())
                                        .action("Git Status", NewGitStatus.boxed_clone())
                                        .action("Git Graph", NewGitGraph.boxed_clone())
                                        .action("Git Diff", NewDiffView.boxed_clone())
                                        .action("Git Diff (Branch)", NewBranchDiff.boxed_clone())
                                        .action("Project Search", NewProjectSearch.boxed_clone())
                                        .action("File Browser", NewFileBrowser.boxed_clone())
                                }))
                            })
                            .trigger_with_tooltip(
                                IconButton::new(("overview-arena-new", entity_id), IconName::Plus)
                                    .icon_size(IconSize::Small),
                                Tooltip::text("New tab in this arena…"),
                            )
                            .anchor(Anchor::TopRight)
                    }),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .text_xs()
                    .text_color(colors.text_muted)
                    .when(!ref_label.is_empty(), |row| {
                        row.child(
                            h_flex()
                                .min_w_0()
                                .gap_0p5()
                                .items_center()
                                .when_some(ref_icon, |row, icon| {
                                    row.child(
                                        Icon::new(icon).size(IconSize::XSmall).color(Color::Muted),
                                    )
                                })
                                .child(div().min_w_0().truncate().child(ref_label)),
                        )
                    })
                    .when_some(directory, |row, directory| {
                        row.child(
                            h_flex()
                                .min_w_0()
                                .gap_0p5()
                                .items_center()
                                .child(
                                    Icon::new(IconName::Folder)
                                        .size(IconSize::XSmall)
                                        .color(Color::Muted),
                                )
                                .child(div().min_w_0().truncate().child(directory)),
                        )
                    })
                    .child(div().flex_grow_1())
                    .when_some(diff_stats, |row, (added, deleted)| {
                        let status_colors = cx.theme().status();
                        row.child(
                            h_flex()
                                .flex_shrink_0()
                                .gap_1()
                                .when(added > 0, |d| {
                                    d.child(
                                        div()
                                            .text_color(status_colors.created)
                                            .child(format!("+{added}")),
                                    )
                                })
                                .when(deleted > 0, |d| {
                                    d.child(
                                        div()
                                            .text_color(status_colors.deleted)
                                            .child(format!("-{deleted}")),
                                    )
                                }),
                        )
                    }),
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                this.switch_arena(arena_index, window, cx);
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    let browser_url = menu_arena
                        .read(cx)
                        .working_directory
                        .as_ref()
                        .and_then(|working_dir| this.arena_git_info(working_dir, cx))
                        .and_then(|info| info.browser_url);
                    this.deploy_arena_context_menu(
                        menu_arena.clone(),
                        browser_url,
                        event.position,
                        window,
                        cx,
                    );
                }),
            )
            .into_any_element()
    }

    fn render_task_list(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().colors().clone();

        struct TaskData {
            id: Uuid,
            title: String,
            status: Option<String>,
            worktree_paths: Vec<PathBuf>,
            worktrees: Vec<WorktreeRow>,
        }
        let tasks: Vec<TaskData> = self
            .board
            .active_tasks()
            .map(|task| TaskData {
                id: task.id,
                title: task.title.clone(),
                status: task.status.clone(),
                worktree_paths: task.worktrees.clone(),
                worktrees: self
                    .board_cache
                    .task_worktrees
                    .get(&task.id)
                    .cloned()
                    .unwrap_or_default(),
            })
            .collect();
        let unassigned = self.board_cache.unassigned_arenas.clone();

        let mut list = div().id("task-list").flex_1().overflow_y_scroll();

        if tasks.is_empty() {
            list = list.child(
                div()
                    .px_2()
                    .py_2()
                    .text_xs()
                    .text_color(colors.text_muted)
                    .child("No tasks yet"),
            );
        }

        for task in tasks {
            let task_id = task.id;
            let is_renaming = self.renaming_task == Some(task_id);
            let is_selected = self.selected_task == Some(task_id);
            let live_arena_ids: Vec<EntityId> = task
                .worktrees
                .iter()
                .filter_map(|row| match row {
                    WorktreeRow::Live { arena_index } => {
                        self.arenas.get(*arena_index).map(|arena| arena.entity_id())
                    }
                    WorktreeRow::Closed { .. } | WorktreeRow::Missing { .. } => None,
                })
                .collect();
            let dots = self.task_status_dots(&task.worktrees, cx);
            let todo_count = self.pending_todo_count(
                &self.todo_scope_for_task(task_id, cx),
                &live_arena_ids,
                &task.worktree_paths,
                cx,
            );
            let header = h_flex()
                .id(SharedString::from(format!("task-header-{task_id}")))
                .px_2()
                .py_1()
                .gap_1()
                .items_center()
                .cursor_pointer()
                .when(is_selected, |d| d.bg(colors.element_selected))
                .when(!is_selected, |d| d.hover(|d| d.bg(colors.element_hover)))
                .child(self.render_task_state_dot(task_id, &dots, cx))
                .child(if is_renaming {
                    div()
                        .flex_1()
                        .child(self.task_rename_editor.clone())
                        .into_any_element()
                } else {
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(task.title.clone())
                        .into_any_element()
                })
                .children(task.status.map(|status| {
                    div()
                        .flex_none()
                        .max_w(relative(0.4))
                        .truncate()
                        .text_xs()
                        .text_color(colors.text_muted)
                        .child(status)
                }))
                .children(self.render_task_dot(
                    task_id,
                    "busy",
                    &dots.busy,
                    colors.text,
                    None,
                    cx,
                ))
                .when(todo_count > 0, |row| {
                    row.child(
                        render_arena_pill(
                            SharedString::from(format!("task-todo-badge-{task_id}")),
                            todo_count,
                            inbox_todo_color(),
                            colors.surface_background,
                        )
                        .tooltip(Tooltip::text("Pending To do items and questions")),
                    )
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    if this.renaming_task == Some(task_id) {
                        return;
                    }
                    this.select_task(task_id, window, cx);
                    cx.notify();
                }))
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                        this.deploy_task_context_menu(task_id, event.position, window, cx);
                    }),
                );

            let mut section = div()
                .id(SharedString::from(format!("task-section-{task_id}")))
                .mb_1()
                .child(header);

            if self.adding_issue_to_task == Some(task_id) {
                section = section.child(
                    div()
                        .pl_5()
                        .pr_2()
                        .py_0p5()
                        .text_xs()
                        .child(self.issue_input_editor.clone()),
                );
                if let Some(error) = self.issue_input_error.clone() {
                    section = section.child(
                        div()
                            .pl_5()
                            .pr_2()
                            .text_xs()
                            .text_color(cx.theme().status().error)
                            .child(error),
                    );
                }
            }
            list = list.child(section);
        }

        if !unassigned.is_empty() {
            let mut section = div().id("unassigned-section").mt_1().child(
                h_flex()
                    .px_2()
                    .pt_1()
                    .pb_0p5()
                    .gap_1()
                    .items_center()
                    .child(
                        div()
                            .text_xs()
                            .text_color(colors.text_muted)
                            .child("Unassigned"),
                    )
                    .child(div().flex_1().h_px().bg(colors.border)),
            );
            for arena_index in unassigned {
                section = section.child(self.render_arena_row(arena_index, cx));
            }
            list = list.child(section);
        }

        list.into_any_element()
    }

    fn render_issue_row(
        &self,
        task_id: Uuid,
        issue: &board::IssueLink,
        colors: &theme::ThemeColors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let reference = issue.reference.clone();
        let label = reference.short_label();
        let url_for_click = issue.url.clone();
        let url_for_menu = issue.url.clone();

        let provider_badge: AnyElement = match &issue.reference {
            board::IssueRef::GitHub { .. } => Icon::new(IconName::Github)
                .size(IconSize::XSmall)
                .color(Color::Muted)
                .into_any_element(),
            board::IssueRef::Backlog { .. } => backlog_badge(),
        };

        let tooltip_text = issue.title.as_ref().map(|title| match &issue.state {
            Some(state) => format!("{title} ({state})"),
            None => title.clone(),
        });

        h_flex()
            .id(SharedString::from(format!("task-issue-{task_id}-{label}")))
            .pl_5()
            .pr_2()
            .py_0p5()
            .gap_1()
            .items_center()
            .text_xs()
            .when(url_for_click.is_some(), |d| {
                d.cursor_pointer().hover(|d| d.bg(colors.element_hover))
            })
            .when_some(tooltip_text, |d, text| d.tooltip(Tooltip::text(text)))
            .child(provider_badge)
            .child(
                div()
                    .flex_shrink_0()
                    .text_color(colors.text_muted)
                    .child(label),
            )
            .when_some(issue.title.clone(), |d, title| {
                d.child(div().min_w_0().flex_shrink_1().truncate().child(title))
            })
            .child(div().flex_grow_1())
            .when_some(issue.state.clone(), |d, state| {
                d.child(
                    div()
                        .flex_shrink_0()
                        .text_color(colors.text_muted)
                        .child(state),
                )
            })
            .when_some(url_for_click, |d, url| {
                d.on_click(cx.listener(move |_this, _, _window, cx| {
                    cx.stop_propagation();
                    cx.open_url(&url);
                }))
            })
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    this.deploy_issue_context_menu(
                        task_id,
                        reference.clone(),
                        url_for_menu.clone(),
                        event.position,
                        window,
                        cx,
                    );
                }),
            )
            .into_any_element()
    }

    /// Render one manually-linked task PR (`agentium task add-pr`). Mirrors
    /// `render_issue_row`'s layout. Falls back to a provisional `PrInfo`
    /// built from the cached `PrLink` (title/status only) when `gh`/Backlog
    /// haven't resolved it yet, and suppresses the tooltip in that case so it
    /// doesn't show a fabricated "Draft" state.
    fn render_closed_worktree_row(
        &self,
        task_id: Uuid,
        path: PathBuf,
        missing: bool,
        colors: &theme::ThemeColors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| path.display().to_string());
        let element_id = SharedString::from(format!("task-worktree-{task_id}-{}", path.display()));
        let path_for_open = path.clone();
        let path_for_menu = path;

        h_flex()
            .id(element_id)
            .pl_5()
            .pr_2()
            .py_0p5()
            .gap_1()
            .items_center()
            .text_xs()
            .child(
                Icon::new(IconName::Folder)
                    .size(IconSize::XSmall)
                    .color(if missing { Color::Warning } else { Color::Muted }),
            )
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(colors.text_muted)
                    .child(name),
            )
            .when(missing, |d| {
                d.child(
                    div()
                        .flex_shrink_0()
                        .text_color(colors.text_muted)
                        .child("(missing)"),
                )
            })
            .when(!missing, |d| {
                d.cursor_pointer()
                    .hover(|d| d.bg(colors.element_hover))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.add_arena_with_path(path_for_open.clone(), window, cx);
                    }))
            })
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    this.deploy_worktree_context_menu(
                        task_id,
                        path_for_menu.clone(),
                        event.position,
                        window,
                        cx,
                    );
                }),
            )
            .into_any_element()
    }

    fn render_empty_center(&self, cx: &mut Context<Self>) -> AnyElement {
        let task = match self.overview.read(cx).scope {
            Some(task_overview::OverviewScope::Task(task_id)) => {
                self.board.tasks.iter().find(|task| task.id == task_id)
            }
            _ => None,
        };
        let (label, buttons) = match task {
            Some(task) => {
                let buttons: Vec<AnyElement> = self
                    .board_cache
                    .task_worktrees
                    .get(&task.id)
                    .into_iter()
                    .flatten()
                    .enumerate()
                    .filter_map(|(row_index, row)| {
                        let button_id = SharedString::from(format!("empty-center-arena-{row_index}"));
                        match row {
                            WorktreeRow::Live { arena_index } => {
                                let arena_index = *arena_index;
                                let name = self.arenas.get(arena_index)?.read(cx).name.clone();
                                Some(
                                    Button::new(button_id, name)
                                        .full_width()
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.switch_arena(arena_index, window, cx);
                                        }))
                                        .into_any_element(),
                                )
                            }
                            WorktreeRow::Closed { path } => {
                                let name = path
                                    .file_name()
                                    .map(|name| name.to_string_lossy().to_string())
                                    .unwrap_or_else(|| path.display().to_string());
                                let path = path.clone();
                                Some(
                                    Button::new(button_id, name)
                                        .full_width()
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.add_arena_with_path(path.clone(), window, cx);
                                        }))
                                        .into_any_element(),
                                )
                            }
                            WorktreeRow::Missing { .. } => None,
                        }
                    })
                    .collect();
                let label = if buttons.is_empty() {
                    format!("No arena is open for {}. Press + New Arena to add one.", task.title)
                } else {
                    format!("No arena is open for {}. Choose one to open.", task.title)
                };
                (label, buttons)
            }
            None if self.arenas.is_empty() => ("Press + New Arena to add an arena.".to_string(), Vec::new()),
            None => ("Select a task or an arena in the sidebar.".to_string(), Vec::new()),
        };
        v_flex()
            .id("empty-center")
            .p_4()
            .size_full()
            .items_center()
            .justify_center()
            .child(
                v_flex()
                    .w_64()
                    .max_w_full()
                    .gap_1()
                    .child(
                        div()
                            .text_center()
                            .mb_2()
                            .child(Label::new(label).size(LabelSize::Small).color(Color::Muted)),
                    )
                    .children(buttons),
            )
            .into_any_element()
    }
}

impl Render for AgentiumApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Owned so that closures needing `&mut cx` (e.g. the per-arena row
        // renderer) can run while colors are still in scope.
        let colors = cx.theme().colors().clone();
        self.bind_inbox_tabs(window, cx);
        self.drop_stale_inbox_permissions();
        self.sync_inbox_note_editors(window, cx);
        self.sync_inbox_question_texts(cx);
        self.sync_inbox_completions(cx);

        div()
            .key_context("Agentium")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, action: &ActivateTask, window, cx| {
                let task_id = this.board.active_tasks().nth(action.index).map(|task| task.id);
                if let Some(task_id) = task_id {
                    this.select_task(task_id, window, cx);
                }
            }))
            // Without a selected task the keys fall through to the
            // terminal's own cmd-up/down binding.
            .on_action(cx.listener(|this, _: &MoveTaskUp, _, cx| match this.selected_task {
                Some(task_id) => this.move_task(task_id, true, cx),
                None => cx.propagate(),
            }))
            .on_action(cx.listener(|this, _: &MoveTaskDown, _, cx| match this.selected_task {
                Some(task_id) => this.move_task(task_id, false, cx),
                None => cx.propagate(),
            }))
            // New-item actions reach here only when nothing inside an arena
            // handled them, i.e. while the sidebar or the overview column has
            // focus; they then target the active arena.
            .on_action(cx.listener(|this, _: &OpenNewItemMenu, window, cx| {
                if let Some(arena) = this.active_arena().cloned() {
                    let handle = arena.read(cx).active_pane.read(cx).new_item_context_menu_handle.clone();
                    handle.toggle(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &OpenSplitMenu, window, cx| {
                if let Some(arena) = this.active_arena().cloned() {
                    let handle = arena.read(cx).active_pane.read(cx).split_item_context_menu_handle.clone();
                    handle.toggle(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &workspace::NewTerminal, window, cx| {
                this.update_active_arena(cx, |arena, cx| arena.add_terminal(window, cx));
            }))
            .on_action(cx.listener(|this, _: &NewClaudeCode, window, cx| {
                this.update_active_arena(cx, |arena, cx| arena.add_claude_code(window, cx));
            }))
            .on_action(cx.listener(|this, _: &NewCodex, window, cx| {
                if let Some(arena) = this.active_arena() {
                    arena.update(cx, |arena, cx| {
                        arena.add_codex(None, None, true, window, cx)
                    });
                }
            }))
            .on_action(cx.listener(|this, _: &ResumeAgentSession, window, cx| {
                this.workspace_entity.update(cx, |workspace, cx| {
                    workspace.toggle_modal(window, cx, agent_sessions::History::new);
                });
            }))
            .on_action(cx.listener(|this, _: &NewCodexAcp, window, cx| {
                this.update_active_arena(cx, |arena, cx| {
                    arena.add_codex_acp(None, None, window, cx).log_err();
                });
            }))
            .on_action(cx.listener(|this, _: &NewDiffView, window, cx| {
                this.update_active_arena(cx, |arena, cx| arena.add_diff_view(window, cx));
            }))
            .on_action(cx.listener(|this, _: &NewBranchDiff, window, cx| {
                this.update_active_arena(cx, |arena, cx| arena.add_branch_diff(window, cx));
            }))
            .on_action(cx.listener(|this, _: &NewProjectSearch, window, cx| {
                this.update_active_arena(cx, |arena, cx| arena.add_project_search(window, cx));
            }))
            .on_action(cx.listener(|this, _: &NewGitStatus, window, cx| {
                this.update_active_arena(cx, |arena, cx| arena.add_git_status(window, cx));
            }))
            .on_action(cx.listener(|this, _: &NewFileBrowser, window, cx| {
                this.update_active_arena(cx, |arena, cx| arena.add_file_browser(window, cx));
            }))
            .on_action(cx.listener(|this, _: &NewGitGraph, window, cx| {
                this.update_active_arena(cx, |arena, cx| arena.add_git_graph(window, cx));
            }))
            // Single dispatcher for every inline editor (Inbox note, issue
            // input, task rename, arena rename). The arena rename editor now
            // renders in the overview column as well as the sidebar, so the
            // handler lives on their common ancestor; actions stop at the
            // first matching handler, so exactly one must exist.
            .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                if let Some(question_id) = this.focused_inbox_note(window, cx) {
                    // Enter sends only an option-less question's
                    // answer; with options, a click picks which one.
                    this.answer_inbox_question(question_id, None, window, cx);
                } else if this.adding_issue_to_task.is_some() {
                    this.finish_add_issue(true, cx);
                } else if this.renaming_task.is_some() {
                    this.finish_rename_task(true, cx);
                } else if this.renaming_arena.is_some() {
                    this.finish_rename_arena(true, cx);
                } else {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &menu::Cancel, window, cx| {
                if this.focused_inbox_note(window, cx).is_some() {
                    // Keep the draft; Escape only leaves the note.
                } else if this.adding_issue_to_task.is_some() {
                    this.finish_add_issue(false, cx);
                } else if this.renaming_task.is_some() {
                    this.finish_rename_task(false, cx);
                } else if this.renaming_arena.is_some() {
                    this.finish_rename_arena(false, cx);
                } else {
                    cx.propagate();
                }
            }))
            .on_action(|_: &workspace::Open, _, _| {})
            .on_action(|_: &workspace::OpenFiles, _, _| {})
            .flex()
            .flex_row()
            .size_full()
            .bg(colors.background)
            .text_color(colors.text)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .w(px(SIDEBAR_WIDTH))
                    .h_full()
                    .bg(colors.panel_background)
                    .border_r_1()
                    .border_color(colors.border)
                    .child(
                        div()
                            .id("agentium-title")
                            .pl(px(78.0))
                            .pr_2()
                            .h(px(36.0))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, _| {
                                    this.should_move_window = true;
                                }),
                            )
                            .on_mouse_up(
                                MouseButton::Left,
                                cx.listener(|this, _, _, _| {
                                    this.should_move_window = false;
                                }),
                            )
                            .on_mouse_down_out(cx.listener(|this, _, _, _| {
                                this.should_move_window = false;
                            }))
                            .on_mouse_move(cx.listener(|this, _, window, _| {
                                if this.should_move_window {
                                    this.should_move_window = false;
                                    window.start_window_move();
                                }
                            }))
                            .on_click(|event, window, _| {
                                if event.click_count() == 2 {
                                    window.titlebar_double_click();
                                }
                            }),
                    )
                    .child(self.render_task_list(cx))
                    .child(
                        v_flex()
                            .p_2()
                            .gap_1()
                            .child(
                                Button::new("new-task", "+ New Task")
                                    .full_width()
                                    .style(ButtonStyle::Subtle)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.create_task(None, window, cx);
                                    })),
                            )
                            .child({
                                let agentium_weak = cx.entity().downgrade();
                                let fs = self.app_state.fs.clone();
                                PopoverMenu::new("new-arena-menu")
                                    .menu(move |window, cx| {
                                        Some(cx.new(|cx| {
                                            AgentiumRecentProjects::new(
                                                agentium_weak.clone(),
                                                fs.clone(),
                                                window,
                                                cx,
                                            )
                                        }))
                                    })
                                    .trigger(
                                        Button::new("add-workspace", "+ New Arena")
                                            .full_width()
                                            .style(ButtonStyle::Subtle),
                                    )
                                    .anchor(Anchor::BottomLeft)
                            }),
                    )
                    .when_some(self.codex_limits.as_ref(), |sidebar, limits| {
                        let now = chrono::Local::now().timestamp();
                        sidebar.child(
                            v_flex()
                                .px_2()
                                .pb_2()
                                .gap_1()
                                .child(div().h_px().mx_1().mb_1().bg(colors.border))
                                .child(
                                    div()
                                        .px_1()
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(colors.text_muted)
                                        .child("Codex remaining"),
                                )
                                .children(
                                    [("session", &limits.session), ("week", &limits.week)]
                                        .into_iter()
                                        .map(|(name, limit)| {
                                            let limit = limit.as_ref().filter(|limit| {
                                                limit.resets_at == 0 || limit.resets_at > now
                                            });
                                            let remaining = limit.map_or_else(
                                                || "—".to_string(),
                                                |limit| format!("{:.0}%", limit.remaining),
                                            );
                                            let reset = match limit {
                                                Some(limit)
                                                    if limit.resets_at > 0 && name == "session" =>
                                                {
                                                    format_resets_in(limit.resets_at)
                                                }
                                                Some(limit) if limit.resets_at > 0 => {
                                                    format_resets_at_day(limit.resets_at)
                                                }
                                                _ => String::new(),
                                            };
                                            h_flex()
                                                .px_1()
                                                .justify_between()
                                                .text_xs()
                                                .child(format!("{name}  {remaining}"))
                                                .child(
                                                    div()
                                                        .text_color(colors.text_muted)
                                                        .child(reset),
                                                )
                                        }),
                                ),
                        )
                    })
                    .when_some(self.rate_limits.as_ref(), |sidebar, rate_limits| {
                        let is_stale =
                            rate_limits.received_at.elapsed() > Duration::from_secs(3600);
                        sidebar.child(
                            v_flex()
                                .px_2()
                                .pb_2()
                                .gap_1()
                                .child(div().h_px().mx_1().mb_1().bg(colors.border))
                                .child(
                                    h_flex()
                                        .px_1()
                                        .items_center()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(colors.text_muted)
                                                .child("Claude rate limits"),
                                        )
                                        .when(is_stale, |row| {
                                            row.child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(cx.theme().status().warning)
                                                    .child("!"),
                                            )
                                        }),
                                )
                                .child(render_rate_limit_row(
                                    "session",
                                    rate_limits.five_hour.used_pct,
                                    rate_limits.five_hour.resets_at,
                                    &format_resets_in(rate_limits.five_hour.resets_at),
                                    cx,
                                ))
                                .child(render_rate_limit_row(
                                    "week",
                                    rate_limits.seven_day.used_pct,
                                    rate_limits.seven_day.resets_at,
                                    &format_resets_at_day(rate_limits.seven_day.resets_at),
                                    cx,
                                )),
                        )
                    })
                    .children(self.context_menu.as_ref().map(|(menu, position, _)| {
                        deferred(
                            anchored()
                                .position(*position)
                                .anchor(Anchor::TopLeft)
                                .child(menu.clone()),
                        )
                        .with_priority(1)
                    }))
                    .when_some(self.agent_activity, |element, (item_id, position)| {
                        element.child(self.render_agent_activity_popover(item_id, position, cx))
                    })
                    .children(self.badge_menu.as_ref().map(|(menu, position, _)| {
                        deferred(
                            anchored()
                                .position(*position)
                                .anchor(Anchor::TopLeft)
                                .child(menu.clone()),
                        )
                        .with_priority(1)
                    })),
            )
            .child(if self.overview_collapsed(cx) {
                div()
                    .id("overview-collapsed")
                    .w(px(20.0))
                    .h_full()
                    .flex_shrink_0()
                    .flex()
                    .items_start()
                    .justify_center()
                    .pt_2()
                    .bg(colors.panel_background)
                    .border_r_1()
                    .border_color(colors.border)
                    .child(
                        IconButton::new("overview-expand", IconName::ChevronRight)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::text("Show Task Overview"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.set_overview_collapsed(false, cx);
                            })),
                    )
                    .into_any_element()
            } else {
                let resize_handle = deferred(
                    div()
                        .id("overview-resize-handle")
                        .absolute()
                        .right(px(-OVERVIEW_RESIZE_HANDLE_SIZE / 2.0))
                        .top(px(0.0))
                        .h_full()
                        .w(px(OVERVIEW_RESIZE_HANDLE_SIZE))
                        .cursor_col_resize()
                        .on_drag(DraggedOverviewHandle, |dragged, _, _, cx| {
                            cx.stop_propagation();
                            cx.new(|_| dragged.clone())
                        })
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .on_mouse_up(
                            MouseButton::Left,
                            cx.listener(|this, event: &MouseUpEvent, _, cx| {
                                if event.click_count == 2 {
                                    this.overview_width = px(OVERVIEW_COLUMN_WIDTH);
                                    cx.stop_propagation();
                                    cx.notify();
                                }
                            }),
                        )
                        .occlude(),
                );
                div()
                    .id("overview-column")
                    .relative()
                    .w(self.overview_width)
                    .h_full()
                    .flex_shrink_0()
                    .border_r_1()
                    .border_color(colors.border)
                    .child(self.overview.clone())
                    .child(resize_handle)
                    .into_any_element()
            })
            .on_drag_move(cx.listener(
                |this, event: &DragMoveEvent<DraggedOverviewHandle>, _, cx| {
                    let width = event.event.position.x - px(SIDEBAR_WIDTH);
                    this.overview_width = width.clamp(px(OVERVIEW_MIN_WIDTH), px(OVERVIEW_MAX_WIDTH));
                    cx.notify();
                },
            ))
            .child(
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .h_full()
                    .bg(colors.background)
                    .when_some(
                        self.arena_error
                            .clone()
                            .or_else(|| self.codex_tabs.read(cx).error()),
                        |element, error| {
                            element.child(
                                div()
                                    .p_2()
                                    .text_sm()
                                    .text_color(cx.theme().status().warning)
                                    .child(error),
                            )
                        },
                    )
                    .map(|d| match self.active_arena() {
                        Some(arena) => d.child(arena.clone()),
                        None => d.child(self.render_empty_center(cx)),
                    }),
            )
            .child(self.workspace_entity.read(cx).modal_layer().clone())
    }
}

// The picker draws its own elevated background, but sizes its results list from
// its own shape rather than the parent. If this width and the wrapper's disagree,
// the list overflows the background and the excess renders with no surface behind
// it.
const RECENT_PROJECTS_WIDTH: f32 = 235.0;

struct AgentiumRecentProjects {
    picker: Entity<Picker<AgentiumRecentProjectsDelegate>>,
    _subscription: Subscription,
}

impl AgentiumRecentProjects {
    fn new(
        agentium_app: WeakEntity<AgentiumApp>,
        fs: Arc<dyn fs::Fs>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let delegate = AgentiumRecentProjectsDelegate {
            agentium_app,
            fs: fs.clone(),
            workspaces: Vec::new(),
            filtered_workspaces: Vec::new(),
            selected_index: 0,
            focus_handle: cx.focus_handle(),
        };

        let picker = cx.new(|cx| {
            Picker::list(delegate, window, cx)
                .list_measure_all()
                .show_scrollbar(true)
                .initial_width(rems_from_px(RECENT_PROJECTS_WIDTH))
                .popover()
        });

        let picker_focus_handle = picker.focus_handle(cx);
        picker.update(cx, |picker, _| {
            picker.delegate.focus_handle = picker_focus_handle;
        });

        let _subscription =
            cx.subscribe(&picker, |_this: &mut Self, _, _, cx| cx.emit(DismissEvent));

        let db = WorkspaceDb::global(cx);
        cx.spawn_in(window, async move |this, cx| {
            let workspaces = db
                .recent_project_workspaces(fs.as_ref())
                .await
                .log_err()
                .unwrap_or_default();
            this.update_in(cx, move |this, window, cx| {
                this.picker.update(cx, move |picker, cx| {
                    picker.delegate.set_workspaces(workspaces);
                    picker.update_matches(picker.query(cx), window, cx)
                })
            })
            .ok();
        })
        .detach();

        picker.focus_handle(cx).focus(window, cx);

        Self {
            picker,
            _subscription,
        }
    }
}

impl EventEmitter<DismissEvent> for AgentiumRecentProjects {}

impl Focusable for AgentiumRecentProjects {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl Render for AgentiumRecentProjects {
    fn render(&mut self, _: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("AgentiumRecentProjects")
            .w(px(RECENT_PROJECTS_WIDTH))
            .child(self.picker.clone())
    }
}

struct AgentiumRecentProjectsDelegate {
    agentium_app: WeakEntity<AgentiumApp>,
    fs: Arc<dyn fs::Fs>,
    workspaces: Vec<(
        WorkspaceId,
        SerializedWorkspaceLocation,
        PathList,
        DateTime<Utc>,
    )>,
    filtered_workspaces: Vec<StringMatch>,
    selected_index: usize,
    focus_handle: FocusHandle,
}

impl AgentiumRecentProjectsDelegate {
    fn set_workspaces(&mut self, workspaces: Vec<workspace::RecentWorkspace>) {
        self.workspaces = workspaces
            .into_iter()
            .map(|w| (w.workspace_id, w.location, w.paths, w.timestamp))
            .collect();
    }

    fn delete_recent_project(
        &self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) {
        let Some(hit) = self.filtered_workspaces.get(ix) else {
            return;
        };
        let Some((workspace_id, _, _, _)) = self.workspaces.get(hit.candidate_id) else {
            return;
        };
        let workspace_id = *workspace_id;
        let fs = self.fs.clone();
        let db = WorkspaceDb::global(cx);
        cx.spawn_in(window, async move |this, cx| {
            db.delete_workspace_by_id(workspace_id).await.log_err();
            let workspaces = db
                .recent_project_workspaces(fs.as_ref())
                .await
                .log_err()
                .unwrap_or_default();
            this.update_in(cx, move |picker, window, cx| {
                picker.delegate.set_workspaces(workspaces);
                picker
                    .delegate
                    .set_selected_index(ix.saturating_sub(1), window, cx);
                picker.update_matches(picker.query(cx), window, cx);
            })
            .ok();
        })
        .detach();
    }

}

impl EventEmitter<DismissEvent> for AgentiumRecentProjectsDelegate {}

impl PickerDelegate for AgentiumRecentProjectsDelegate {
    type ListItem = AnyElement;

    fn name() -> &'static str {
        "agentium recent projects"
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        "Search projects…".into()
    }

    fn render_editor(
        &self,
        editor: &Arc<dyn ErasedEditor>,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<Div> {
        Some(
            h_flex()
                .flex_none()
                .h_9()
                .px_2p5()
                .justify_between()
                .border_b_1()
                .border_color(cx.theme().colors().border_variant)
                .child(editor.render(window, cx)),
        )
    }

    fn match_count(&self) -> usize {
        self.filtered_workspaces.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(
        &mut self,
        ix: usize,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) {
        self.selected_index = ix;
    }

    fn update_matches(
        &mut self,
        query: String,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let query = query.trim_start();
        let smart_case = query.chars().any(|c| c.is_uppercase());
        let is_empty_query = query.is_empty();

        let candidates: Vec<_> = self
            .workspaces
            .iter()
            .enumerate()
            .filter(|(_, (_, location, _, _))| {
                matches!(location, SerializedWorkspaceLocation::Local)
            })
            .map(|(id, (_, _, paths, _))| {
                let combined_string = paths
                    .ordered_paths()
                    .map(|path| path.compact().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("");
                StringMatchCandidate::new(id, &combined_string)
            })
            .collect();

        if is_empty_query {
            self.filtered_workspaces = candidates
                .into_iter()
                .map(|candidate| StringMatch {
                    candidate_id: candidate.id,
                    score: 0.0,
                    positions: Vec::new(),
                    string: candidate.string,
                })
                .collect();
        } else {
            let mut matches = smol::block_on(fuzzy::match_strings(
                &candidates,
                query,
                smart_case,
                true,
                100,
                &Default::default(),
                cx.background_executor().clone(),
            ));
            matches.sort_unstable_by(|a, b| {
                b.score
                    .partial_cmp(&a.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.candidate_id.cmp(&b.candidate_id))
            });
            self.filtered_workspaces = matches;
        }

        self.selected_index = 0;
        Task::ready(())
    }

    fn confirm(&mut self, _secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some(hit) = self.filtered_workspaces.get(self.selected_index) else {
            return;
        };
        let Some((_, location, paths, _)) = self.workspaces.get(hit.candidate_id) else {
            return;
        };
        if !matches!(location, SerializedWorkspaceLocation::Local) {
            return;
        }
        let Some(path) = paths.paths().first().cloned() else {
            return;
        };
        let window_handle = window.window_handle();
        cx.defer(move |cx| {
            if let Some(handle) = window_handle.downcast::<AgentiumApp>() {
                handle
                    .update(cx, |app, window, cx| {
                        app.add_arena_with_path(path, window, cx);
                    })
                    .ok();
            }
        });
        cx.emit(DismissEvent);
    }

    fn dismissed(&mut self, _window: &mut Window, _cx: &mut Context<Picker<Self>>) {}

    fn no_matches_text(&self, _window: &mut Window, _cx: &mut App) -> Option<SharedString> {
        if self.workspaces.is_empty() {
            Some("Recently opened projects will show up here".into())
        } else {
            Some("No matches".into())
        }
    }

    fn render_match(
        &self,
        ix: usize,
        selected: bool,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let hit = self.filtered_workspaces.get(ix)?;
        let (_, _, paths, _) = self.workspaces.get(hit.candidate_id)?;

        let ordered_paths: Vec<_> = paths
            .ordered_paths()
            .map(|p| p.compact().to_string_lossy().to_string())
            .collect();
        let tooltip_path: SharedString = ordered_paths.join("\n").into();

        let dir_name = paths
            .ordered_paths()
            .next()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
            .unwrap_or_else(|| ordered_paths.first().cloned().unwrap_or_default());

        let match_label = HighlightedMatch {
            text: dir_name,
            highlight_positions: Vec::new(),
            color: Color::Default,
        };
        let highlighted = HighlightedMatchWithPaths {
            prefix: None,
            match_label,
            paths: Vec::new(),
            active: false,
        };

        let delete_button = IconButton::new(("delete", ix), IconName::Close)
            .icon_size(IconSize::Small)
            .tooltip(Tooltip::text("Delete from Recent Projects"))
            .on_click(cx.listener(move |picker, _, window, cx| {
                cx.stop_propagation();
                window.prevent_default();
                picker.delegate.delete_recent_project(ix, window, cx);
            }))
            .into_any_element();

        Some(
            ListItem::new(ix)
                .toggle_state(selected)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .child(
                    h_flex()
                        .gap_3()
                        .flex_grow_1()
                        // Disambiguated because gpui's blanket `View` impl also
                        // provides a `render` for this type via the glob import.
                        .child(RenderOnce::render(highlighted, window, cx)),
                )
                .tooltip(Tooltip::text(tooltip_path))
                .map(|el| {
                    if self.selected_index == ix {
                        el.end_slot(delete_button)
                    } else {
                        el.end_slot(delete_button)
                    }
                })
                .into_any_element(),
        )
    }

    fn render_footer(
        &self,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<AnyElement> {
        Some(
            div()
                .border_t_1()
                .border_color(cx.theme().colors().border_variant)
                .child(
                    ListItem::new("open_local_project")
                        .inset(true)
                        .spacing(ListItemSpacing::Sparse)
                        .child(Label::new("Open Local Project…").size(LabelSize::Small))
                        .on_click(cx.listener(|picker, _, window, cx| {
                            let paths_receiver =
                                cx.prompt_for_paths(gpui::PathPromptOptions {
                                    files: false,
                                    directories: true,
                                    multiple: false,
                                    prompt: None,
                                });
                            let agentium_app = picker.delegate.agentium_app.clone();
                            cx.spawn_in(window, async move |_, cx| {
                                if let Ok(Ok(Some(paths))) = paths_receiver.await {
                                    if let Some(path) = paths.into_iter().next() {
                                        agentium_app
                                            .update_in(cx, |app, window, cx| {
                                                app.add_arena_with_path(path, window, cx);
                                            })
                                            .ok();
                                    }
                                }
                                anyhow::Ok(())
                            })
                            .detach_and_log_err(cx);
                            cx.emit(DismissEvent);
                        })),
                )
                .into_any(),
        )
    }
}

#[cfg(test)]
mod tests {
    // Not `use super::*`: that would pull gpui's `test` attribute macro into
    // scope and make `#[test]` expand recursively.
    use super::{
        CiCheckEntry, CiFetchGenerations, CiInfo, CiStatus, FinishKey, FinishedTab,
        InboxCompletion, InboxPullRequest, TodoListEntry,
        InboxTab, RecordedTabState,
        age_inbox_records, apply_ci_status, check_assignment_scope, coordinator_request_check,
        next_inbox_id, record_finished_tabs, HubRecord, SerialWriter, hub_record_due,
        ClaudeSessionState, InboxAsker, InboxOption, InboxQuestion, WorktreeRow, permission_summary, backlog_issue_keys_in_branch, next_title_driven_state,
        parse_backlog_remote, pr_ref_matches_remote, sender_label, tail_lines, task_fetch_inputs,
        tasks_sharing_arena, with_from_line, resolve_selected_task, arena_to_open_for_task,
        TaskDotState, TaskStateDot, TaskStatusDots, PrInfo, PrProvider, PrStatus,
        branch_pr_reference, mentions_issue_key, recording_targets,
    };
    use crate::arena::TitleState;
    use crate::board::{BoardTask, IssueLink, IssueRef, PrRef};
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use uuid::Uuid;

    #[test]
    fn a_todo_list_entry_from_an_app_without_stale_reads_as_fresh() {
        // The CLI may be newer than the running app that answers it.
        let entry: TodoListEntry = serde_json::from_value(serde_json::json!({
            "id": 1,
            "kind": "proposal",
            "state": "open",
            "title": "Add tests",
            "detail": null,
            "condition": null,
            "arena_name": "zed",
            "assignees": [],
            "mine": false,
        }))
        .unwrap();
        assert!(!entry.stale);
        assert!(!entry.aside);
    }

    #[test]
    fn permission_summary_shows_what_the_tool_touches() {
        assert_eq!(
            permission_summary(&serde_json::json!({ "command": "rm -rf build", "description": "x" })),
            "rm -rf build"
        );
        assert_eq!(
            permission_summary(&serde_json::json!({ "file_path": "/a.rs", "content": "..." })),
            "/a.rs"
        );
        assert_eq!(
            permission_summary(&serde_json::json!({ "server": "github" })),
            r#"{"server":"github"}"#
        );
    }

    #[test]
    fn legacy_questions_remain_pending_and_resolutions_survive_restart() {
        let legacy = serde_json::json!({
            "id": 42, "question": "JST or UTC?", "context": null,
            "options": [{"label": "JST", "description": null}],
            "recommended": 0, "assumed": true, "arena_name": "billing",
            "asker": {"kind": "claude_session", "session_id": "billing-session"}
        });
        let mut question: InboxQuestion = serde_json::from_value(legacy).expect("legacy question");
        assert!(question.resolution.is_none());
        assert!(question.arena_path.is_none());
        let error = |result: anyhow::Result<(String, bool)>| result.expect_err("no answer").to_string();
        assert_eq!(error(question.answer(None, "")), "question #42 has options; choose one");
        assert_eq!(error(question.answer(Some(9), "")), "question #42 has no option 10");
        assert_eq!(question.answer(Some(0), " ").expect("confirm"), ("JST".into(), true));
        let (answer, silent) = question.answer(Some(0), "Use next month").expect("answer with note");
        assert!(!silent);
        assert!(answer.contains("Use next month"));
        question.options.push(InboxOption { label: "UTC".into(), description: None });
        let (answer, silent) = question.answer(Some(1), "").expect("changed answer");
        assert!(!silent);
        assert!(answer.contains("Revise the work"));
        question.selected_option = Some(0);
        question.error = Some("delivery failed".into());
        question.resolve("Answered: JST · confirmed without notifying the agent".into());
        assert_eq!(error(question.answer(Some(0), "")), "question #42 is already answered");
        question.options.clear();
        question.resolution = None;
        assert_eq!(error(question.answer(None, " ")), "question #42 needs an answer text");
        question.resolve("Answered: JST · confirmed without notifying the agent".into());
        assert!(question.selected_option.is_none());
        assert!(question.error.is_none());
        let saved = serde_json::to_value(&question).expect("save resolution");
        assert!(saved.get("selected_option").is_none());
        let restored: InboxQuestion = serde_json::from_value(saved).expect("restore resolution");
        assert_eq!(restored.resolution, question.resolution);
        assert_eq!(next_inbox_id(&[restored], &[], None, 0), 43);
        assert_eq!(next_inbox_id(&[], &[], Some(50), 0), 51);
    }

    #[test]
    fn inbox_ids_stay_above_every_acknowledged_id_after_records_drop() {
        // The records up to 80 were dropped at startup; a hub acknowledged 80.
        assert_eq!(next_inbox_id(&[], &[], Some(12), 81), 81);
        assert_eq!(next_inbox_id(&[], &[], None, 81), 81);
        assert_eq!(next_inbox_id(&[], &[], Some(90), 81), 91);
    }

    #[test]
    fn a_coordinator_may_only_file_propose_answer_and_report_itself() {
        let allowed = [
            "plan_list", "plan_propose", "hub_answer", "hub_ack", "todo_add", "todo_assign",
            "todo_list", "todo_sort", "task_info", "task_list", "tab_list", "tab_self",
        ];
        for request_type in allowed {
            let request = serde_json::json!({ "type": request_type });
            assert!(coordinator_request_check(&request, Some("own")).is_ok(), "{request_type}");
            assert!(coordinator_request_check(&request, None).is_ok(), "{request_type}");
        }
        let refused = [
            "tab_send_message", "tab_new", "tab_log", "todo_ask", "todo_take", "todo_done",
            "todo_update", "plan_set", "plan_patch", "plan_take", "plan_archive", "plan_unarchive",
            "coordinator_summary", "something_new",
        ];
        for request_type in refused {
            let request = serde_json::json!({ "type": request_type });
            let error = coordinator_request_check(&request, Some("own")).expect_err(request_type);
            assert!(error.to_string().contains("cannot"), "{request_type}: {error}");
        }
        for request_type in ["coordinator_claude_turn", "permission_request"] {
            let own = serde_json::json!({ "type": request_type, "session_id": "own" });
            let other = serde_json::json!({ "type": request_type, "session_id": "agent" });
            assert!(coordinator_request_check(&own, Some("own")).is_ok());
            assert!(coordinator_request_check(&other, Some("own")).is_err());
            assert!(coordinator_request_check(&own, None).is_err());
        }
    }

    #[test]
    fn a_hub_gets_open_records_of_its_own_task_after_its_cursor() {
        let task = Uuid::new_v4();
        let other = Uuid::new_v4();
        let open_question = HubRecord::Question { resolved: false };
        let finished = HubRecord::Completion {
            has_asker: true,
            confirmed: false,
            pull_request: false,
        };
        assert!(hub_record_due(open_question, 11, Some(task), task, 10));
        assert!(!hub_record_due(open_question, 10, Some(task), task, 10));
        assert!(!hub_record_due(open_question, 11, Some(other), task, 10));
        // Records made before routing existed belong to no hub.
        assert!(!hub_record_due(open_question, 11, None, task, 10));
        assert!(!hub_record_due(HubRecord::Question { resolved: true }, 11, Some(task), task, 10));
        assert!(hub_record_due(finished, 11, Some(task), task, 10));
        let looked_at = HubRecord::Completion {
            has_asker: true,
            confirmed: true,
            pull_request: false,
        };
        assert!(!hub_record_due(looked_at, 11, Some(task), task, 10));
        // A Codex TUI tab or a Claude without hooks has no session.
        let sessionless = HubRecord::Completion {
            has_asker: false,
            confirmed: false,
            pull_request: false,
        };
        assert!(!hub_record_due(sessionless, 11, Some(task), task, 10));
        let ci_failure = HubRecord::Completion {
            has_asker: false,
            confirmed: false,
            pull_request: true,
        };
        assert!(hub_record_due(ci_failure, 11, Some(task), task, 10));
    }

    #[gpui::test]
    async fn the_last_write_reports_failure_until_a_later_write_succeeds(
        cx: &mut gpui::TestAppContext,
    ) {
        let directory = tempfile::tempdir().expect("temporary directory");
        let blocked = directory.path().join("todo.json");
        std::fs::create_dir(&blocked).expect("block the path");
        let mut writer = SerialWriter::default();
        assert!(writer.last().is_none());
        cx.update(|cx| writer.write(blocked, Ok(b"[]".to_vec()), cx));
        // Seen without anyone waiting for the write, as the hub's tick sees it.
        cx.run_until_parked();
        assert!(writer.failure().is_some());
        assert!(writer.last().expect("write").await.is_err());
        let path = directory.path().join("questions.json");
        cx.update(|cx| writer.write(path.clone(), Ok(b"[1]".to_vec()), cx));
        // While the rewrite runs (Retry), the old failure no longer stops the hub.
        assert!(writer.failure().is_none());
        cx.run_until_parked();
        assert!(writer.failure().is_none());
        assert!(writer.last().expect("write").await.is_ok());
        assert_eq!(std::fs::read(&path).expect("written"), b"[1]");
    }

    #[test]
    fn assignments_stay_inside_the_items_task() {
        let task = Uuid::new_v4();
        let other = Uuid::new_v4();
        let arena = Path::new("/src/zed");
        let elsewhere = Path::new("/src/other");
        let check = |item_task, item_arena, coordinator, targets: &[Uuid], target_arena| {
            check_assignment_scope(7, "Claude", item_task, item_arena, coordinator, targets, target_arena)
        };
        assert!(check(Some(task), Some(arena), None, &[task], Some(elsewhere)).is_ok());
        assert!(check(Some(task), Some(arena), None, &[other], Some(arena)).is_err());
        assert!(check(Some(task), Some(arena), Some(task), &[task, other], Some(arena)).is_ok());
        assert!(check(Some(task), Some(arena), Some(other), &[task, other], Some(arena)).is_err());
        // A coordinator never assigns task-less items.
        assert!(check(None, Some(arena), Some(task), &[task], Some(arena)).is_err());
        assert!(check(None, Some(arena), None, &[], Some(arena)).is_ok());
        assert!(check(None, Some(arena), None, &[], Some(elsewhere)).is_err());
        assert!(check(None, None, None, &[], Some(elsewhere)).is_ok());
    }

    #[test]
    fn inbox_question_persists_its_asker_but_not_its_tab() {
        let question = InboxQuestion {
            id: 3,
            arena_path: None,
            resolution: None,
            selected_option: None,
            question: "JST or UTC?".to_string(),
            context: None,
            options: vec![InboxOption {
                label: "JST".to_string(),
                description: Some("matches invoices".to_string()),
            }],
            recommended: Some(0),
            assumed: true,
            arena_name: "backlog-scala".to_string(),
            asker: Some(InboxAsker::ClaudeSession {
                session_id: "c8832ec2".to_string(),
            }),
            tab: None,
            error: Some("the asking tab is not open".to_string()),
            hub_task: None,
        };
        let json = serde_json::to_value(&question).expect("serialize");
        assert_eq!(
            json["asker"],
            serde_json::json!({ "kind": "claude_session", "session_id": "c8832ec2" })
        );
        assert!(json.get("error").is_none());

        assert_eq!(json["assumed"], true);

        let restored: InboxQuestion = serde_json::from_value(json.clone()).expect("deserialize");
        assert!(restored.tab.is_none() && restored.error.is_none());
        assert!(restored.assumed);

        // Files written before `--assume` existed lack the field.
        let mut older = json;
        older.as_object_mut().expect("object").remove("assumed");
        let restored: InboxQuestion = serde_json::from_value(older).expect("deserialize older");
        assert!(!restored.assumed);
        assert!(
            restored.asker
                == Some(InboxAsker::ClaudeSession {
                    session_id: "c8832ec2".to_string()
                })
        );
        assert_eq!(restored.options[0].label, "JST");
    }

    fn test_tab(cx: &mut gpui::TestAppContext) -> (gpui::EntityId, InboxTab) {
        use workspace::ItemHandle as _;
        use gpui::AppContext as _;
        let item = cx.update(|cx| cx.new(workspace::item::test::TestItem::new));
        let tab = InboxTab {
            arena: gpui::WeakEntity::new_invalid(),
            pane: gpui::WeakEntity::new_invalid(),
            item: item.downgrade_item(),
        };
        (item.entity_id(), tab)
    }

    fn finished(
        item_id: gpui::EntityId,
        tab: &InboxTab,
        failed: bool,
        turn: u64,
        asker: Option<InboxAsker>,
    ) -> FinishedTab {
        FinishedTab {
            item_id,
            arena_path: None,
            key: FinishKey { failed, turn },
            tab: Some(InboxTab {
                arena: tab.arena.clone(),
                pane: tab.pane.clone(),
                item: tab.item.boxed_clone(),
            }),
            asker,
            arena_name: "zed".to_string(),
            title: "Fix the Inbox".to_string(),
            detail: "Codex (ACP)".to_string(),
            failure: failed.then(|| "Stopped with an error".to_string()),
            notify: false,
            hub_task: None,
        }
    }

    fn ci(status: CiStatus, failing: &[&str]) -> CiInfo {
        CiInfo {
            status,
            checks: failing
                .iter()
                .map(|name| CiCheckEntry {
                    name: name.to_string().into(),
                    bucket: "fail".into(),
                })
                .chain(std::iter::once(CiCheckEntry {
                    name: "docs".into(),
                    bucket: "pass".into(),
                }))
                .collect(),
        }
    }

    #[gpui::test]
    fn finished_turns_are_recorded_once_and_replace_the_tabs_record(
        cx: &mut gpui::TestAppContext,
    ) {
        let (item, tab) = test_tab(cx);
        let mut records = Vec::new();
        let mut seen = HashMap::new();
        let mut next_id = 1;
        let now = chrono::Utc::now();
        let no_questions = std::collections::HashSet::new();
        let mut sync = |records: &mut Vec<InboxCompletion>, tabs: Vec<FinishedTab>| {
            record_finished_tabs(records, &mut seen, tabs, &no_questions, &mut next_id, now)
        };

        assert_eq!(sync(&mut records, vec![finished(item, &tab, false, 0, None)]).len(), 1);
        // Still Completed at the next sync: not news.
        assert!(sync(&mut records, vec![finished(item, &tab, false, 0, None)]).is_empty());
        assert_eq!(records.len(), 1);

        // The same tab failing replaces its completion.
        assert_eq!(sync(&mut records, vec![finished(item, &tab, true, 1, None)]).len(), 1);
        assert_eq!(records.len(), 1);
        assert!(records[0].failure.is_some());

        // Error -> Running -> Error seen only as its final state: the turn
        // counter still tells the second failure apart.
        let first_failure = records[0].id;
        assert_eq!(sync(&mut records, vec![finished(item, &tab, true, 2, None)]).len(), 1);
        assert_eq!(records.len(), 1);
        assert_ne!(records[0].id, first_failure);

        // Completing again replaces the failure.
        assert_eq!(sync(&mut records, vec![finished(item, &tab, false, 3, None)]).len(), 1);
        assert_eq!(records.len(), 1);
        assert!(records[0].failure.is_none());

        // Not finished at one sync, finished again at the next: a new turn.
        assert!(sync(&mut records, Vec::new()).is_empty());
        assert_eq!(sync(&mut records, vec![finished(item, &tab, false, 0, None)]).len(), 1);
        assert_eq!(records.len(), 1);
    }

    #[gpui::test]
    fn a_reopened_tab_replaces_the_record_of_the_same_asker(cx: &mut gpui::TestAppContext) {
        let (before_restart, old_tab) = test_tab(cx);
        let (after_restart, new_tab) = test_tab(cx);
        let asker = || {
            Some(InboxAsker::ClaudeSession {
                session_id: "c8832ec2".to_string(),
            })
        };
        let mut records = Vec::new();
        let mut seen = HashMap::new();
        let mut next_id = 1;
        let now = chrono::Utc::now();
        let no_questions = std::collections::HashSet::new();
        record_finished_tabs(
            &mut records,
            &mut seen,
            vec![finished(before_restart, &old_tab, false, 0, asker())],
            &no_questions,
            &mut next_id,
            now,
        );
        record_finished_tabs(
            &mut records,
            &mut seen,
            vec![finished(after_restart, &new_tab, false, 0, asker())],
            &no_questions,
            &mut next_id,
            now,
        );
        assert_eq!(records.len(), 1);
        assert_eq!(
            records[0].tab.as_ref().map(|tab| tab.item.id()),
            Some(after_restart)
        );
    }

    #[gpui::test]
    fn an_asking_tab_is_not_completed_but_can_fail(cx: &mut gpui::TestAppContext) {
        let (item, tab) = test_tab(cx);
        let asking = std::collections::HashSet::from([item]);
        let mut records = Vec::new();
        let mut seen = HashMap::new();
        let mut next_id = 1;
        let now = chrono::Utc::now();
        let recorded = record_finished_tabs(
            &mut records,
            &mut seen,
            vec![finished(item, &tab, false, 0, None)],
            &asking,
            &mut next_id,
            now,
        );
        assert!(recorded.is_empty());
        // Answering the question leaves the tab Completed: still not recorded.
        let recorded = record_finished_tabs(
            &mut records,
            &mut seen,
            vec![finished(item, &tab, false, 0, None)],
            &std::collections::HashSet::new(),
            &mut next_id,
            now,
        );
        assert!(recorded.is_empty());
        let recorded = record_finished_tabs(
            &mut records,
            &mut seen,
            vec![finished(item, &tab, true, 1, None)],
            &asking,
            &mut next_id,
            now,
        );
        assert_eq!(recorded.len(), 1);
    }

    #[gpui::test]
    fn records_age_by_their_tab_state(cx: &mut gpui::TestAppContext) {
        let (item, tab) = test_tab(cx);
        let mut records = Vec::new();
        let mut seen = HashMap::new();
        let mut next_id = 1;
        let now = chrono::Utc::now();
        record_finished_tabs(
            &mut records,
            &mut seen,
            vec![finished(item, &tab, false, 0, None)],
            &std::collections::HashSet::new(),
            &mut next_id,
            now,
        );

        assert!(!age_inbox_records(&mut records, now, |_| RecordedTabState::Gone));
        assert!(!age_inbox_records(&mut records, now, |_| RecordedTabState::Idle));
        assert!(records[0].confirmed_at.is_none());

        assert!(age_inbox_records(&mut records, now, |_| RecordedTabState::Viewed));
        assert_eq!(records[0].confirmed_at, Some(now));

        let within_ttl = now + chrono::TimeDelta::minutes(59);
        assert!(!age_inbox_records(&mut records, within_ttl, |_| RecordedTabState::Gone));
        assert_eq!(records.len(), 1);
        let past_ttl = now + chrono::TimeDelta::minutes(61);
        assert!(age_inbox_records(&mut records, past_ttl, |_| RecordedTabState::Gone));
        assert!(records.is_empty());

        record_finished_tabs(
            &mut records,
            &mut seen,
            vec![finished(item, &tab, true, 1, None)],
            &std::collections::HashSet::new(),
            &mut next_id,
            now,
        );
        assert!(age_inbox_records(&mut records, now, |_| RecordedTabState::Busy));
        assert!(records.is_empty());
    }

    #[test]
    fn ci_failures_are_recorded_on_a_change_from_a_known_good_status() {
        let pull_request = InboxPullRequest {
            arena_path: PathBuf::from("/src/zed"),
            number: 812,
        };
        let mut records = Vec::new();
        let mut next_id = 1;
        let now = chrono::Utc::now();
        let mut apply = |records: &mut Vec<InboxCompletion>,
                         previous: Option<CiStatus>,
                         next: Option<CiInfo>| {
            apply_ci_status(
                records,
                &pull_request,
                previous.as_ref(),
                next.as_ref(),
                "Retry on 429".to_string(),
                "zed".to_string(),
                &mut next_id,
                now,
            )
        };

        // The first status seen (e.g. at startup) is not news.
        assert_eq!(
            apply(&mut records, None, Some(ci(CiStatus::Failed, &["lint"]))),
            (false, None)
        );
        assert!(records.is_empty());

        let (changed, recorded) = apply(
            &mut records,
            Some(CiStatus::PendingClean),
            Some(ci(CiStatus::PendingWithFailure, &["lint", "test"])),
        );
        assert!(changed && recorded.is_some());
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].failure.as_deref(), Some("Failing: lint, test"));
        assert_eq!(records[0].detail, "PR #812");

        // Still failing: no duplicate.
        assert_eq!(
            apply(
                &mut records,
                Some(CiStatus::PendingWithFailure),
                Some(ci(CiStatus::Failed, &["lint"]))
            ),
            (false, None)
        );
        assert_eq!(records.len(), 1);

        // A dismissed failure stays dismissed while CI keeps failing...
        records.clear();
        assert_eq!(
            apply(&mut records, Some(CiStatus::Failed), Some(ci(CiStatus::Failed, &["lint"]))),
            (false, None)
        );
        assert!(records.is_empty());
        // ...and a recovery followed by a new failure is recorded again.
        assert_eq!(
            apply(&mut records, Some(CiStatus::Failed), Some(ci(CiStatus::AllPassed, &[]))),
            (false, None)
        );
        let (_, recorded) = apply(
            &mut records,
            Some(CiStatus::AllPassed),
            Some(ci(CiStatus::Failed, &["lint"])),
        );
        assert!(recorded.is_some());

        // A response with no status (gh error) leaves the record alone.
        assert_eq!(apply(&mut records, Some(CiStatus::Failed), None), (false, None));
        assert_eq!(records.len(), 1);
    }

    #[test]
    fn a_clean_ci_result_clears_a_failure_persisted_across_a_restart() {
        let pull_request = InboxPullRequest {
            arena_path: PathBuf::from("/src/zed"),
            number: 812,
        };
        let mut records = vec![InboxCompletion {
            id: 4,
            title: "Retry on 429".to_string(),
            arena_path: None,
            detail: "PR #812".to_string(),
            arena_name: "zed".to_string(),
            completed_at: chrono::Utc::now(),
            confirmed_at: None,
            asker: None,
            tab: None,
            failure: Some("Failing: lint".to_string()),
            pull_request: Some(pull_request.clone()),
            hub_task: None,
        }];
        let mut next_id = 5;
        // After a restart `ci_status` is empty, so there is no previous status.
        let (changed, recorded) = apply_ci_status(
            &mut records,
            &pull_request,
            None,
            Some(&ci(CiStatus::PendingClean, &[])),
            "Retry on 429".to_string(),
            "zed".to_string(),
            &mut next_id,
            chrono::Utc::now(),
        );
        assert!(changed && recorded.is_none());
        assert!(records.is_empty());
    }

    #[test]
    fn stale_ci_responses_are_rejected() {
        let arena = gpui::EntityId::from(7u64);
        let key = (arena, 812);
        let mut generations = CiFetchGenerations::default();

        let older = generations.start(key);
        let newer = generations.start(key);
        assert!(!generations.is_current(key, older));
        assert!(generations.is_current(key, newer));

        // Closing the arena or switching its branch invalidates what is in
        // flight, including a request started again for the same key later.
        generations.forget_arena(arena);
        assert!(!generations.is_current(key, newer));
        let after_reset = generations.start(key);
        assert!(!generations.is_current(key, newer));
        assert!(!generations.is_current(key, older));
        assert!(generations.is_current(key, after_reset));
    }

    #[test]
    fn a_superseded_ci_request_leaves_the_pr_due_for_a_fetch() {
        let key = (gpui::EntityId::from(7u64), 812);
        let mut generations = CiFetchGenerations::default();
        let mut last_checked = HashMap::new();
        let now = std::time::Instant::now();

        // A poll batch queues the PR, then a direct fetch (arena switch)
        // starts a newer request before the queued one runs.
        let queued = generations.start(key);
        let direct = generations.start(key);
        assert!(!generations.is_current(key, queued));

        assert!(!generations.accept(key, queued, &mut last_checked, now));
        assert!(last_checked.is_empty());
        assert!(generations.accept(key, direct, &mut last_checked, now));
        assert_eq!(last_checked.get(&key), Some(&now));

        // After the arena closes, a late response does not mark it checked.
        let mut last_checked = HashMap::new();
        let in_flight = generations.start(key);
        generations.forget_arena(key.0);
        assert!(!generations.accept(key, in_flight, &mut last_checked, now));
        assert!(last_checked.is_empty());
    }

    #[test]
    fn inbox_completions_written_before_the_failed_lane_still_load() {
        let older = serde_json::json!([{
            "id": 9,
            "title": "Fix the Inbox",
            "detail": "",
            "arena_name": "zed",
            "completed_at": "2026-10-14T09:12:00Z",
            "asker": null
        }]);
        let restored: Vec<InboxCompletion> = serde_json::from_value(older).expect("deserialize");
        assert!(restored[0].failure.is_none() && restored[0].pull_request.is_none());
    }

    fn task_with(title: &str, issues: Vec<IssueLink>, prs: Vec<PrRef>) -> BoardTask {
        BoardTask {
            id: Uuid::new_v4(),
            title: title.to_string(),
            issues,
            worktrees: Vec::new(),
            archived: false,
            collapsed: false,
            status: None,
            prs,
        }
    }

    fn backlog_issue(issue_key: &str) -> IssueLink {
        IssueLink {
            reference: IssueRef::Backlog {
                issue_key: issue_key.to_string(),
            },
            title: None,
            state: None,
            url: None,
        }
    }

    #[test]
    fn tail_lines_keeps_inner_blank_lines_and_drops_trailing_rows() {
        let content = "one  \n\ntwo\nthree\n   \n\n";
        assert_eq!(tail_lines(content, 2), "two\nthree\n");
        assert_eq!(tail_lines(content, 3), "\ntwo\nthree\n");
        assert_eq!(tail_lines(content, 0), "one\n\ntwo\nthree\n");
        assert_eq!(tail_lines(content, 100), "one\n\ntwo\nthree\n");
        assert_eq!(tail_lines("  \n\n", 5), "");
    }

    #[test]
    fn with_from_line_always_prepends_the_sender() {
        assert_eq!(with_from_line("Codex", "hi"), "[from: Codex]\nhi");
        assert_eq!(
            with_from_line("Codex (unverified)", "[from: Claude]\nhi"),
            "[from: Codex (unverified)]\n[from: Claude]\nhi"
        );
        assert_eq!(with_from_line("Codex", ""), "");
    }

    #[test]
    fn completion_notification_uses_the_first_content_line() {
        use super::completion_notification_text;
        assert_eq!(
            completion_notification_text(
                "\n\n<\\pasted_content id=\"545b\">\n  1317 を修正して\n詳細\n<\\/pasted_content id=\"545b\">",
                "1317 を完了しました。",
            ),
            ("1317 を修正して", Some("1317 を完了しました。")),
        );
        assert_eq!(
            completion_notification_text("\n依頼です。続きです。", " \n 完了。"),
            ("依頼です。続きです。", Some("完了。")),
        );
        assert_eq!(
            completion_notification_text("…", "1317 を完了しました。"),
            ("1317 を完了しました。", None),
        );
        assert_eq!(completion_notification_text(" \n", ""), ("Finished", None));
        assert_eq!(
            completion_notification_text(
                "[from: Task Overview]\nTo do\nGo: #12 Add tests\n  Note: with the Failed lane\n\nRun `agentium todo done <id>`",
                "",
            ),
            ("Go: #12 Add tests", Some("Finished")),
        );
        assert_eq!(
            completion_notification_text(
                "[from: Task Overview]\nAnswer to your `agentium todo ask` question.\nQuestion: Which DB?\nAnswer: Postgres",
                "",
            ),
            ("Question: Which DB?", Some("Finished")),
        );
    }

    #[test]
    fn menu_labels_mark_only_text_that_continues() {
        use super::{prompt_label, truncate_for_menu};
        assert_eq!(
            truncate_for_menu("1317 を完了しました。"),
            "1317 を完了しました。"
        );
        assert_eq!(truncate_for_menu("依頼です。続きです。"), "依頼です。 …");
        assert_eq!(truncate_for_menu("Fix the bug\n\nDetails"), "Fix the bug …");
        assert_eq!(truncate_for_menu("Fix the bug\n\n"), "Fix the bug");
        assert_eq!(
            truncate_for_menu(
                "\n\n<\\pasted_content id=\"545b\">\n  1317 を修正して\n<\\/pasted_content id=\"545b\">"
            ),
            "1317 を修正して",
        );
        assert_eq!(
            truncate_for_menu(
                "[from: Task Overview]\nTo do\nGo: #12 Add tests\n\nGo: #13 Fix flake"
            ),
            "Go: #12 Add tests …",
        );
        assert_eq!(
            truncate_for_menu(&"a".repeat(150)),
            format!("{} …", "a".repeat(100))
        );
        assert_eq!(prompt_label(" \n…\n"), "(no prompt)");
    }

    #[test]
    fn completion_notification_identifies_agent_messages_by_the_opening_line() {
        use super::is_agent_message;
        for request in [
            "<agent-message from=\"abc\">\n[Subagent hand-back] Done\n</agent-message>",
            "<teammate-message teammate_id=\"reviewer\">Done</teammate-message>",
            "[from: Reviewer (unverified)]\nReviewed",
            "\n\n<\\pasted_content id=\"545b\">\n[from: Task Coordinator]\nAnswer\n<\\/pasted_content>",
        ] {
            assert!(is_agent_message(request), "{request}");
        }
        for request in [
            "[from: Task Overview]\nGo: Fix the bug",
            "Investigate this notification:\n<agent-message from=\"abc\">",
            "<agent-message from=\"abc\"> が見出しに出る理由を調べて",
            "Explain the [from: Reviewer] prefix",
        ] {
            assert!(!is_agent_message(request), "{request}");
        }
    }

    #[test]
    fn sender_label_marks_and_sanitizes_unverified_senders() {
        assert_eq!(sender_label(Some("Claude"), Some("Codex")), "Claude");
        assert_eq!(sender_label(None, Some("Codex")), "Codex (unverified)");
        assert_eq!(sender_label(None, None), "unknown (unverified)");
        assert_eq!(
            sender_label(None, Some("Claude]\n[from: Lead")),
            "Claude[from: Lead (unverified)"
        );
        assert_eq!(sender_label(Some("Lead]\u{1b}x"), None), "Leadx");
    }

    #[test]
    fn arena_agent_rows_include_idle_agents_without_title_tracking() {
        assert_eq!(
            super::arena_agent_icon(false, false, Some("codex")),
            Some(ui::IconName::AiOpenAi)
        );
        assert_eq!(
            super::arena_agent_icon(false, false, Some("claude")),
            Some(ui::IconName::AiClaude)
        );
        assert_eq!(
            super::arena_agent_icon(true, false, None),
            Some(ui::IconName::AiOpenAi)
        );
        assert_eq!(
            super::arena_agent_icon(false, true, Some("cargo")),
            Some(ui::IconName::AiClaude)
        );
    }

    #[test]
    fn arena_agent_rows_exclude_shells_and_other_running_processes() {
        for process in [None, Some("zsh"), Some("cargo"), Some("node")] {
            assert_eq!(super::arena_agent_icon(false, false, process), None);
        }
    }

    #[test]
    fn title_driven_state_follows_codex_title_transitions() {
        // A plain title alone (shell prompt, idle Codex) is not tracked.
        assert_eq!(next_title_driven_state(None, TitleState::Idle), None);
        let running = next_title_driven_state(None, TitleState::Busy);
        assert_eq!(running, Some(ClaudeSessionState::Running));
        let waiting = next_title_driven_state(running, TitleState::ActionRequired);
        assert_eq!(waiting, Some(ClaudeSessionState::WaitingPermission));
        let completed = next_title_driven_state(waiting, TitleState::Idle);
        assert_eq!(completed, Some(ClaudeSessionState::Completed));
        // Completed stays until key input clears it; a thread rename does not.
        assert_eq!(next_title_driven_state(completed, TitleState::Idle), completed);
        assert_eq!(
            next_title_driven_state(Some(ClaudeSessionState::Idle), TitleState::Idle),
            Some(ClaudeSessionState::Idle)
        );
        // Codex clears its title on exit.
        assert_eq!(next_title_driven_state(completed, TitleState::Empty), None);
    }

    #[test]
    fn pr_ref_matches_remote_compares_repository_identity() {
        let github = PrRef::GitHub {
            repo: "safx/zed".to_string(),
            number: 1,
        };
        assert!(pr_ref_matches_remote(&github, "https://github.com/safx/zed.git"));
        assert!(pr_ref_matches_remote(&github, "git@github.com:safx/zed.git"));
        assert!(pr_ref_matches_remote(&github, "ssh://git@github.com/safx/zed"));
        assert!(pr_ref_matches_remote(&github, "https://github.com/SafX/Zed"));
        assert!(!pr_ref_matches_remote(&github, "https://github.com/safx/other.git"));
        assert!(!pr_ref_matches_remote(&github, "https://gitlab.com/safx/zed.git"));

        let backlog = PrRef::Backlog {
            web_host: "nulab.backlog.jp".to_string(),
            project: "BLG_AI".to_string(),
            repo: "repo-name".to_string(),
            number: 2,
        };
        assert!(pr_ref_matches_remote(&backlog, "https://nulab.backlog.jp/git/BLG_AI/repo-name.git"));
        assert!(!pr_ref_matches_remote(&backlog, "https://nulab.backlog.jp/git/BLG_AI/other.git"));
        assert!(!pr_ref_matches_remote(&backlog, "https://github.com/safx/zed.git"));
    }

    #[test]
    fn parse_backlog_remote_accepts_known_url_forms() {
        let https = parse_backlog_remote("https://nulab.backlog.jp/git/BLG_AI/repo-name.git")
            .expect("https form");
        assert_eq!(https.web_host, "nulab.backlog.jp");
        assert_eq!(https.project, "BLG_AI");
        assert_eq!(https.repo, "repo-name");

        let scp = parse_backlog_remote("nulab@nulab.git.backlog.jp:/BLG_AI/repo-name.git")
            .expect("scp-like form");
        assert_eq!(scp.web_host, "nulab.backlog.jp");
        assert_eq!(scp.project, "BLG_AI");
        assert_eq!(scp.repo, "repo-name");

        let ssh = parse_backlog_remote("ssh://nulab@nulab.git.backlog.jp/BLG_AI/repo.git")
            .expect("ssh form");
        assert_eq!(ssh.web_host, "nulab.backlog.jp");
        assert_eq!(ssh.project, "BLG_AI");
        assert_eq!(ssh.repo, "repo");

        let without_git_suffix =
            parse_backlog_remote("https://example.backlog.com/git/PROJ/repo").expect("no .git");
        assert_eq!(without_git_suffix.web_host, "example.backlog.com");
        assert_eq!(without_git_suffix.repo, "repo");
    }

    #[test]
    fn parse_backlog_remote_rejects_non_backlog_urls() {
        assert!(parse_backlog_remote("https://github.com/safx/zed.git").is_none());
        assert!(parse_backlog_remote("git@github.com:safx/zed.git").is_none());
        // A Backlog host without the /git/ prefix is not a git remote.
        assert!(parse_backlog_remote("https://nulab.backlog.jp/view/PROJ-1").is_none());
        assert!(parse_backlog_remote("").is_none());
        assert!(parse_backlog_remote("https://nulab.backlog.jp/git/PROJ").is_none());
    }

    #[test]
    fn backlog_issue_keys_in_branch_extracts_key_segments() {
        assert_eq!(
            backlog_issue_keys_in_branch("BLG_AI-517/real-usage-queries"),
            vec!["BLG_AI-517".to_string()]
        );
        assert_eq!(
            backlog_issue_keys_in_branch("PROJ-1"),
            vec!["PROJ-1".to_string()]
        );
        assert!(backlog_issue_keys_in_branch("feature/add-thing").is_empty());
        assert!(backlog_issue_keys_in_branch("main").is_empty());
        // Lowercase project prefixes are not Backlog keys.
        assert!(backlog_issue_keys_in_branch("fix-123/things").is_empty());
        // Uppercase segments that look like keys are accepted (false positives
        // are handled by the negative cache at resolution time).
        assert_eq!(
            backlog_issue_keys_in_branch("FIX-123/things"),
            vec!["FIX-123".to_string()]
        );
    }

    fn github_pr(number: u32, html_url: &str) -> PrInfo {
        PrInfo {
            number,
            title: "".into(),
            status: PrStatus::Open,
            html_url: html_url.to_string().into(),
            review_decision: None,
            review_count: 0,
            head_sha: "".into(),
            reviews: Vec::new(),
            base_ref: "main".into(),
            provider: PrProvider::GitHub,
            reference: None,
            head_ref: "".into(),
        }
    }

    #[test]
    fn issue_keys_are_mentioned_only_as_whole_keys() {
        let key = "BLG_AI_INTEGRATION-866";
        assert!(mentions_issue_key("docs/BLG_AI_INTEGRATION-866-continuation-remnants", key));
        assert!(mentions_issue_key("BLG_AI_INTEGRATION-866 fix(backend): accept", key));
        assert!(!mentions_issue_key("docs/BLG_AI_INTEGRATION-8660-other", key));
        assert!(!mentions_issue_key("XBLG_AI_INTEGRATION-866", key));
        assert!(!mentions_issue_key("main", key));
    }

    #[test]
    fn a_branch_pr_is_recorded_on_the_only_task_or_on_tasks_it_mentions() {
        let first = Uuid::from_u128(1);
        let second = Uuid::from_u128(2);
        assert_eq!(recording_targets(&[(first, Vec::new())], Some("main"), "Title"), vec![first]);

        let shared = [
            (first, vec!["PROJ-1".to_string()]),
            (second, vec!["PROJ-2".to_string()]),
        ];
        assert_eq!(recording_targets(&shared, Some("feature/PROJ-2-x"), "Title"), vec![second]);
        assert_eq!(recording_targets(&shared, Some("feature/x"), "PROJ-1 Fix"), vec![first]);
        assert!(recording_targets(&shared, Some("feature/x"), "Fix").is_empty());
        assert!(recording_targets(&[], Some("feature/PROJ-1"), "Fix").is_empty());
    }

    #[test]
    fn a_branch_pr_is_named_after_the_origin_unless_another_owner_hosts_it() {
        let renamed = github_pr(995, "https://github.com/acme/new-name/pull/995");
        let reference = branch_pr_reference(Some("https://github.com/acme/old-name.git"), &renamed);
        assert_eq!(
            reference,
            Some(PrRef::GitHub {
                repo: "acme/old-name".to_string(),
                number: 995
            })
        );

        let upstream = github_pr(7, "https://github.com/upstream/project/pull/7");
        let reference = branch_pr_reference(Some("git@github.com:me/project.git"), &upstream);
        assert_eq!(
            reference,
            Some(PrRef::GitHub {
                repo: "upstream/project".to_string(),
                number: 7
            })
        );
    }

    #[test]
    fn a_pr_matches_its_reference_after_a_rename_and_by_url_when_cached_without_one() {
        let linked = PrRef::GitHub {
            repo: "acme/old-name".to_string(),
            number: 995,
        };
        let mut pr = github_pr(995, "https://github.com/acme/new-name/pull/995");
        assert!(!pr.is_reference(&linked));
        pr.reference = Some(linked.clone());
        assert!(pr.is_reference(&linked));

        let cached: PrInfo = serde_json::from_value(serde_json::json!({
            "number": 995,
            "title": "t",
            "status": "open",
            "html_url": "https://github.com/acme/old-name/pull/995",
            "review_decision": null,
            "review_count": 0,
            "head_sha": "",
            "reviews": [],
            "base_ref": "main",
            "provider": "github",
        }))
        .unwrap();
        assert!(cached.is_reference(&linked));
    }

    #[test]
    fn task_fetch_inputs_omits_backlog_keys_without_a_backlog_api_key() {
        let task = task_with("t", vec![backlog_issue("PROJ-1")], Vec::new());
        let (keys, _prs) = task_fetch_inputs(&[&task], false);
        assert!(keys.is_empty());
        let (keys, _prs) = task_fetch_inputs(&[&task], true);
        assert_eq!(keys, vec!["PROJ-1".to_string()]);
    }

    #[test]
    fn task_fetch_inputs_dedupes_shared_keys_and_prs_across_tasks() {
        let pr = PrRef::GitHub {
            repo: "safx/zed".to_string(),
            number: 1,
        };
        let task_a = task_with("a", vec![backlog_issue("PROJ-1")], vec![pr.clone()]);
        let task_b = task_with("b", vec![backlog_issue("PROJ-1")], vec![pr.clone()]);
        let (keys, prs) = task_fetch_inputs(&[&task_a, &task_b], true);
        assert_eq!(keys, vec!["PROJ-1".to_string()]);
        assert_eq!(prs, vec![pr]);
    }

    #[test]
    fn task_fetch_inputs_includes_a_pr_only_the_second_shared_task_linked() {
        // Regression case for §3.6: worktree shared by task A and task B,
        // where only B manually linked a PR. Aggregating from A alone would
        // drop B's PR from the shared pr_cache/pr_info entry.
        let pr = PrRef::GitHub {
            repo: "safx/zed".to_string(),
            number: 7,
        };
        let task_a = task_with("a", Vec::new(), Vec::new());
        let task_b = task_with("b", Vec::new(), vec![pr.clone()]);
        let (_keys, prs) = task_fetch_inputs(&[&task_a, &task_b], false);
        assert_eq!(prs, vec![pr]);
    }

    #[test]
    fn tasks_sharing_arena_finds_only_tasks_live_on_that_arena_index() {
        let shared_task = Uuid::new_v4();
        let other_arena_task = Uuid::new_v4();
        let closed_task = Uuid::new_v4();
        let mut task_worktrees: HashMap<Uuid, Vec<WorktreeRow>> = HashMap::new();
        // Two tasks share arena 0 (mirrors §3.6's shared-worktree regression case).
        task_worktrees.insert(shared_task, vec![WorktreeRow::Live { arena_index: 0 }]);
        task_worktrees.insert(
            other_arena_task,
            vec![WorktreeRow::Live { arena_index: 1 }],
        );
        task_worktrees.insert(
            closed_task,
            vec![WorktreeRow::Closed {
                path: PathBuf::from("/tmp/example"),
            }],
        );
        // A second, non-shared task also lives on arena 0.
        let second_shared_task = Uuid::new_v4();
        task_worktrees.insert(second_shared_task, vec![WorktreeRow::Live { arena_index: 0 }]);

        let mut result = tasks_sharing_arena(&task_worktrees, 0);
        result.sort();
        let mut expected = vec![shared_task, second_shared_task];
        expected.sort();
        assert_eq!(result, expected);
        assert!(tasks_sharing_arena(&task_worktrees, 2).is_empty());
    }

    #[test]
    fn selection_stays_on_the_selected_task_when_the_arena_is_shared() {
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();
        let other = Uuid::new_v4();
        assert_eq!(resolve_selected_task(Some(second), &[first, second]), Some(second));
        assert_eq!(resolve_selected_task(Some(other), &[first, second]), Some(first));
        assert_eq!(resolve_selected_task(None, &[first, second]), Some(first));
        assert_eq!(resolve_selected_task(Some(other), &[]), None);
    }

    #[test]
    fn task_dot_entries_name_their_arena() {
        use super::secondary_with_arena_name;
        assert_eq!(
            secondary_with_arena_name("zed", "PID 63827"),
            "zed · PID 63827"
        );
        assert_eq!(secondary_with_arena_name("zed", ""), "zed");
        assert_eq!(
            secondary_with_arena_name("zed", "\n\n完了しました。続きです。"),
            "zed · 完了しました。 …"
        );
    }

    #[test]
    fn a_task_shows_only_the_state_that_most_needs_the_user() {
        let present = |count| TaskStateDot {
            count,
            entries: Vec::new(),
        };
        let mut dots = TaskStatusDots::default();
        assert_eq!(dots.most_urgent(), None);
        dots.running = present(2);
        assert_eq!(dots.most_urgent(), Some(TaskDotState::Running));
        assert_eq!(dots.others_than(TaskDotState::Running), None);
        dots.ready = present(1);
        assert_eq!(dots.most_urgent(), Some(TaskDotState::Ready));
        dots.error = present(1);
        assert_eq!(dots.most_urgent(), Some(TaskDotState::Error));
        dots.permission = present(1);
        // A busy non-agent process never takes the left dot.
        dots.busy = present(3);
        assert_eq!(dots.most_urgent(), Some(TaskDotState::Permission));
        assert_eq!(
            dots.others_than(TaskDotState::Permission).as_deref(),
            Some("Also 1 failed, 1 completed, 2 running")
        );
    }

    #[test]
    fn selecting_a_task_returns_to_its_last_active_arena() {
        let arena_a = gpui::EntityId::from(1u64);
        let arena_b = gpui::EntityId::from(2u64);
        let closed = gpui::EntityId::from(3u64);
        let live = [(0, arena_a), (1, arena_b)];
        assert_eq!(arena_to_open_for_task(Some(arena_b), &live), Some(1));
        assert_eq!(arena_to_open_for_task(Some(closed), &live), Some(0));
        assert_eq!(arena_to_open_for_task(None, &live), Some(0));
        assert_eq!(arena_to_open_for_task(Some(arena_a), &[]), None);
    }
}
