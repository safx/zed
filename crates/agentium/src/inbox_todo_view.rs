use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use chrono::{DateTime, Utc};
use editor::{Editor, EditorEvent};
use gpui::{
    AnyElement, App, AppContext as _, Bounds, ClickEvent, Context, Entity, EntityId, EventEmitter, FocusHandle,
    Focusable, FontWeight, Hsla, InteractiveElement, IntoElement, MouseButton, MouseDownEvent,
    ParentElement, Pixels, Point,
    Refineable as _, Render, SharedString, StatefulInteractiveElement, StyleRefinement, Styled,
    Subscription, TextStyleRefinement, UnderlineStyle, Window, div, prelude::FluentBuilder as _,
    px, rems,
};
use markdown::{Markdown, MarkdownElement, MarkdownStyle};
use ui::{
    ActiveTheme, Button, ButtonCommon as _, Clickable as _, Disableable as _, Disclosure, Icon, IconName,
    IconSize, LabelSize, Toggleable as _, h_flex, v_flex,
};
use util::ResultExt as _;
use uuid::Uuid;
use workspace::Pane;

use crate::arena::Arena;
use crate::task_overview::PlanPosition;
use crate::{InboxAsker, inbox_todo_color, with_from_line};

gpui::actions!(
    agentium_inbox_todo,
    [
        /// Send the chosen answers to the assigned agents.
        SendAnswers
    ]
);

pub(crate) const KEY_CONTEXT: &str = "InboxTodo";

pub const MAX_TODO_TITLE_CHARS: usize = 200;
pub const MAX_TODO_TEXT_CHARS: usize = 2000;
/// Open items (not Done) one task, or one task-less arena, may hold.
pub const MAX_OPEN_TODOS_PER_SCOPE: usize = 30;
/// Done items older than this are dropped when the store loads.
const DONE_RETENTION_DAYS: i64 = 30;
/// A proposal nobody touched for this long moves under Stale.
pub const STALE_AFTER: chrono::TimeDelta = chrono::TimeDelta::days(3);

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InboxTodoKind {
    /// The user does something, then answers "Done".
    UserTask,
    /// The user decides whether an agent does it ("Go" / "Skip").
    Proposal,
}

/// Who created, requested or closed an item. A human has no session
/// identity: the CLI resolves the caller's tab, and a plain shell has no
/// agent in it.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "who", rename_all = "snake_case")]
pub enum TodoCreator {
    Session { asker: InboxAsker },
    Human,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoState {
    Open,
    Assigned,
    Requested,
    Done,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoOutcome {
    Completed,
    Skipped,
    Dismissed,
}

/// A session working on an item, with where its tab lived so the tab can be
/// brought back after it closed. The item's own arena is where it was
/// created, which can differ.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Assignee {
    pub asker: InboxAsker,
    pub arena_path: Option<PathBuf>,
    pub arena_name: String,
}

/// Set when the item was requested: by the user's Go, or by the agent that
/// created it for itself.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TodoRequest {
    /// The user's condition; it overrides `detail` but never rewrites it.
    pub note: Option<String>,
    pub at: DateTime<Utc>,
    pub by: TodoCreator,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TodoResolution {
    pub outcome: TodoOutcome,
    pub note: Option<String>,
    pub at: DateTime<Utc>,
    pub by: TodoCreator,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TodoItem {
    pub id: u64,
    /// `None` for an arena that belongs to no task.
    pub task_id: Option<Uuid>,
    /// The arena the item was created in; the default when a session is
    /// attached from the overview.
    pub arena_path: Option<PathBuf>,
    /// Kept from lists written before `arena_path` existed; such items are
    /// matched to a scope by name.
    pub arena_name: String,
    pub branch: Option<String>,
    pub kind: InboxTodoKind,
    pub title: String,
    pub detail: Option<String>,
    pub created_by: TodoCreator,
    pub assigned: Vec<Assignee>,
    pub state: TodoState,
    pub request: Option<TodoRequest>,
    /// `Some` exactly when `state` is `Done`.
    pub resolution: Option<TodoResolution>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Position in the task's order from `todo sort`. `None` until then,
    /// which puts the item after the ordered ones of its group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rank: Option<u32>,
    /// Not needed to finish the task: listed apart, under Off task.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub aside: bool,
}

impl TodoItem {
    pub fn is_open(&self) -> bool {
        self.state != TodoState::Done
    }

    /// Derived from `updated_at` rather than stored, so every change to the
    /// item brings it back without each writer clearing a flag. User tasks
    /// never go stale: they are what the user promised to do, and hiding
    /// them would lose that promise.
    pub fn is_stale(&self, now: DateTime<Utc>) -> bool {
        self.is_open()
            && !self.aside
            && self.kind == InboxTodoKind::Proposal
            && now - self.updated_at >= STALE_AFTER
    }

    pub fn counts_as_pending(&self, now: DateTime<Utc>) -> bool {
        self.is_open() && !self.aside && !self.is_stale(now)
    }

    pub fn is_assigned_to(&self, asker: &InboxAsker) -> bool {
        self.assigned.iter().any(|assignee| &assignee.asker == asker)
    }

    /// Only an assigned session closes or edits an item. The user does both
    /// from the overview as `Human`. This is a guard against accidents, not a
    /// boundary: any session may assign itself first.
    fn may_write(&self, by: &TodoCreator) -> bool {
        match by {
            TodoCreator::Human => true,
            TodoCreator::Session { asker } => self.is_assigned_to(asker),
        }
    }
}

/// What `add` needs besides the generated id and timestamps.
pub struct TodoDraft {
    pub task_id: Option<Uuid>,
    pub arena_path: Option<PathBuf>,
    pub arena_name: String,
    pub branch: Option<String>,
    pub kind: InboxTodoKind,
    pub title: String,
    pub detail: Option<String>,
    pub created_by: TodoCreator,
    /// The creating session when it keeps the item; `None` leaves it Open.
    pub assignee: Option<Assignee>,
}

/// Which items an overview shows. `task_id` is authoritative: an item owned
/// by a task appears only there, even when another task shares its worktree
/// or the arena later moved. Only task-less items fall back to the arena's
/// path, or to its name for items saved before paths were recorded.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TodoScope {
    pub task_id: Option<Uuid>,
    pub arena_paths: Vec<PathBuf>,
    pub arena_names: Vec<String>,
}

impl TodoScope {
    pub fn contains(&self, item: &TodoItem) -> bool {
        match (self.task_id, item.task_id) {
            (Some(scope_task), Some(item_task)) => scope_task == item_task,
            (None, Some(_)) => false,
            (_, None) => match &item.arena_path {
                Some(path) => self.arena_paths.iter().any(|candidate| candidate == path),
                None => self.arena_names.contains(&item.arena_name),
            },
        }
    }
}

pub fn validate_todo_title(title: &str) -> anyhow::Result<String> {
    let title = title.trim();
    if title.is_empty() {
        anyhow::bail!("the title is empty");
    }
    if title.chars().count() > MAX_TODO_TITLE_CHARS {
        anyhow::bail!("the title is longer than {MAX_TODO_TITLE_CHARS} characters");
    }
    Ok(title.to_string())
}

/// Trims and drops empty text; detail and notes share one limit.
pub fn validate_todo_text(label: &str, text: Option<&str>) -> anyhow::Result<Option<String>> {
    let Some(text) = text.map(str::trim).filter(|text| !text.is_empty()) else {
        return Ok(None);
    };
    if text.chars().count() > MAX_TODO_TEXT_CHARS {
        anyhow::bail!("the {label} is longer than {MAX_TODO_TEXT_CHARS} characters");
    }
    Ok(Some(text.to_string()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TodoChoice {
    Done,
    Go,
    Skip,
}

impl TodoChoice {
    fn allowed_for(self, kind: InboxTodoKind) -> bool {
        matches!(
            (self, kind),
            (Self::Done, InboxTodoKind::UserTask) | (Self::Go | Self::Skip, InboxTodoKind::Proposal)
        )
    }

    fn label(self) -> &'static str {
        match self {
            Self::Done => "Done",
            Self::Go => "Go",
            Self::Skip => "Skip",
        }
    }
}

/// Names what the button does with the chosen items: only Go sends a
/// message, while Skip and Done close items without sending anything.
fn send_button_label(choices: impl IntoIterator<Item = TodoChoice>) -> &'static str {
    let (mut sends, mut closes) = (false, false);
    for choice in choices {
        match choice {
            TodoChoice::Go => sends = true,
            TodoChoice::Done | TodoChoice::Skip => closes = true,
        }
    }
    match (sends, closes) {
        (true, true) => "Apply",
        (false, true) => "Close",
        _ => "Send",
    }
}

/// The message one agent receives for the items the user sent it with Go.
/// Items are named by id and title: the agent lists them with `todo list`
/// and closes them with `todo done <id>`.
pub(crate) const TODO_REQUEST_HEADER: &str = "To do";

pub(crate) fn todo_request_message(items: &[(&TodoItem, Option<&str>, &[OpenAsk])]) -> String {
    let blocks: Vec<String> = items
        .iter()
        .map(|(item, note, asks)| {
            let mut block = format!("Go: #{} {}", item.id, item.title);
            if let Some(detail) = &item.detail {
                push_item_field(&mut block, ":: ", detail);
            }
            if let Some(note) = note {
                push_item_field(&mut block, "Note: ", note);
            }
            for ask in *asks {
                push_item_field(&mut block, "Still open: ", &ask.describe());
            }
            block
        })
        .collect();
    let still_open = if items.iter().any(|(_, _, asks)| !asks.is_empty()) {
        "\n\n`Still open:` lines are what the agent that proposed the item asked the user and the user has not answered or closed. This Go and its note do not answer them: if the work depends on one, ask with `agentium todo ask` before starting, and do not close them yourself."
    } else {
        ""
    };
    format!(
        "{TODO_REQUEST_HEADER}\n{}{still_open}\n\nRun `agentium todo done <id>` for each item once it is finished.",
        blocks.join("\n\n")
    )
}

/// A question an agent asked with `todo ask` that the user has not answered.
/// Questions it went on assuming the answer to are left out: by design they
/// stand unless the user picks another option.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PendingQuestion {
    pub(crate) id: u64,
    pub(crate) asker: InboxAsker,
    pub(crate) question: String,
}

/// Something the agent that proposed an item asked of the user, still open.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum OpenAsk {
    UserTask { id: u64, title: String },
    Question { id: u64, question: String },
}

impl OpenAsk {
    fn id(&self) -> u64 {
        match self {
            Self::UserTask { id, .. } | Self::Question { id, .. } => *id,
        }
    }

    fn describe(&self) -> String {
        match self {
            OpenAsk::UserTask { id, title } => format!("#{id} You do: {title}"),
            OpenAsk::Question { id, question } => format!("#{id} Question: {question}"),
        }
    }
}

/// The open You do items of the same task and the unanswered questions of
/// the session that proposed `proposal`. The link between a proposal and the
/// decisions it waits on is not recorded, so a user could Go it without
/// seeing that its agent still waits on them; these are shown beside it.
pub(crate) fn open_asks(
    proposal: &TodoItem,
    items: &[TodoItem],
    questions: &[PendingQuestion],
) -> Vec<OpenAsk> {
    if proposal.kind != InboxTodoKind::Proposal {
        return Vec::new();
    }
    let TodoCreator::Session { asker } = &proposal.created_by else {
        return Vec::new();
    };
    let same_place = |item: &TodoItem| match (item.task_id, proposal.task_id) {
        (Some(item_task), Some(proposal_task)) => item_task == proposal_task,
        (None, None) => item.arena_path == proposal.arena_path,
        _ => false,
    };
    let user_tasks = items
        .iter()
        .filter(|item| {
            item.is_open()
                && item.kind == InboxTodoKind::UserTask
                && item.created_by == proposal.created_by
                && same_place(item)
        })
        .map(|item| OpenAsk::UserTask {
            id: item.id,
            title: item.title.clone(),
        });
    let questions = questions
        .iter()
        .filter(|question| &question.asker == asker)
        .map(|question| OpenAsk::Question {
            id: question.id,
            question: question.question.clone(),
        });
    user_tasks.chain(questions).collect()
}

// A note at the end of a long detail line was misread as applying to every
// item, so each field starts its own indented line under its item.
fn push_item_field(block: &mut String, label: &str, text: &str) {
    let mut lines = text.lines();
    block.push_str("\n  ");
    block.push_str(label);
    block.push_str(lines.next().unwrap_or_default());
    for line in lines {
        block.push_str("\n    ");
        block.push_str(line);
    }
}

/// Where a tab is now. Tabs move between panes and a closed tab's entity can
/// outlive it, so only membership in a current pane counts.
pub(crate) fn find_item_location(
    arenas: &[Entity<Arena>],
    item_id: EntityId,
    cx: &App,
) -> Option<(Entity<Arena>, Entity<Pane>, Box<dyn workspace::ItemHandle>)> {
    for arena in arenas {
        for pane in arena.read(cx).center.panes() {
            if let Some(item) = pane
                .read(cx)
                .items()
                .find(|item| item.item_id() == item_id)
            {
                return Some((arena.clone(), pane.clone(), item.boxed_clone()));
            }
        }
    }
    None
}

/// Assignees recorded without a path only know the arena's display name,
/// which several worktrees can share; guessing would resume the agent in the
/// wrong directory, so the name must match exactly one open arena.
pub(crate) fn todo_restore_path(
    assignee: &Assignee,
    open_arenas: &[(String, PathBuf)],
) -> Result<PathBuf, String> {
    if let Some(path) = &assignee.arena_path {
        return Ok(path.clone());
    }
    let mut matches = open_arenas
        .iter()
        .filter(|(name, _)| *name == assignee.arena_name);
    match (matches.next(), matches.next()) {
        (Some((_, path)), None) => Ok(path.clone()),
        _ => Err(format!(
            "Cannot tell which arena '{}' is; open the tab manually.",
            assignee.arena_name
        )),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PendingRestore {
    Launching { asker: InboxAsker },
    /// Started in this tab; waiting for its session to reconnect.
    Launched { asker: InboxAsker, item_id: EntityId },
}

impl PendingRestore {
    pub(crate) fn asker(&self) -> &InboxAsker {
        match self {
            Self::Launching { asker } | Self::Launched { asker, .. } => asker,
        }
    }
}

/// Applies the outcome of resuming the session and returns the error to
/// show on the row when it failed.
pub(crate) fn record_restore_launch(
    pending: &mut HashMap<u64, PendingRestore>,
    todo_id: u64,
    result: anyhow::Result<EntityId>,
) -> Option<String> {
    match result {
        Ok(item_id) => {
            if let Some(entry) = pending.get_mut(&todo_id) {
                let asker = entry.asker().clone();
                *entry = PendingRestore::Launched { asker, item_id };
            }
            None
        }
        Err(error) => {
            pending.remove(&todo_id);
            Some(format!("Could not restore the tab: {error:#}"))
        }
    }
}

pub(crate) struct RestoreObservation {
    pub(crate) item_exists: bool,
    pub(crate) assignee_open: bool,
    pub(crate) launched_tab_open: bool,
}

#[derive(Debug, PartialEq)]
pub(crate) enum RestoreOutcome {
    Open,
    Failed(String),
}

/// Settles pending restorations at a sync: a reconnected assignee is done, a
/// vanished item is forgotten, and a launched tab that closed before its
/// session reconnected fails so that the next click retries.
pub(crate) fn advance_pending_restores(
    pending: &mut HashMap<u64, PendingRestore>,
    observe: impl Fn(u64, &PendingRestore) -> RestoreObservation,
) -> Vec<(u64, RestoreOutcome)> {
    let mut outcomes = Vec::new();
    pending.retain(|todo_id, restore| {
        let observation = observe(*todo_id, restore);
        if !observation.item_exists {
            return false;
        }
        if observation.assignee_open {
            outcomes.push((*todo_id, RestoreOutcome::Open));
            return false;
        }
        if matches!(restore, PendingRestore::Launched { .. }) && !observation.launched_tab_open {
            outcomes.push((
                *todo_id,
                RestoreOutcome::Failed(
                    "The restored tab closed before its session reconnected.".to_string(),
                ),
            ));
            return false;
        }
        true
    });
    outcomes.sort_by_key(|(todo_id, _)| *todo_id);
    outcomes
}

/// The persisted form: items of every task, plus a version so the per-tab
/// lists written by earlier versions (a bare array) are recognized.
#[derive(serde::Serialize, serde::Deserialize)]
struct TodoFile {
    version: u32,
    items: Vec<TodoItem>,
}

const TODO_FILE_VERSION: u32 = 2;

/// One per-tab list as versions before `TodoFile` wrote it.
#[derive(serde::Deserialize)]
struct LegacyTodoList {
    id: u64,
    #[serde(default)]
    arena_name: String,
    #[serde(default = "Utc::now")]
    updated_at: DateTime<Utc>,
    #[serde(default)]
    asker: Option<InboxAsker>,
    #[serde(default)]
    items: Vec<LegacyTodoItem>,
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    arena_path: Option<PathBuf>,
}

#[derive(serde::Deserialize)]
struct LegacyTodoItem {
    kind: InboxTodoKind,
    title: String,
    #[serde(default)]
    detail: Option<String>,
}

/// Turns per-tab lists into items. The list's tab becomes the assignee of
/// every item, which stays Requested as the agent had already taken it on;
/// a list without an asker (a plain terminal) becomes unassigned Open items.
fn migrate_legacy_lists(
    lists: Vec<LegacyTodoList>,
    resolve_task: &dyn Fn(&Path) -> Option<Uuid>,
    next_id: &mut u64,
) -> Vec<TodoItem> {
    let mut items = Vec::new();
    for list in lists {
        let task_id = list.arena_path.as_deref().and_then(resolve_task);
        let (created_by, assignee, state, request) = match &list.asker {
            Some(asker) => (
                TodoCreator::Session {
                    asker: asker.clone(),
                },
                Some(Assignee {
                    asker: asker.clone(),
                    arena_path: list.arena_path.clone(),
                    arena_name: list.arena_name.clone(),
                }),
                TodoState::Requested,
                Some(TodoRequest {
                    note: None,
                    at: list.updated_at,
                    by: TodoCreator::Session {
                        asker: asker.clone(),
                    },
                }),
            ),
            None => (TodoCreator::Human, None, TodoState::Open, None),
        };
        for item in list.items {
            let id = *next_id;
            *next_id += 1;
            items.push(TodoItem {
                id,
                task_id,
                arena_path: list.arena_path.clone(),
                arena_name: list.arena_name.clone(),
                branch: list.branch.clone(),
                kind: item.kind,
                title: item.title,
                detail: item.detail,
                created_by: created_by.clone(),
                assigned: assignee.clone().into_iter().collect(),
                state,
                request: request.clone(),
                resolution: None,
                created_at: list.updated_at,
                updated_at: list.updated_at,
                rank: None,
                aside: false,
            });
        }
        // Ids of the old lists shared the Inbox counter; keep moving past them.
        *next_id = (*next_id).max(list.id + 1);
    }
    items
}

/// Parses either file format. Legacy ids are reassigned from `next_id`; the
/// flag says so, and the caller writes the result back before anything
/// else can hand those ids out again.
fn parse_todo_file(
    content: &[u8],
    resolve_task: &dyn Fn(&Path) -> Option<Uuid>,
    next_id: &mut u64,
) -> anyhow::Result<(Vec<TodoItem>, bool)> {
    let value: serde_json::Value = serde_json::from_slice(content)?;
    if value.is_array() {
        let lists: Vec<LegacyTodoList> = serde_json::from_value(value)?;
        return Ok((migrate_legacy_lists(lists, resolve_task, next_id), true));
    }
    let file: TodoFile = serde_json::from_value(value)?;
    anyhow::ensure!(
        file.version <= TODO_FILE_VERSION,
        "todo.json version {} is newer than this Agentium",
        file.version
    );
    Ok((file.items, false))
}

/// Keeps every open item and the Done items closed within the retention.
fn prune_done(items: Vec<TodoItem>, now: DateTime<Utc>) -> Vec<TodoItem> {
    items
        .into_iter()
        .filter(|item| match &item.resolution {
            Some(resolution) => now - resolution.at < chrono::Duration::days(DONE_RETENTION_DAYS),
            None => true,
        })
        .collect()
}

/// What `send` did, for the view to report.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct SendReport {
    pub(crate) closed: usize,
    pub(crate) requested: usize,
}

/// Every task's To do items. An entity of its own so the overview can
/// observe it, and so tests can use it without `AgentiumApp` (whose
/// construction reads and writes the user's data_dir).
pub(crate) struct InboxTodos {
    items: Vec<TodoItem>,
    /// The user's draft answers; cheap to redo, so not persisted.
    choices: HashMap<u64, TodoChoice>,
    /// Sessions that already received Go for an item whose other sessions
    /// could not be reached, with the note they received, so a retry with
    /// the same note does not ask them twice and a retry with an edited
    /// note starts over. Cleared once the item is Requested or the choice
    /// changes.
    delivered: HashMap<u64, (Option<String>, Vec<InboxAsker>)>,
    /// Claude holds its most recent Go. Codex can buffer several requests
    /// while busy, so only the inputs of the current turn count as held.
    holders: HashMap<u64, Vec<InboxAsker>>,
    codex_queues: HashMap<Uuid, BTreeSet<u64>>,
    /// Requested items whose last holder stopped short (a cancelled turn, an
    /// ended session) before closing them.
    interrupted: HashSet<u64>,
    /// The file held legacy lists; their new ids are final only once
    /// `persist_migration` wrote them.
    migrated: bool,
    path: Option<PathBuf>,
    writer: crate::SerialWriter,
}

impl InboxTodos {
    /// `next_id` is the shared Inbox counter: migrated legacy items take ids
    /// from it and advance it.
    pub(crate) fn load(
        path: Option<PathBuf>,
        resolve_task: &dyn Fn(&Path) -> Option<Uuid>,
        next_id: &mut u64,
    ) -> Self {
        let (items, migrated) = path
            .as_ref()
            .and_then(|path| std::fs::read(path).ok().map(|content| (path, content)))
            .and_then(|(path, content)| {
                parse_todo_file(&content, resolve_task, next_id)
                    .with_context(|| format!("Failed to parse {}", path.display()))
                    .log_err()
            })
            .unwrap_or_default();
        Self {
            items: prune_done(items, Utc::now()),
            choices: HashMap::new(),
            delivered: HashMap::new(),
            holders: HashMap::new(),
            codex_queues: HashMap::new(),
            interrupted: HashSet::new(),
            migrated,
            path,
            writer: crate::SerialWriter::default(),
        }
    }

    /// Writes a migrated file back at once, so the ids the migration handed
    /// out survive a restart that writes nothing else.
    pub(crate) fn persist_migration(&mut self, cx: &mut Context<Self>) {
        if self.migrated {
            self.migrated = false;
            self.persist(cx);
        }
    }

    #[cfg(test)]
    pub(crate) fn new(path: Option<PathBuf>) -> Self {
        let mut next_id = 1;
        Self::load(path, &|_| None, &mut next_id)
    }

    pub(crate) fn items(&self) -> &[TodoItem] {
        &self.items
    }

    pub(crate) fn item(&self, todo_id: u64) -> Option<&TodoItem> {
        self.items.iter().find(|item| item.id == todo_id)
    }

    pub(crate) fn max_id(&self) -> Option<u64> {
        self.items.iter().map(|item| item.id).max()
    }

    pub(crate) fn choice(&self, todo_id: u64) -> Option<TodoChoice> {
        self.choices.get(&todo_id).copied()
    }

    fn item_mut(&mut self, todo_id: u64) -> anyhow::Result<&mut TodoItem> {
        self.items
            .iter_mut()
            .find(|item| item.id == todo_id)
            .with_context(|| format!("no To do item #{todo_id}"))
    }

    fn open_items_in_same_scope(&self, draft: &TodoDraft) -> Vec<&TodoItem> {
        self.items
            .iter()
            .filter(|item| item.is_open())
            .filter(|item| match draft.task_id {
                Some(task_id) => item.task_id == Some(task_id),
                None => item.task_id.is_none() && item.arena_path == draft.arena_path,
            })
            .collect()
    }

    pub(crate) fn add(
        &mut self,
        draft: TodoDraft,
        next_id: &mut u64,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<u64> {
        let title = validate_todo_title(&draft.title)?;
        let detail = validate_todo_text("detail", draft.detail.as_deref())?;
        let now = Utc::now();
        let open = self.open_items_in_same_scope(&draft);
        // Stale and Off task items still count: the cap stops an agent from
        // adding without end, and folded items would let it.
        if open.len() >= MAX_OPEN_TODOS_PER_SCOPE {
            let stale = open.iter().filter(|item| item.is_stale(now)).count();
            let aside = open.iter().filter(|item| item.aside).count();
            anyhow::bail!(
                "this task already has {MAX_OPEN_TODOS_PER_SCOPE} open To do items \
                 ({stale} under Stale, {aside} under Off task); close some first"
            );
        }
        let id = *next_id;
        *next_id += 1;
        let (state, request) = match (&draft.assignee, &draft.created_by) {
            (Some(_), TodoCreator::Session { .. }) => (
                TodoState::Requested,
                Some(TodoRequest {
                    note: None,
                    at: now,
                    by: draft.created_by.clone(),
                }),
            ),
            (Some(_), TodoCreator::Human) => (TodoState::Assigned, None),
            (None, _) => (TodoState::Open, None),
        };
        self.items.push(TodoItem {
            id,
            task_id: draft.task_id,
            arena_path: draft.arena_path,
            arena_name: draft.arena_name,
            branch: draft.branch,
            kind: draft.kind,
            title,
            detail,
            created_by: draft.created_by,
            assigned: draft.assignee.into_iter().collect(),
            state,
            request,
            resolution: None,
            created_at: now,
            updated_at: now,
            rank: None,
            aside: false,
        });
        self.persist(cx);
        cx.notify();
        Ok(id)
    }

    /// Orders the scope's open items as `todo sort` listed them; `aside`
    /// moves its items under Off task, in its own order.
    pub(crate) fn sort(
        &mut self,
        scope: &TodoScope,
        ordered: &[u64],
        aside: &[u64],
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let open: Vec<u64> = self
            .items
            .iter()
            .filter(|item| item.is_open() && scope.contains(item))
            .map(|item| item.id)
            .collect();
        check_sort(&open, ordered, aside)?;
        // `updated_at` stays: the Task Coordinator sorts after every batch,
        // so touching it here would keep every item from going stale.
        for (rank, todo_id) in ordered.iter().chain(aside).enumerate() {
            let item = self.item_mut(*todo_id)?;
            item.rank = Some(rank as u32);
            item.aside = aside.contains(todo_id);
        }
        self.persist(cx);
        cx.notify();
        Ok(())
    }

    /// Only the user's item menu calls this, so it counts as touching the
    /// item: an old item moved back from Off task lands in its group, not
    /// straight under Stale.
    pub(crate) fn set_aside(
        &mut self,
        todo_id: u64,
        aside: bool,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let item = self.item_mut(todo_id)?;
        anyhow::ensure!(item.is_open(), "To do item #{todo_id} is already done");
        item.aside = aside;
        item.updated_at = Utc::now();
        self.persist(cx);
        cx.notify();
        Ok(())
    }

    /// Brings a stale item back into its group for another `STALE_AFTER`.
    pub(crate) fn keep(&mut self, todo_id: u64, cx: &mut Context<Self>) -> anyhow::Result<()> {
        let item = self.item_mut(todo_id)?;
        anyhow::ensure!(item.is_open(), "To do item #{todo_id} is already done");
        item.updated_at = Utc::now();
        self.persist(cx);
        cx.notify();
        Ok(())
    }

    /// Adds a session to the item. Anyone may do this (see `may_write`).
    pub(crate) fn assign(
        &mut self,
        todo_id: u64,
        assignee: Assignee,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let item = self.item_mut(todo_id)?;
        anyhow::ensure!(item.is_open(), "To do item #{todo_id} is already done");
        if item.is_assigned_to(&assignee.asker) {
            return Ok(());
        }
        item.assigned.push(assignee);
        if item.state == TodoState::Open {
            item.state = TodoState::Assigned;
        }
        item.updated_at = Utc::now();
        self.persist(cx);
        cx.notify();
        Ok(())
    }

    /// A session picks the item up for itself: assigned, and requested as if
    /// it had created the item. A request the user already made (with its
    /// condition) stays as it is.
    pub(crate) fn take(
        &mut self,
        todo_id: u64,
        assignee: Assignee,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let asker = assignee.asker.clone();
        self.assign(todo_id, assignee, cx)?;
        let item = self.item_mut(todo_id)?;
        if item.state != TodoState::Requested {
            item.state = TodoState::Requested;
            if item.request.is_none() {
                item.request = Some(TodoRequest {
                    note: None,
                    at: Utc::now(),
                    by: TodoCreator::Session { asker },
                });
            }
            item.updated_at = Utc::now();
            self.persist(cx);
            cx.notify();
        }
        Ok(())
    }

    /// Records the arena the user chose when starting a session for an item
    /// that had none, so the next session defaults to it.
    pub(crate) fn set_arena(
        &mut self,
        todo_id: u64,
        arena_path: PathBuf,
        arena_name: String,
        cx: &mut Context<Self>,
    ) {
        let Ok(item) = self.item_mut(todo_id) else {
            return;
        };
        if item.arena_path.as_ref() == Some(&arena_path) {
            return;
        }
        item.arena_path = Some(arena_path);
        item.arena_name = arena_name;
        item.updated_at = Utc::now();
        self.persist(cx);
        cx.notify();
    }

    pub(crate) fn unassign(
        &mut self,
        todo_id: u64,
        asker: &InboxAsker,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let item = self.item_mut(todo_id)?;
        anyhow::ensure!(item.is_open(), "To do item #{todo_id} is already done");
        let before = item.assigned.len();
        item.assigned.retain(|assignee| &assignee.asker != asker);
        if item.assigned.len() == before {
            anyhow::bail!("that session is not assigned to To do item #{todo_id}");
        }
        let unassigned = item.assigned.is_empty();
        if unassigned {
            // A request with nobody to carry it out waits for a new assignee.
            item.state = TodoState::Open;
        }
        item.updated_at = Utc::now();
        self.release(todo_id, asker);
        if unassigned {
            self.interrupted.remove(&todo_id);
        }
        self.persist(cx);
        cx.notify();
        Ok(())
    }

    /// Takes the request back without telling the agent: the item returns to
    /// Assigned, and Go sends it again.
    pub(crate) fn withdraw(&mut self, todo_id: u64, cx: &mut Context<Self>) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.item(todo_id).is_some_and(|item| self.queued(item)),
            "#{todo_id} is still queued in Codex"
        );
        let item = self.item_mut(todo_id)?;
        anyhow::ensure!(
            item.kind == InboxTodoKind::Proposal && item.state == TodoState::Requested,
            "To do item #{todo_id} is not a requested proposal"
        );
        item.state = if item.assigned.is_empty() {
            TodoState::Open
        } else {
            TodoState::Assigned
        };
        item.request = None;
        item.updated_at = Utc::now();
        self.holders.remove(&todo_id);
        self.interrupted.remove(&todo_id);
        self.persist(cx);
        cx.notify();
        Ok(())
    }

    pub(crate) fn holders(&self, todo_id: u64) -> &[InboxAsker] {
        self.holders.get(&todo_id).map(Vec::as_slice).unwrap_or_default()
    }

    pub(crate) fn queued(&self, item: &TodoItem) -> bool {
        item.assigned.iter().any(|assignee| {
            matches!(&assignee.asker, InboxAsker::Codex { thread_id }
                if self.codex_queues.get(thread_id).is_some_and(|ids| ids.contains(&item.id)))
        })
    }

    pub(crate) fn sync_codex(
        &mut self,
        thread_id: Uuid,
        activity: &crate::codex_native::TodoActivity,
        cx: &mut Context<Self>,
    ) {
        let asker = InboxAsker::Codex { thread_id };
        let mut changed = false;
        for id in self.held_by(&asker) {
            if !activity.working.contains(&id) {
                self.release(id, &asker);
                changed = true;
            }
        }
        for &id in &activity.working {
            if !self.holders(id).contains(&asker)
                && self.item(id).is_some_and(|item| item.is_open() && item.is_assigned_to(&asker))
            {
                self.holders.entry(id).or_default().push(asker.clone());
                self.interrupted.remove(&id);
                changed = true;
            }
        }
        if activity.queued.is_empty() {
            changed |= self.codex_queues.remove(&thread_id).is_some();
        } else if self.codex_queues.get(&thread_id) != Some(&activity.queued) {
            self.codex_queues.insert(thread_id, activity.queued.clone());
            changed = true;
        }
        if changed {
            cx.notify();
        }
    }

    pub(crate) fn status(
        &self,
        item: &TodoItem,
        busy: impl Fn(&InboxAsker) -> bool,
    ) -> Option<ItemStatus> {
        let working = self.holders(item.id).iter().any(busy);
        if !working && item.kind == InboxTodoKind::Proposal && item.is_open() && self.queued(item) {
            return Some(ItemStatus::Queued);
        }
        item_status(item, working, self.is_interrupted(item.id))
    }

    pub(crate) fn working_for(&self, task: Uuid, asker: &InboxAsker) -> Vec<u64> {
        self.items.iter()
            .filter(|item| item.task_id == Some(task) && item.is_open())
            .filter(|item| self.status(item, |holder| holder == asker) == Some(ItemStatus::Working))
            .map(|item| item.id)
            .collect()
    }

    pub(crate) fn is_interrupted(&self, todo_id: u64) -> bool {
        self.interrupted.contains(&todo_id)
    }

    /// The session's turn was cancelled or the session ended: it lets go of
    /// what it held, and a Requested item nobody holds any longer is shown as
    /// interrupted until it is sent again, withdrawn or closed.
    pub(crate) fn session_stopped(&mut self, asker: &InboxAsker, cx: &mut Context<Self>) {
        if let InboxAsker::Codex { thread_id } = asker
            && self.codex_queues.remove(thread_id).is_some()
        {
            cx.notify();
        }
        let held = self.held_by(asker);
        if held.is_empty() {
            return;
        }
        for todo_id in held {
            if self.release(todo_id, asker)
                && self
                    .item(todo_id)
                    .is_some_and(|item| item.state == TodoState::Requested)
            {
                self.interrupted.insert(todo_id);
            }
        }
        cx.notify();
    }

    fn held_by(&self, asker: &InboxAsker) -> Vec<u64> {
        self.holders
            .iter()
            .filter(|(_, askers)| askers.contains(asker))
            .map(|(todo_id, _)| *todo_id)
            .collect()
    }

    /// Whether `asker` was the item's last holder.
    fn release(&mut self, todo_id: u64, asker: &InboxAsker) -> bool {
        let Some(askers) = self.holders.get_mut(&todo_id) else {
            return false;
        };
        askers.retain(|held| held != asker);
        let released = askers.is_empty();
        if released {
            self.holders.remove(&todo_id);
        }
        released
    }

    /// Closes the item. A session must be assigned to it; the user may close
    /// anything. `request` stays as it was, so a Done item records whether it
    /// was ever requested.
    pub(crate) fn done(
        &mut self,
        todo_id: u64,
        by: TodoCreator,
        outcome: TodoOutcome,
        note: Option<&str>,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let note = validate_todo_text("note", note)?;
        let item = self.item_mut(todo_id)?;
        anyhow::ensure!(item.is_open(), "To do item #{todo_id} is already done");
        anyhow::ensure!(
            item.kind != InboxTodoKind::UserTask || by == TodoCreator::Human,
            "To do item #{todo_id} is a You do item: only the user closes it, from Task Overview"
        );
        anyhow::ensure!(
            item.may_write(&by),
            "only an assigned session can close To do item #{todo_id}; run `agentium todo take {todo_id}` first"
        );
        let now = Utc::now();
        item.state = TodoState::Done;
        item.resolution = Some(TodoResolution {
            outcome,
            note,
            at: now,
            by,
        });
        item.updated_at = now;
        self.choices.remove(&todo_id);
        self.holders.remove(&todo_id);
        self.interrupted.remove(&todo_id);
        self.persist(cx);
        cx.notify();
        Ok(())
    }

    pub(crate) fn update(
        &mut self,
        todo_id: u64,
        by: &TodoCreator,
        title: Option<&str>,
        detail: Option<&str>,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let title = title.map(validate_todo_title).transpose()?;
        let detail = detail
            .map(|detail| validate_todo_text("detail", Some(detail)))
            .transpose()?;
        let item = self.item_mut(todo_id)?;
        anyhow::ensure!(item.is_open(), "To do item #{todo_id} is already done");
        anyhow::ensure!(
            item.kind != InboxTodoKind::UserTask || *by == TodoCreator::Human,
            "To do item #{todo_id} is a You do item: only the user edits it"
        );
        anyhow::ensure!(
            item.may_write(by),
            "only an assigned session can edit To do item #{todo_id}; run `agentium todo take {todo_id}` first"
        );
        if let Some(title) = title {
            item.title = title;
        }
        if let Some(detail) = detail {
            item.detail = detail;
        }
        item.updated_at = Utc::now();
        self.persist(cx);
        cx.notify();
        Ok(())
    }

    /// `None` clears the choice. A choice the item's kind does not allow is
    /// ignored.
    pub(crate) fn set_choice(
        &mut self,
        todo_id: u64,
        choice: Option<TodoChoice>,
        cx: &mut Context<Self>,
    ) {
        let Some(item) = self.item(todo_id) else {
            return;
        };
        match choice {
            Some(choice) if choice.allowed_for(item.kind) => {
                if choice != TodoChoice::Go {
                    self.delivered.remove(&todo_id);
                }
                self.choices.insert(todo_id, choice);
            }
            Some(_) => return,
            None => {
                self.choices.remove(&todo_id);
                self.delivered.remove(&todo_id);
            }
        }
        cx.notify();
    }

    pub(crate) fn clear_choices(&mut self, todo_ids: &[u64], cx: &mut Context<Self>) {
        let before = self.choices.len();
        self.choices.retain(|todo_id, _| !todo_ids.contains(todo_id));
        self.delivered.retain(|todo_id, _| !todo_ids.contains(todo_id));
        if self.choices.len() != before {
            cx.notify();
        }
    }

    /// Applies the user's choices for `todo_ids`: Done and Skip close the
    /// item; Go sends one message per assigned session (an item with several
    /// assignees is named in each) and marks the item Requested once every
    /// one of its sessions received it. A Go item one of whose sessions
    /// cannot be reached stays as it was, so the user can retry; the others
    /// still go through.
    pub(crate) fn send(
        &mut self,
        todo_ids: &[u64],
        notes: &HashMap<u64, String>,
        pending_questions: &[PendingQuestion],
        mut deliver: impl FnMut(&InboxAsker, &str, &mut App) -> anyhow::Result<()>,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<SendReport> {
        let chosen: Vec<(u64, TodoChoice)> = todo_ids
            .iter()
            .filter_map(|todo_id| self.choices.get(todo_id).map(|choice| (*todo_id, *choice)))
            .collect();
        anyhow::ensure!(!chosen.is_empty(), "choose Done, Go or Skip for at least one item");
        let mut report = SendReport::default();
        let mut errors = Vec::new();
        // Notes are checked before anything is sent or closed, so one bad
        // note never leaves a message delivered and its item unchanged.
        let mut valid_notes: HashMap<u64, Option<String>> = HashMap::new();
        let chosen: Vec<(u64, TodoChoice)> = chosen
            .into_iter()
            .filter(|(todo_id, choice)| {
                match validate_todo_text("note", notes.get(todo_id).map(String::as_str)) {
                    Ok(note) => {
                        let retry = *choice == TodoChoice::Go && self.delivered.get(todo_id)
                            .is_some_and(|(sent, _)| *sent == note);
                        if !retry && self.item(*todo_id).is_some_and(|item| self.queued(item)) {
                            errors.push(format!("#{todo_id} is already queued in Codex"));
                            return false;
                        }
                        valid_notes.insert(*todo_id, note);
                        true
                    }
                    Err(error) => {
                        errors.push(format!("#{todo_id}: {error:#}"));
                        false
                    }
                }
            })
            .collect();
        let note_for = |todo_id: u64| valid_notes.get(&todo_id).cloned().flatten();
        let mut go_by_asker: Vec<(InboxAsker, Vec<u64>)> = Vec::new();
        for (todo_id, choice) in &chosen {
            match choice {
                TodoChoice::Done | TodoChoice::Skip => {
                    let outcome = if *choice == TodoChoice::Done {
                        TodoOutcome::Completed
                    } else {
                        TodoOutcome::Skipped
                    };
                    let note = note_for(*todo_id);
                    match self.done(*todo_id, TodoCreator::Human, outcome, note.as_deref(), cx) {
                        Ok(()) => report.closed += 1,
                        Err(error) => errors.push(format!("#{todo_id}: {error:#}")),
                    }
                }
                TodoChoice::Go => {
                    let Some(item) = self.item(*todo_id) else {
                        errors.push(format!("#{todo_id}: no such item"));
                        continue;
                    };
                    if item.assigned.is_empty() {
                        errors.push(format!(
                            "#{todo_id}: assign a session before sending Go"
                        ));
                        continue;
                    }
                    let askers: Vec<InboxAsker> =
                        item.assigned.iter().map(|assignee| assignee.asker.clone()).collect();
                    // Receipts hold only for the note they were sent with: an
                    // edited condition must reach every session again.
                    let note = note_for(*todo_id);
                    let already = match self.delivered.get(todo_id) {
                        Some((sent_note, askers)) if *sent_note == note => askers.clone(),
                        _ => {
                            self.delivered.remove(todo_id);
                            Vec::new()
                        }
                    };
                    for asker in askers {
                        // A retry after a partial failure skips the sessions
                        // that already have the request.
                        if already.contains(&asker) {
                            continue;
                        }
                        match go_by_asker.iter_mut().find(|(candidate, _)| *candidate == asker) {
                            Some((_, ids)) => ids.push(*todo_id),
                            None => go_by_asker.push((asker, vec![*todo_id])),
                        }
                    }
                }
            }
        }
        for (asker, ids) in &go_by_asker {
            let items: Vec<&TodoItem> = ids
                .iter()
                .filter_map(|todo_id| self.item(*todo_id))
                .collect();
            let asks: Vec<Vec<OpenAsk>> = items
                .iter()
                .map(|item| open_asks(item, &self.items, pending_questions))
                .collect();
            let entries: Vec<(&TodoItem, Option<&str>, &[OpenAsk])> = items
                .iter()
                .zip(&asks)
                .map(|(item, asks)| {
                    (
                        *item,
                        valid_notes.get(&item.id).and_then(|note| note.as_deref()),
                        asks.as_slice(),
                    )
                })
                .collect();
            let body = with_from_line("Task Overview", &todo_request_message(&entries));
            match deliver(asker, &body, cx) {
                Ok(()) => {
                    // Codex can still be busy with an earlier turn. Only its
                    // actual userMessage event transfers ownership of the work.
                    if matches!(asker, InboxAsker::ClaudeSession { .. }) {
                        for todo_id in self.held_by(asker) {
                            self.release(todo_id, asker);
                        }
                        for todo_id in ids {
                            self.holders.entry(*todo_id).or_default().push(asker.clone());
                            self.interrupted.remove(todo_id);
                        }
                    }
                    for todo_id in ids {
                        let note = note_for(*todo_id);
                        self.delivered
                            .entry(*todo_id)
                            .or_insert_with(|| (note, Vec::new()))
                            .1
                            .push(asker.clone());
                    }
                }
                Err(error) => {
                    errors.push(format!(
                        "{}: {error:#}",
                        ids.iter().map(|id| format!("#{id}")).collect::<Vec<_>>().join(", ")
                    ));
                }
            }
        }
        let go_ids: Vec<u64> = chosen
            .iter()
            .filter(|(_, choice)| *choice == TodoChoice::Go)
            .map(|(todo_id, _)| *todo_id)
            .collect();
        let now = Utc::now();
        for todo_id in go_ids {
            let Some(item) = self.item(todo_id) else {
                continue;
            };
            // Requested once every current assignee holds this item's
            // request; failures of other items in the same message do not
            // hold it back.
            let received: &[InboxAsker] = self
                .delivered
                .get(&todo_id)
                .map(|(_, askers)| askers.as_slice())
                .unwrap_or_default();
            let unreached = item.assigned.is_empty()
                || item
                    .assigned
                    .iter()
                    .any(|assignee| !received.contains(&assignee.asker));
            if unreached {
                continue;
            }
            let note = note_for(todo_id);
            if let Ok(item) = self.item_mut(todo_id) {
                item.state = TodoState::Requested;
                item.request = Some(TodoRequest {
                    note,
                    at: now,
                    by: TodoCreator::Human,
                });
                item.updated_at = now;
            }
            self.choices.remove(&todo_id);
            self.delivered.remove(&todo_id);
            report.requested += 1;
        }
        if report.closed + report.requested > 0 {
            self.persist(cx);
            cx.notify();
        }
        if errors.is_empty() {
            Ok(report)
        } else {
            Err(anyhow::anyhow!(errors.join("\n")))
        }
    }

    pub(crate) fn persist(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.path.clone() else {
            return;
        };
        let snapshot = serde_json::to_vec_pretty(&TodoFile {
            version: TODO_FILE_VERSION,
            items: self.items.clone(),
        })
        .map_err(anyhow::Error::from);
        self.writer.write(path, snapshot, cx);
    }

    pub(crate) fn writer(&self) -> &crate::SerialWriter {
        &self.writer
    }
}

pub(crate) enum InboxTodoViewEvent {
    Send {
        todo_ids: Vec<u64>,
        notes: HashMap<u64, String>,
    },
    /// Right-click on an item: the app shows its menu.
    ItemMenu {
        todo_id: u64,
        aside: bool,
        stale: bool,
        position: Point<Pixels>,
    },
    /// The user wants to pick a session for the item; the app shows the menu.
    Assign {
        todo_id: u64,
        position: Point<Pixels>,
    },
    /// Open the assignee's tab, or bring it back when it is closed.
    OpenAssignee {
        todo_id: u64,
        asker: InboxAsker,
    },
    Unassign {
        todo_id: u64,
        asker: InboxAsker,
    },
    /// Open the assignee's activity popover (permission, completion, failure).
    OpenActivity {
        asker: InboxAsker,
        position: Point<Pixels>,
    },
    /// Stop waiting for every session started from Assign… for the item.
    CancelPendingSession {
        todo_id: u64,
    },
    /// Hide the failure of a session start; other attempts keep waiting.
    DismissSessionError {
        todo_id: u64,
    },
}

/// What the overview knows about one assignee that the view cannot find out
/// itself: whether its tab is open and what state the agent is in.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct AssigneeRow {
    pub(crate) asker: InboxAsker,
    pub(crate) label: String,
    pub(crate) icon: Option<IconName>,
    /// `None` while the tab is closed.
    pub(crate) state_color: Option<Hsla>,
    pub(crate) state_label: &'static str,
    pub(crate) restoring: bool,
    pub(crate) error: Option<String>,
    /// The card's status button, kept on the row: "Running", "Awaiting
    /// answer", … Click opens the agent's activity.
    pub(crate) status: &'static str,
    /// In a turn: running, or waiting for permission.
    pub(crate) busy: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum ItemStatus {
    Assigned,
    Requested,
    Queued,
    Working,
    Interrupted,
}

impl ItemStatus {
    pub(crate) fn label(self) -> &'static str {
        match self {
            ItemStatus::Assigned => "Assigned",
            ItemStatus::Requested => "Requested",
            ItemStatus::Queued => "Queued",
            ItemStatus::Working => "Working",
            ItemStatus::Interrupted => "Interrupted",
        }
    }
}

/// What an open item's header says about it. A user task shows nothing: no
/// agent works on it, so its request and its asker's state tell the user
/// nothing about it.
fn item_status(item: &TodoItem, working: bool, interrupted: bool) -> Option<ItemStatus> {
    if item.kind == InboxTodoKind::UserTask {
        return None;
    }
    match item.state {
        TodoState::Open | TodoState::Done => None,
        TodoState::Assigned => Some(ItemStatus::Assigned),
        TodoState::Requested if working => Some(ItemStatus::Working),
        TodoState::Requested if interrupted => Some(ItemStatus::Interrupted),
        TodoState::Requested => Some(ItemStatus::Requested),
    }
}

/// Agent tabs started for the item from Assign… wait for a
/// session, and the last failure, each shown while present.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct PendingSession {
    pub(crate) waiting: Option<String>,
    pub(crate) error: Option<String>,
}

const DETAIL_FOLD_LINES: f32 = 3.;

/// Which text of an item a [`Markdown`] in [`InboxTodoView::texts`] holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum ItemText {
    Title,
    Detail,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum TodoGroup {
    Pick,
    Unlinked,
    YouDo,
    Queued,
    Working,
    Upcoming,
    CompletedSteps,
    ArchivedPlans,
    Stale,
    OffTask,
}

impl TodoGroup {
    fn heading(self) -> (Option<&'static str>, &'static str, String) {
        match self {
            Self::Pick => (None, "Pick", "Go to have the agent do it, Skip to drop it".into()),
            Self::Unlinked => (None, "Other proposals", "No Plan link".into()),
            Self::YouDo => (None, "You do", "Done when finished".into()),
            Self::Queued => (None, "Queued", "Waiting for Codex to start".into()),
            Self::Working => (Some("todo-working-toggle"), "Working", "With an agent".into()),
            Self::Upcoming => (Some("todo-upcoming-toggle"), "Upcoming", "Later Plan steps".into()),
            Self::CompletedSteps => (Some("todo-completed-toggle"), "Completed steps", "Open proposals".into()),
            Self::ArchivedPlans => (Some("todo-archived-toggle"), "Archived plans", "Open proposals".into()),
            Self::Stale => (
                Some("todo-stale-toggle"),
                "Stale",
                format!("No update for {} days", STALE_AFTER.num_days()),
            ),
            Self::OffTask => (Some("todo-aside-toggle"), "Off task", "Not needed to finish this task".into()),
        }
    }
}

struct TodoRow<'a> {
    item: &'a TodoItem,
    status: Option<ItemStatus>,
    choice: Option<TodoChoice>,
}

/// The To do list of one task (or task-less arena) in Task Overview.
pub(crate) struct InboxTodoView {
    plan_links: crate::task_overview::PlanLinks,
    todos: Entity<InboxTodos>,
    scope: TodoScope,
    assignees: HashMap<u64, Vec<AssigneeRow>>,
    pending_sessions: HashMap<u64, PendingSession>,
    open_asks: HashMap<u64, Vec<OpenAsk>>,
    /// Shown items' titles and details, kept across renders because the
    /// user's text selection lives in the entity.
    texts: HashMap<(u64, ItemText), Entity<Markdown>>,
    /// Details taller than [`DETAIL_FOLD_LINES`] lines at the last layout;
    /// measured rather than counted, since wrapping depends on the column width.
    overflowing_details: HashSet<u64>,
    expanded_details: HashSet<u64>,
    note_editors: HashMap<u64, Entity<Editor>>,
    error: Option<String>,
    last_report: Option<SendReport>,
    show_done: bool,
    expanded_groups: HashSet<TodoGroup>,
    expanded_cards: HashSet<u64>,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl InboxTodoView {
    pub(crate) fn new(
        todos: Entity<InboxTodos>,
        scope: TodoScope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let subscription = cx.observe_in(&todos, window, |this, _, window, cx| {
            this.reconcile(window, cx);
        });
        let mut this = Self {
            todos,
            scope,
            plan_links: Default::default(),
            assignees: HashMap::new(),
            pending_sessions: HashMap::new(),
            open_asks: HashMap::new(),
            texts: HashMap::new(),
            overflowing_details: HashSet::new(),
            expanded_details: HashSet::new(),
            note_editors: HashMap::new(),
            error: None,
            last_report: None,
            show_done: false,
            expanded_groups: HashSet::new(),
            expanded_cards: HashSet::new(),
            focus_handle: cx.focus_handle(),
            _subscriptions: vec![subscription],
        };
        this.reconcile(window, cx);
        this
    }

    fn status(&self, item: &TodoItem, cx: &App) -> Option<ItemStatus> {
        self.todos.read(cx).status(item, |asker| {
            self.assignees.get(&item.id).is_some_and(|rows| {
                rows.iter().any(|row| row.busy && &row.asker == asker)
            })
        })
    }

    fn group(&self, item: &TodoItem, status: Option<ItemStatus>, now: DateTime<Utc>) -> TodoGroup {
        if item.aside {
            return TodoGroup::OffTask;
        }
        if status == Some(ItemStatus::Queued) {
            return TodoGroup::Queued;
        }
        if item.is_stale(now) {
            return TodoGroup::Stale;
        }
        if item.kind == InboxTodoKind::UserTask {
            return TodoGroup::YouDo;
        }
        if status == Some(ItemStatus::Working) {
            return TodoGroup::Working;
        }
        let positions = &self.plan_links.positions;
        match positions.by_item.get(&item.id) {
            Some(PlanPosition::Current) => TodoGroup::Pick,
            Some(PlanPosition::Upcoming) => TodoGroup::Upcoming,
            Some(PlanPosition::Completed) => TodoGroup::CompletedSteps,
            Some(PlanPosition::Archived) => TodoGroup::ArchivedPlans,
            None if positions.has_active_plan => TodoGroup::Unlinked,
            None => TodoGroup::Pick,
        }
    }

    fn compact_by_default(&self, id: u64, group: TodoGroup, status: Option<ItemStatus>) -> bool {
        match group {
            TodoGroup::Unlinked | TodoGroup::Queued => true,
            TodoGroup::OffTask => {
                status != Some(ItemStatus::Working)
                    && self.plan_links.positions.by_item.get(&id) != Some(&PlanPosition::Current)
            }
            _ => false,
        }
    }

    pub(crate) fn reveal(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(item) = self.todos.read(cx).item(id) {
            if item.is_open() {
                let status = self.status(item, cx);
                let group = self.group(item, status, Utc::now());
                self.expanded_groups.insert(group);
                if self.compact_by_default(id, group, status) {
                    self.expanded_cards.insert(id);
                }
            } else {
                self.show_done = true;
            }
            self.sync_texts(cx);
            cx.notify();
        }
    }

    /// Re-points the view at another task. Note editors are kept: choices
    /// live in the store across scopes, so their drafts must too.
    pub(crate) fn set_scope(&mut self, scope: TodoScope, window: &mut Window, cx: &mut Context<Self>) {
        if self.scope != scope {
            self.scope = scope;
            self.expanded_groups.clear();
            self.expanded_cards.clear();
            self.error = None;
            self.last_report = None;
            self.reconcile(window, cx);
        }
    }

    /// Called by the overview on every render; notifies only on a change so
    /// the render loop settles.
    pub(crate) fn set_assignees(
        &mut self,
        assignees: HashMap<u64, Vec<AssigneeRow>>,
        pending_sessions: HashMap<u64, PendingSession>,
        cx: &mut Context<Self>,
    ) {
        if self.assignees != assignees || self.pending_sessions != pending_sessions {
            self.assignees = assignees;
            self.pending_sessions = pending_sessions;
            cx.notify();
        }
    }

    pub(crate) fn set_overview_links(
        &mut self,
        plans: &mut crate::task_overview::OverviewPlans,
        pending_questions: &[PendingQuestion],
        cx: &mut Context<Self>,
    ) -> HashSet<u64> {
        let items = self.todos.read(cx).items();
        let mut requests = HashMap::new();
        let mut question_ids = HashSet::new();
        for item in items.iter().filter(|item| item.is_open() && self.scope.contains(item)) {
            let asks = open_asks(item, items, pending_questions);
            if asks.is_empty() {
                continue;
            }
            for ask in &asks {
                plans.item_anchor(ask.id());
                if let OpenAsk::Question { id, .. } = ask {
                    question_ids.insert(*id);
                }
            }
            requests.insert(item.id, asks);
        }
        let positions_changed = self.plan_links.positions != plans.links.positions;
        self.plan_links = plans.links.clone();
        if positions_changed || self.open_asks != requests {
            self.open_asks = requests;
            cx.notify();
        }
        question_ids
    }

    pub(crate) fn set_error(&mut self, error: Option<String>, cx: &mut Context<Self>) {
        self.error = error;
        cx.notify();
    }

    pub(crate) fn set_report(&mut self, report: SendReport, cx: &mut Context<Self>) {
        self.last_report = Some(report);
        cx.notify();
    }

    /// Open items in scope, in the order of [`todo_display_key`].
    pub(crate) fn open_items(&self, now: DateTime<Utc>, cx: &App) -> Vec<TodoItem> {
        let mut items: Vec<TodoItem> = self
            .todos
            .read(cx)
            .items()
            .iter()
            .filter(|item| item.is_open() && self.scope.contains(item))
            .cloned()
            .collect();
        items.sort_by_key(|item| todo_display_key(item, now));
        items
    }

    fn done_items(&self, cx: &App) -> Vec<TodoItem> {
        let mut items: Vec<TodoItem> = self
            .todos
            .read(cx)
            .items()
            .iter()
            .filter(|item| !item.is_open() && self.scope.contains(item))
            .cloned()
            .collect();
        items.sort_by_key(|item| std::cmp::Reverse(item.updated_at));
        items
    }

    /// Keeps one note editor per chosen item. Editors of chosen items outside
    /// the current scope are kept too: the choice is still in the store, and
    /// the draft must be there when the user comes back.
    fn reconcile(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (chosen_anywhere, chosen_here): (Vec<u64>, Vec<u64>) = {
            let todos = self.todos.read(cx);
            let chosen_anywhere: Vec<u64> = todos
                .items()
                .iter()
                .filter(|item| item.is_open() && todos.choice(item.id).is_some())
                .map(|item| item.id)
                .collect();
            let chosen_here = todos
                .items()
                .iter()
                .filter(|item| item.is_open() && self.scope.contains(item))
                .filter(|item| todos.choice(item.id).is_some())
                .map(|item| item.id)
                .collect();
            (chosen_anywhere, chosen_here)
        };
        self.note_editors
            .retain(|todo_id, _| chosen_anywhere.contains(todo_id));
        for todo_id in chosen_here {
            if self.note_editors.contains_key(&todo_id) {
                continue;
            }
            let editor = cx.new(|cx| {
                let mut editor = Editor::auto_height(1, 4, window, cx);
                editor.set_placeholder_text("Condition or note (optional)", window, cx);
                editor
            });
            self._subscriptions
                .push(cx.subscribe(&editor, |_, _, event: &EditorEvent, cx| {
                    if matches!(event, EditorEvent::BufferEdited) {
                        cx.notify();
                    }
                }));
            self.note_editors.insert(todo_id, editor);
        }
        self.sync_texts(cx);
        cx.notify();
    }

    /// Keeps one [`Markdown`] per shown title and detail. Done items get
    /// theirs only while the Done list is unfolded.
    fn sync_texts(&mut self, cx: &mut Context<Self>) {
        let mut wanted: HashMap<(u64, ItemText), SharedString> = HashMap::new();
        let mut add = |item: &TodoItem, title: String| {
            wanted.insert((item.id, ItemText::Title), title.into());
            if let Some(detail) = &item.detail {
                wanted.insert((item.id, ItemText::Detail), detail.clone().into());
            }
        };
        for item in self.open_items(Utc::now(), cx) {
            add(&item, item.title.clone());
        }
        if self.show_done {
            for item in self.done_items(cx) {
                add(&item, done_title(&item));
            }
        }
        self.texts.retain(|key, _| wanted.contains_key(key));
        self.expanded_cards.retain(|id| wanted.contains_key(&(*id, ItemText::Title)));
        let shows_detail = |todo_id: &u64| wanted.contains_key(&(*todo_id, ItemText::Detail));
        self.overflowing_details.retain(shows_detail);
        self.expanded_details.retain(shows_detail);
        for (key, source) in wanted {
            match self.texts.get(&key) {
                Some(markdown) => markdown.update(cx, |markdown, cx| markdown.reset(source, cx)),
                None => {
                    let markdown = cx.new(|cx| Markdown::new_text(source, cx));
                    self.texts.insert(key, markdown);
                }
            }
        }
    }

    fn render_text(&self, todo_id: u64, part: ItemText, style: &MarkdownStyle) -> Option<AnyElement> {
        let markdown = self.texts.get(&(todo_id, part))?;
        Some(
            div()
                .min_w_0()
                .debug_selector(|| format!("todo-text-{todo_id}-{part:?}"))
                .child(MarkdownElement::new(markdown.clone(), style.clone()))
                .into_any_element(),
        )
    }

    /// A detail past [`DETAIL_FOLD_LINES`] lines starts folded to them, with a
    /// chevron at its top right to unfold it.
    fn render_detail(
        &self,
        todo_id: u64,
        style: &MarkdownStyle,
        fold_height: Pixels,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let text = self.render_text(todo_id, ItemText::Detail, style)?;
        let overflows = self.overflowing_details.contains(&todo_id);
        let expanded = self.expanded_details.contains(&todo_id);
        Some(
            h_flex()
                .min_w_0()
                .items_start()
                .gap_1()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .debug_selector(|| format!("todo-detail-{todo_id}"))
                        .when(!expanded, |text| text.max_h(fold_height).overflow_hidden())
                        .on_children_prepainted(cx.processor(
                            move |this, children: Vec<Bounds<Pixels>>, window, cx| {
                                let overflows = children
                                    .first()
                                    .is_some_and(|text| text.size.height > fold_height + px(1.));
                                let changed = if overflows {
                                    this.overflowing_details.insert(todo_id)
                                } else {
                                    this.overflowing_details.remove(&todo_id)
                                };
                                if changed {
                                    cx.defer_in(window, |_, _, cx| cx.notify());
                                }
                            },
                        ))
                        .child(text),
                )
                // The slot keeps its width without the chevron: showing the
                // chevron must not rewrap the text and flip the measurement.
                .child(
                    div()
                        .w_6()
                        .flex_none()
                        .debug_selector(|| format!("todo-detail-fold-{todo_id}"))
                        .when(overflows, |slot| {
                            slot.child(
                                Disclosure::new(
                                    SharedString::from(format!("todo-detail-fold-{todo_id}")),
                                    expanded,
                                )
                                .on_click(cx.listener(
                                    move |this, _: &ClickEvent, _, cx| {
                                        if !this.expanded_details.remove(&todo_id) {
                                            this.expanded_details.insert(todo_id);
                                        }
                                        cx.notify();
                                    },
                                )),
                            )
                        }),
                )
                .into_any_element(),
        )
    }

    fn notes(&self, cx: &App) -> HashMap<u64, String> {
        self.note_editors
            .iter()
            .map(|(todo_id, editor)| (*todo_id, editor.read(cx).text(cx)))
            .collect()
    }

    fn toggle(&mut self, todo_id: u64, choice: TodoChoice, cx: &mut Context<Self>) {
        let current = self.todos.read(cx).choice(todo_id);
        let next = (current != Some(choice)).then_some(choice);
        self.todos
            .update(cx, |todos, cx| todos.set_choice(todo_id, next, cx));
    }

    fn chosen_ids(&self, cx: &App) -> Vec<u64> {
        let todos = self.todos.read(cx);
        self.open_items(Utc::now(), cx)
            .iter()
            .filter(|item| todos.choice(item.id).is_some())
            .map(|item| item.id)
            .collect()
    }

    /// The button is disabled when this does not hold; the keyboard shortcut
    /// says why instead.
    fn send_problem(&self, cx: &App) -> Option<String> {
        let todos = self.todos.read(cx);
        let chosen = self.chosen_ids(cx);
        if chosen.is_empty() {
            return Some("Choose Done, Go or Skip for at least one item.".to_string());
        }
        for todo_id in chosen {
            if todos.choice(todo_id) == Some(TodoChoice::Go)
                && todos.item(todo_id).is_some_and(|item| item.assigned.is_empty())
            {
                return Some(format!("#{todo_id} needs a session before Go: use Assign."));
            }
        }
        None
    }

    fn send_answers(&mut self, _: &SendAnswers, _window: &mut Window, cx: &mut Context<Self>) {
        match self.send_problem(cx) {
            Some(problem) => self.set_error(Some(problem), cx),
            None => self.send(cx),
        }
    }

    fn send(&mut self, cx: &mut Context<Self>) {
        self.error = None;
        self.last_report = None;
        cx.emit(InboxTodoViewEvent::Send {
            todo_ids: self.chosen_ids(cx),
            notes: self.notes(cx),
        });
        cx.notify();
    }

    fn render_assignees(&self, item: &TodoItem, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors().clone();
        let todo_id = item.id;
        let rows = self.assignees.get(&todo_id).cloned().unwrap_or_default();
        // A user task is never sent to an agent, so assigning one hands
        // nothing over; its assignee only names the agent that asked.
        let editable = item.kind == InboxTodoKind::Proposal;
        v_flex().min_w_0().gap_1().when(editable || !rows.is_empty(), |column| column.child(
        if editable { assignee_line() } else { asked_by_line(cx) }
            .when(rows.is_empty(), |row| {
                row.child(div().text_color(colors.text_muted).child("Unassigned"))
            })
            .children(rows.into_iter().enumerate().map(|(index, assignee)| {
                let asker = assignee.asker.clone();
                let unassign_asker = assignee.asker.clone();
                let activity_asker = assignee.asker.clone();
                let dot_color = assignee.state_color.unwrap_or(colors.text_muted);
                let tooltip = match (&assignee.error, assignee.restoring, assignee.state_color) {
                    (Some(error), _, _) => error.clone(),
                    (None, true, _) => "Restoring the tab…".to_string(),
                    (None, false, None) => "Tab closed · click to restore".to_string(),
                    (None, false, Some(_)) => format!("{} · click to open", assignee.state_label),
                };
                agent_chip(
                    SharedString::from(format!("todo-assignee-{todo_id}-{index}")),
                    editable.then_some(dot_color),
                    assignee.icon,
                    assignee.label,
                    assignee.state_color.is_some(),
                    tooltip,
                    cx,
                )
                    .cursor_pointer()
                    .hover(|d| d.bg(colors.element_hover))
                    .when(editable && assignee.state_color.is_some(), |row| {
                        row.child(
                            Button::new(
                                SharedString::from(format!("todo-activity-{todo_id}-{index}")),
                                assignee.status,
                            )
                            .label_size(LabelSize::Small)
                            .tooltip(ui::Tooltip::text("Show the agent's activity"))
                            .on_click(cx.listener(move |_, event: &ClickEvent, _, cx| {
                                cx.stop_propagation();
                                cx.emit(InboxTodoViewEvent::OpenActivity {
                                    asker: activity_asker.clone(),
                                    position: event.position(),
                                });
                            })),
                        )
                    })
                    .when(editable, |row| row.child(
                        ui::IconButton::new(
                            SharedString::from(format!("todo-unassign-{todo_id}-{index}")),
                            IconName::Close,
                        )
                        .icon_size(IconSize::XSmall)
                        .tooltip(ui::Tooltip::text("Unassign"))
                        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                            cx.stop_propagation();
                            cx.emit(InboxTodoViewEvent::Unassign {
                                todo_id,
                                asker: unassign_asker.clone(),
                            });
                        })),
                    ))
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        cx.emit(InboxTodoViewEvent::OpenAssignee {
                            todo_id,
                            asker: asker.clone(),
                        });
                    }))
            }))
            .when(editable, |row| row.child(
                Button::new(
                    SharedString::from(format!("todo-assign-{todo_id}")),
                    "Assign…",
                )
                .label_size(LabelSize::Small)
                .on_click(cx.listener(move |_, event: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    cx.emit(InboxTodoViewEvent::Assign {
                        todo_id,
                        position: event.position(),
                    });
                })),
            ))))
            .when_some(self.pending_sessions.get(&todo_id).cloned(), |column, pending| {
                let status_colors = cx.theme().status().clone();
                column
                    .when_some(pending.waiting, |column, waiting| {
                        column.child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .text_xs()
                                .child(div().text_color(colors.text_muted).child(waiting))
                                .child(
                                    Button::new(
                                        SharedString::from(format!("todo-pending-cancel-{todo_id}")),
                                        "Cancel",
                                    )
                                    .label_size(LabelSize::Small)
                                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                                        cx.stop_propagation();
                                        cx.emit(InboxTodoViewEvent::CancelPendingSession { todo_id });
                                    })),
                                ),
                        )
                    })
                    .when_some(pending.error, |column, error| {
                        column.child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .text_xs()
                                .child(div().text_color(status_colors.error).child(error))
                                .child(
                                    Button::new(
                                        SharedString::from(format!("todo-pending-dismiss-{todo_id}")),
                                        "Dismiss",
                                    )
                                    .label_size(LabelSize::Small)
                                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                                        cx.stop_propagation();
                                        cx.emit(InboxTodoViewEvent::DismissSessionError { todo_id });
                                    })),
                                ),
                        )
                    })
            })
    }

    fn render_item(
        &self,
        row: TodoRow<'_>,
        group: TodoGroup,
        styles: &TextStyles,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let colors = cx.theme().colors().clone();
        let todo_color = inbox_todo_color();
        let TodoRow { item, status, choice } = row;
        let stale = group == TodoGroup::Stale;
        let todo_id = item.id;
        let can_fold = self.compact_by_default(todo_id, group, status)
            && choice.is_none()
            && !self.pending_sessions.contains_key(&todo_id);
        let compact = can_fold && !self.expanded_cards.contains(&todo_id);
        let aside = item.aside;
        let choices: &[TodoChoice] = match item.kind {
            InboxTodoKind::UserTask => &[TodoChoice::Done],
            InboxTodoKind::Proposal if choice.is_none() && self.todos.read(cx).queued(item) => &[],
            InboxTodoKind::Proposal => &[TodoChoice::Go, TodoChoice::Skip],
        };
        let buttons = choices.iter().map(|option| {
            let option = *option;
            Button::new(
                SharedString::from(format!("todo-{todo_id}-{}", option.label())),
                option.label(),
            )
            .label_size(LabelSize::Small)
            .toggle_state(choice == Some(option))
            .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
                this.toggle(todo_id, option, cx);
            }))
        });
        let asks = self.open_asks.get(&todo_id);
        let status_colors = cx.theme().status().clone();
        let card = v_flex()
            .id(SharedString::from(format!("todo-card-{todo_id}")))
            .anchor_scroll(self.plan_links.anchor(todo_id))
            .flex_shrink_0()
            .min_w_0()
            .p_2()
            .gap_1()
            .rounded_md()
            .border_1()
            .border_color(if choice.is_some() {
                todo_color
            } else {
                colors.border_variant
            })
            .bg(colors.element_background)
            .when(choice == Some(TodoChoice::Skip), |d| d.opacity(0.6))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |_, event: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    cx.emit(InboxTodoViewEvent::ItemMenu {
                        todo_id,
                        aside,
                        stale,
                        position: event.position,
                    });
                }),
            )
            .child(
                h_flex()
                    .gap_2()
                    .when(can_fold, |row| {
                        row.child(
                            div()
                                .debug_selector(|| format!("todo-card-fold-{todo_id}"))
                                .child(
                                    Disclosure::new(
                                        SharedString::from(format!("todo-card-disclosure-{todo_id}")),
                                        !compact,
                                    )
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if !this.expanded_cards.remove(&todo_id) {
                                            this.expanded_cards.insert(todo_id);
                                        }
                                        cx.notify();
                                    })),
                                ),
                        )
                    })
                    .children(self.plan_links.buttons(todo_id))
                    .child(
                        div()
                            .text_xs()
                            .text_color(if status == Some(ItemStatus::Working) {
                                colors.text_accent
                            } else {
                                colors.text_muted
                            })
                            .child(format!("#{todo_id}")),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .map(|title| {
                                if compact {
                                    title
                                        .debug_selector(|| format!("todo-compact-{todo_id}"))
                                        .truncate()
                                        .line_clamp(1)
                                        .child(item.title.clone())
                                } else {
                                    title.children(self.render_text(todo_id, ItemText::Title, &styles.open_title))
                                }
                            }),
                    )
                    .when_some(status, |row, status| {
                        let color = match status {
                            ItemStatus::Working => colors.text_accent,
                            ItemStatus::Queued | ItemStatus::Interrupted => status_colors.warning,
                            ItemStatus::Assigned | ItemStatus::Requested => colors.text_muted,
                        };
                        row.child(div().text_xs().text_color(color).child(status.label()))
                    })
                    .children(buttons),
            );
        if compact {
            return card;
        }
        card.children(self.render_detail(todo_id, &styles.open_detail, styles.detail_fold_height, cx))
            .when_some(
                item.request
                    .as_ref()
                    .and_then(|request| request.note.clone()),
                |d, note| {
                    d.child(
                        div()
                            .text_sm()
                            .text_color(colors.text_accent)
                            .child(format!("Condition: {note}")),
                    )
                },
            )
            .when_some(asks, |d, asks| {
                d.child(
                    h_flex()
                        .flex_wrap()
                        .gap_x_2()
                        .min_w_0()
                        .text_xs()
                        .text_color(status_colors.warning)
                        .child(
                            div()
                                .id("open-asks-label")
                                .flex_none()
                                .tooltip(ui::Tooltip::text(
                                    "Open requests from the agent that proposed this item",
                                ))
                                .child("Still open"),
                        )
                        .children(asks.iter().map(|ask| {
                            let id = ask.id();
                            let user_task = matches!(ask, OpenAsk::UserTask { .. });
                            div()
                                .id(("open-ask", id))
                                .debug_selector(|| format!("todo-open-ask-{todo_id}-{id}"))
                                .flex_none()
                                .tooltip(ui::Tooltip::text(ask.describe()))
                                .when_some(self.plan_links.anchor(id), |number, target| {
                                    number
                                        .cursor_pointer()
                                        .hover(|number| number.underline())
                                        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                                            if user_task {
                                                this.reveal(id, cx);
                                            }
                                            crate::task_overview::scroll_to_item(&target, window);
                                        }))
                                })
                                .child(format!("#{id}"))
                        })),
                )
            })
            .child(self.render_assignees(item, cx))
            .when_some(
                choice.and_then(|_| self.note_editors.get(&todo_id).cloned()),
                |d, editor| {
                    d.child(
                        div()
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .border_1()
                            .border_color(colors.border)
                            // The editor opens its own menu on right-click.
                            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                            .child(editor),
                    )
                },
            )
    }

    fn render_groups(
        &self,
        items: &[TodoItem],
        choices: Vec<Option<TodoChoice>>,
        now: DateTime<Utc>,
        styles: &TextStyles,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let mut groups = BTreeMap::<TodoGroup, Vec<TodoRow>>::new();
        for (item, choice) in items.iter().zip(choices) {
            let status = self.status(item, cx);
            groups
                .entry(self.group(item, status, now))
                .or_default()
                .push(TodoRow { item, status, choice });
        }

        let colors = cx.theme().colors().clone();
        let mut elements = Vec::new();
        for (group, rows) in groups {
            let (toggle, title, hint) = group.heading();
            // A Plan update or a new Go can move a selected item while its note is being edited.
            // Never let the user send a choice hidden in a folded group.
            let chosen = rows.iter().any(|row| row.choice.is_some());
            let show = toggle.is_none() || chosen || self.expanded_groups.contains(&group);
            let header = h_flex().gap_2().mt_2();
            let header = if let Some(id) = toggle {
                let label = format!("{} {title} · {}", fold_arrow(show), rows.len());
                header
                    .child(
                        div().debug_selector(|| id.into()).child(
                            Button::new(id, label)
                                .disabled(chosen)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if !this.expanded_groups.remove(&group) {
                                        this.expanded_groups.insert(group);
                                    }
                                    cx.notify();
                                })),
                        ),
                    )
            } else {
                header.child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(colors.text_muted)
                        .child(title),
                )
            };
            elements.push(
                header
                    .child(div().text_xs().text_color(colors.text_placeholder).child(hint))
                    .into_any_element(),
            );
            if show {
                for row in rows {
                    elements.push(self.render_item(row, group, styles, cx).into_any_element());
                }
            }
        }
        elements
    }

    fn render_done(&self, styles: &TextStyles, cx: &mut Context<Self>) -> impl IntoElement {
        let done = self.done_items(cx);
        let colors = cx.theme().colors().clone();
        v_flex()
            .min_w_0()
            .flex_shrink_0()
            .gap_2()
            .when(!done.is_empty(), |column| {
                column
                    .child(
                        Button::new(
                            "done-todos",
                            format!(
                                "{} Done · {}",
                                if self.show_done { "▾" } else { "▸" },
                                done.len()
                            ),
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.show_done = !this.show_done;
                            this.sync_texts(cx);
                            cx.notify();
                        })),
                    )
                    .when(self.show_done, |column| {
                        column.children(done.into_iter().map(|item| {
                            let (state, note) = match &item.resolution {
                                Some(resolution) => (
                                    match resolution.outcome {
                                        TodoOutcome::Completed => "Done",
                                        TodoOutcome::Skipped => "Skipped",
                                        TodoOutcome::Dismissed => "Dismissed",
                                    },
                                    resolution.note.clone(),
                                ),
                                None => ("Done", None),
                            };
                            v_flex()
                                .min_w_0()
                                .flex_shrink_0()
                                .gap_1()
                                .p_2()
                                .border_1()
                                .border_color(colors.border_variant)
                                .rounded_md()
                                .id(SharedString::from(format!("done-card-{}", item.id)))
                                .anchor_scroll(self.plan_links.anchor(item.id))
                                .child(h_flex().gap_1().children(self.plan_links.buttons(item.id)).child(ui::Label::new(state)))
                                .children(self.render_text(item.id, ItemText::Title, &styles.done_title))
                                .children(self.render_detail(
                                    item.id,
                                    &styles.done_detail,
                                    styles.detail_fold_height,
                                    cx,
                                ))
                                .when_some(
                                    item.request.as_ref().and_then(|request| request.note.clone()),
                                    |row, condition| {
                                        row.child(div().text_sm().child(format!("Condition: {condition}")))
                                    },
                                )
                                .when_some(note, |row, note| {
                                    row.child(div().text_sm().child(format!("Note: {note}")))
                                })
                        }))
                    })
            })
    }
}

pub(crate) fn fold_arrow(shown: bool) -> &'static str {
    if shown { "▾" } else { "▸" }
}

/// The right-aligned line of agents under an item.
fn assignee_line() -> gpui::Div {
    h_flex()
        .flex_wrap()
        .justify_end()
        .gap_2()
        .items_center()
        .text_xs()
}

/// The line closing a You do item or a question, naming the agent that
/// asked; add its chips.
pub(crate) fn asked_by_line(cx: &App) -> gpui::Div {
    assignee_line().child(
        div()
            .text_color(cx.theme().colors().text_muted)
            .child("Asked by"),
    )
}

/// An agent named under an item: its icon and tab title, muted while the tab
/// is closed. A caller that handles a click adds the pointer and hover too.
pub(crate) fn agent_chip(
    id: SharedString,
    dot: Option<Hsla>,
    icon: Option<IconName>,
    label: impl Into<SharedString>,
    open: bool,
    tooltip: String,
    cx: &App,
) -> gpui::Stateful<gpui::Div> {
    let muted = cx.theme().colors().text_muted;
    h_flex()
        .id(id)
        .gap_1()
        .items_center()
        .px_1()
        .rounded_sm()
        .tooltip(ui::Tooltip::text(tooltip))
        .when_some(dot, |chip, dot| {
            chip.child(div().size(gpui::px(8.0)).rounded_full().bg(dot))
        })
        .when_some(icon, |chip, icon| {
            chip.child(Icon::new(icon).size(IconSize::XSmall))
        })
        .child(div().when(!open, |d| d.text_color(muted)).child(label.into()))
}

fn kind_rank(kind: InboxTodoKind) -> u8 {
    match kind {
        InboxTodoKind::Proposal => 0,
        InboxTodoKind::UserTask => 1,
    }
}

/// Task Overview splits the CLI order into groups while preserving the rank
/// within each one. Sorting by last update would move an item on assignment or Go.
pub(crate) fn todo_display_key(item: &TodoItem, now: DateTime<Utc>) -> (u8, u32, u64) {
    let group = if item.aside {
        3
    } else if item.is_stale(now) {
        2
    } else {
        kind_rank(item.kind)
    };
    (group, item.rank.unwrap_or(u32::MAX), item.id)
}

/// `todo sort` must name every open item once, so an order made from a
/// stale `todo list` fails instead of silently burying newer items.
fn check_sort(open: &[u64], ordered: &[u64], aside: &[u64]) -> anyhow::Result<()> {
    let mut seen = std::collections::HashSet::new();
    let mut repeated = Vec::new();
    let mut unknown = Vec::new();
    for todo_id in ordered.iter().chain(aside) {
        if !seen.insert(*todo_id) {
            repeated.push(*todo_id);
        } else if !open.contains(todo_id) {
            unknown.push(*todo_id);
        }
    }
    let missing: Vec<u64> = open
        .iter()
        .filter(|todo_id| !seen.contains(*todo_id))
        .copied()
        .collect();
    let ids = |ids: &[u64]| {
        ids.iter()
            .map(|todo_id| format!("#{todo_id}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut problems = Vec::new();
    if !missing.is_empty() {
        problems.push(format!("missing {}", ids(&missing)));
    }
    if !unknown.is_empty() {
        problems.push(format!("not open in this task {}", ids(&unknown)));
    }
    if !repeated.is_empty() {
        problems.push(format!("listed twice {}", ids(&repeated)));
    }
    anyhow::ensure!(
        problems.is_empty(),
        "list every open item of this task once ({}); run `agentium todo list` and try again",
        problems.join("; ")
    );
    Ok(())
}

fn done_title(item: &TodoItem) -> String {
    format!("#{} {}", item.id, item.title)
}

/// A [`MarkdownElement`] does not inherit the surrounding div's text style,
/// so each kind of item text carries its own.
struct TextStyles {
    open_title: MarkdownStyle,
    open_detail: MarkdownStyle,
    done_title: MarkdownStyle,
    done_detail: MarkdownStyle,
    detail_fold_height: Pixels,
}

/// The style of selectable plain text in Task Overview cards.
pub(crate) fn selectable_text_style(
    refinement: TextStyleRefinement,
    window: &Window,
    cx: &App,
) -> MarkdownStyle {
    let colors = cx.theme().colors();
    let mut text_style = window.text_style();
    text_style.refine(&refinement);
    // Text runs carry no size: lines are sized by the container.
    let mut container_style = StyleRefinement::default();
    container_style.text.font_size = refinement.font_size;
    MarkdownStyle {
        base_text_style: text_style,
        container_style,
        selection_background_color: colors.element_selection_background,
        link: TextStyleRefinement {
            color: Some(colors.text_accent),
            underline: Some(UnderlineStyle {
                color: Some(colors.text_accent.opacity(0.5)),
                thickness: px(1.),
                ..Default::default()
            }),
            ..Default::default()
        },
        ..Default::default()
    }
}

impl TextStyles {
    fn new(window: &Window, cx: &App) -> Self {
        let colors = cx.theme().colors();
        let style = |refinement| selectable_text_style(refinement, window, cx);
        let small = || TextStyleRefinement {
            font_size: Some(rems(0.875).into()),
            ..Default::default()
        };
        let open_detail = style(TextStyleRefinement {
            color: Some(colors.text_muted),
            ..small()
        });
        let detail_fold_height = open_detail
            .base_text_style
            .line_height_in_pixels(window.rem_size())
            * DETAIL_FOLD_LINES;
        Self {
            open_title: style(TextStyleRefinement {
                font_weight: Some(FontWeight::SEMIBOLD),
                ..Default::default()
            }),
            open_detail,
            done_title: style(TextStyleRefinement {
                font_weight: Some(FontWeight::SEMIBOLD),
                ..small()
            }),
            done_detail: style(small()),
            detail_fold_height,
        }
    }
}

impl EventEmitter<InboxTodoViewEvent> for InboxTodoView {}

impl Focusable for InboxTodoView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for InboxTodoView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors().clone();
        let styles = TextStyles::new(window, cx);
        let now = Utc::now();
        let items = self.open_items(now, cx);
        let choices: Vec<Option<TodoChoice>> = {
            let todos = self.todos.read(cx);
            items.iter().map(|item| todos.choice(item.id)).collect()
        };
        let can_send = self.send_problem(cx).is_none();
        let has_choices = choices.iter().any(|choice| choice.is_some());
        let send_label = send_button_label(choices.iter().flatten().copied());
        let chosen_ids = self.chosen_ids(cx);

        let report = self.last_report.as_ref().map(|report| {
            format!(
                "Sent: {} requested, {} closed.",
                report.requested, report.closed
            )
        });

        v_flex()
            .id("inbox-todo")
            .key_context(KEY_CONTEXT)
            .on_action(cx.listener(Self::send_answers))
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .gap_2()
            .track_focus(&self.focus_handle)
            .when(items.is_empty(), |column| {
                column.child(div().text_color(colors.text_muted).child("No pending To do items."))
            })
            .when(!items.is_empty(), |column| {
                let message = match (self.error.clone(), report) {
                    (Some(error), _) => Some((error, cx.theme().status().error)),
                    (None, Some(report)) => Some((report, colors.text_muted)),
                    (None, None) => None,
                };
                // Above the groups, next to the items read first. The row
                // keeps a button's height when it has no buttons, so
                // choosing the first item does not shift the list.
                column.child(
                    h_flex()
                        .min_h_6()
                        .gap_2()
                        .items_center()
                        .when(has_choices, |row| {
                            row.child(
                                Button::new("inbox-todo-send", send_label)
                                    .disabled(!can_send)
                                    .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                                        this.send(cx);
                                    })),
                            )
                            .child(
                                Button::new("inbox-todo-clear", "Clear choices").on_click(
                                    cx.listener(move |this, _: &ClickEvent, _window, cx| {
                                        let ids = chosen_ids.clone();
                                        this.todos
                                            .update(cx, |todos, cx| todos.clear_choices(&ids, cx));
                                    }),
                                ),
                            )
                        })
                        .when_some(message, |row, (message, color)| {
                            row.child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_sm()
                                    .text_color(color)
                                    .child(message),
                            )
                        }),
                )
            })
            .children(self.render_groups(&items, choices, now, &styles, cx))
            .child(self.render_done(&styles, cx))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    // Not `use super::*`: that would pull gpui's `test` attribute macro into
    // scope and make `#[test]` expand recursively.
    use super::{
        Assignee, InboxTodoKind, InboxTodoView, InboxTodoViewEvent, InboxTodos, PendingRestore,
        RestoreObservation, RestoreOutcome, SendAnswers, TodoChoice, TodoCreator,
        TodoDraft, TodoItem, TodoOutcome, TodoScope, TodoState,
        advance_pending_restores, find_item_location, parse_todo_file, prune_done,
        record_restore_launch, send_button_label, todo_request_message, todo_restore_path,
        check_sort, todo_display_key, ItemStatus, item_status, STALE_AFTER, TextStyles,
        OpenAsk, PendingQuestion, open_asks,
    };
    use crate::InboxAsker;
    use crate::arena::Arena;
    use fs::FakeFs;
    use gpui::{AppContext as _, Entity, Focusable as _, TestAppContext, VisualContext as _, VisualTestContext};
    use project::Project;
    use settings::SettingsStore;
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::rc::Rc;
    use uuid::Uuid;
    use workspace::item::test::TestItem;

    fn claude(session: &str) -> InboxAsker {
        InboxAsker::ClaudeSession {
            session_id: session.to_string(),
        }
    }

    fn assignee(session: &str, path: Option<&str>) -> Assignee {
        Assignee {
            asker: claude(session),
            arena_path: path.map(PathBuf::from),
            arena_name: "zed".to_string(),
        }
    }

    fn draft(kind: InboxTodoKind, title: &str, task_id: Option<Uuid>) -> TodoDraft {
        TodoDraft {
            task_id,
            arena_path: Some(PathBuf::from("/src/zed")),
            arena_name: "zed".to_string(),
            branch: None,
            kind,
            title: title.to_string(),
            detail: None,
            created_by: TodoCreator::Human,
            assignee: None,
        }
    }

    fn session_draft(kind: InboxTodoKind, title: &str, session: &str, unassigned: bool) -> TodoDraft {
        TodoDraft {
            created_by: TodoCreator::Session {
                asker: claude(session),
            },
            assignee: (!unassigned).then(|| assignee(session, Some("/src/zed"))),
            ..draft(kind, title, None)
        }
    }

    fn init(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
            cx.set_global(db::AppDatabase::test_new());
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            language_model::init(cx);
            editor::init(cx);
            release_channel::init(semver::Version::new(0, 1, 0), cx);
        });
    }

    fn store(cx: &mut TestAppContext) -> Entity<InboxTodos> {
        cx.new(|_| InboxTodos::new(None))
    }

    #[test]
    fn task_id_is_authoritative_for_scope_matching() {
        let task_a = Uuid::new_v4();
        let task_b = Uuid::new_v4();
        let mut item = TodoItem {
            id: 1,
            task_id: Some(task_a),
            arena_path: Some(PathBuf::from("/shared")),
            arena_name: "shared".to_string(),
            branch: None,
            kind: InboxTodoKind::Proposal,
            title: "x".to_string(),
            detail: None,
            created_by: TodoCreator::Human,
            assigned: Vec::new(),
            state: TodoState::Open,
            request: None,
            resolution: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            rank: None,
            aside: false,
        };
        let scope_a = TodoScope {
            task_id: Some(task_a),
            arena_paths: vec![],
            arena_names: vec![],
        };
        // Task B shares the worktree: the item still belongs to A only.
        let scope_b = TodoScope {
            task_id: Some(task_b),
            arena_paths: vec![PathBuf::from("/shared")],
            arena_names: vec!["shared".to_string()],
        };
        let arena_scope = TodoScope {
            task_id: None,
            arena_paths: vec![PathBuf::from("/shared")],
            arena_names: vec!["shared".to_string()],
        };
        assert!(scope_a.contains(&item));
        assert!(!scope_b.contains(&item));
        assert!(!arena_scope.contains(&item));

        // Task-less items fall back to the path, then the name, and so show
        // under every scope that includes their arena.
        item.task_id = None;
        assert!(arena_scope.contains(&item));
        assert!(scope_b.contains(&item));
        assert!(!scope_a.contains(&item));
        item.arena_path = None;
        assert!(arena_scope.contains(&item));
        item.arena_name = "other".to_string();
        assert!(!arena_scope.contains(&item));
    }

    #[gpui::test]
    fn adding_sets_the_state_from_creator_and_assignee(cx: &mut TestAppContext) {
        let todos = store(cx);
        let mut next_id = 7;
        let (own, unassigned, human) = todos.update(cx, |todos, cx| {
            (
                todos.add(session_draft(InboxTodoKind::Proposal, "Add tests", "s1", false), &mut next_id, cx).unwrap(),
                todos.add(session_draft(InboxTodoKind::UserTask, "Check CI", "s1", true), &mut next_id, cx).unwrap(),
                todos.add(draft(InboxTodoKind::Proposal, "Human idea", None), &mut next_id, cx).unwrap(),
            )
        });
        assert_eq!((own, unassigned, human, next_id), (7, 8, 9, 10));
        todos.read_with(cx, |todos, _| {
            let own = todos.item(own).unwrap();
            assert_eq!(own.state, TodoState::Requested);
            assert!(own.request.as_ref().is_some_and(|request| request.note.is_none()));
            assert!(own.is_assigned_to(&claude("s1")));
            assert_eq!(todos.item(unassigned).unwrap().state, TodoState::Open);
            assert_eq!(todos.item(human).unwrap().state, TodoState::Open);
        });
        let rejected = todos.update(cx, |todos, cx| {
            todos.add(draft(InboxTodoKind::Proposal, "   ", None), &mut next_id, cx)
        });
        assert!(rejected.is_err());
        let long = "x".repeat(super::MAX_TODO_TITLE_CHARS + 1);
        let rejected = todos.update(cx, |todos, cx| {
            todos.add(draft(InboxTodoKind::Proposal, &long, None), &mut next_id, cx)
        });
        assert!(rejected.is_err());
    }

    #[gpui::test]
    fn only_assignees_close_or_edit_but_anyone_assigns(cx: &mut TestAppContext) {
        let todos = store(cx);
        let mut next_id = 1;
        let id = todos.update(cx, |todos, cx| {
            todos.add(draft(InboxTodoKind::Proposal, "Add tests", None), &mut next_id, cx).unwrap()
        });
        let stranger = TodoCreator::Session { asker: claude("s2") };
        let result = todos.update(cx, |todos, cx| {
            todos.done(id, stranger.clone(), TodoOutcome::Completed, None, cx)
        });
        assert!(result.is_err());
        let result = todos.update(cx, |todos, cx| todos.update(id, &stranger, Some("New"), None, cx));
        assert!(result.is_err());

        // A stranger may still assign (itself or another session), then close.
        todos.update(cx, |todos, cx| todos.assign(id, assignee("s2", None), cx)).unwrap();
        todos.read_with(cx, |todos, _| {
            assert_eq!(todos.item(id).unwrap().state, TodoState::Assigned);
        });
        todos.update(cx, |todos, cx| todos.update(id, &stranger, Some("New title"), Some(" more "), cx)).unwrap();
        todos.update(cx, |todos, cx| {
            todos.done(id, stranger.clone(), TodoOutcome::Completed, Some("pushed"), cx)
        }).unwrap();
        todos.read_with(cx, |todos, _| {
            let item = todos.item(id).unwrap();
            assert_eq!(item.state, TodoState::Done);
            assert_eq!(item.title, "New title");
            assert_eq!(item.detail.as_deref(), Some("more"));
            assert!(item.request.is_none());
            let resolution = item.resolution.as_ref().unwrap();
            assert_eq!(resolution.outcome, TodoOutcome::Completed);
            assert_eq!(resolution.note.as_deref(), Some("pushed"));
        });
        // Done items reject every further write.
        assert!(todos.update(cx, |todos, cx| todos.assign(id, assignee("s3", None), cx)).is_err());
    }

    #[gpui::test]
    fn a_you_do_item_is_closed_and_edited_only_by_the_user(cx: &mut TestAppContext) {
        let todos = store(cx);
        let mut next_id = 1;
        let id = todos.update(cx, |todos, cx| {
            todos.add(session_draft(InboxTodoKind::UserTask, "Choose the format", "s1", false), &mut next_id, cx).unwrap()
        });
        let asker = TodoCreator::Session { asker: claude("s1") };
        todos.read_with(cx, |todos, _| assert!(todos.item(id).unwrap().is_assigned_to(&claude("s1"))));
        let result = todos.update(cx, |todos, cx| todos.done(id, asker.clone(), TodoOutcome::Completed, None, cx));
        assert!(result.is_err());
        let result = todos.update(cx, |todos, cx| todos.update(id, &asker, Some("Chose JSON"), None, cx));
        assert!(result.is_err());
        todos
            .update(cx, |todos, cx| todos.done(id, TodoCreator::Human, TodoOutcome::Completed, None, cx))
            .unwrap();
        todos.read_with(cx, |todos, _| {
            let item = todos.item(id).unwrap();
            assert_eq!(item.state, TodoState::Done);
            assert_eq!(item.title, "Choose the format");
        });
    }

    #[gpui::test]
    fn a_proposal_shows_and_its_go_carries_what_its_agent_still_waits_on(cx: &mut TestAppContext) {
        let todos = store(cx);
        let mut next_id = 1;
        let task = Uuid::new_v4();
        let in_task = |draft: TodoDraft| TodoDraft { task_id: Some(task), ..draft };
        let [proposal, choose, checked, _other_agent, _other_task, human] = todos.update(cx, |todos, cx| {
            [
                in_task(session_draft(InboxTodoKind::Proposal, "Implement", "s1", false)),
                in_task(session_draft(InboxTodoKind::UserTask, "Choose the format", "s1", false)),
                in_task(session_draft(InboxTodoKind::UserTask, "Check the lane", "s1", false)),
                in_task(session_draft(InboxTodoKind::UserTask, "Push", "s2", false)),
                session_draft(InboxTodoKind::UserTask, "Elsewhere", "s1", false),
                in_task(draft(InboxTodoKind::Proposal, "Human idea", None)),
            ]
            .map(|draft| todos.add(draft, &mut next_id, cx).unwrap())
        });
        todos
            .update(cx, |todos, cx| todos.done(checked, TodoCreator::Human, TodoOutcome::Completed, None, cx))
            .unwrap();
        let questions = [
            PendingQuestion { id: 40, asker: claude("s1"), question: "JST or UTC?".to_string() },
            PendingQuestion { id: 41, asker: claude("s2"), question: "Retry?".to_string() },
        ];
        todos.read_with(cx, |todos, _| {
            let asks = |id| open_asks(todos.item(id).unwrap(), todos.items(), &questions);
            assert_eq!(
                asks(proposal),
                vec![
                    OpenAsk::UserTask { id: choose, title: "Choose the format".to_string() },
                    OpenAsk::Question { id: 40, question: "JST or UTC?".to_string() },
                ]
            );
            assert!(asks(human).is_empty());
            assert!(asks(choose).is_empty());
        });

        let sent = Rc::new(RefCell::new(Vec::new()));
        todos.update(cx, |todos, cx| {
            todos.set_choice(proposal, Some(TodoChoice::Go), cx);
            let sent = sent.clone();
            todos
                .send(&[proposal], &HashMap::new(), &questions, move |_, text, _| {
                    sent.borrow_mut().push(text.to_string());
                    Ok(())
                }, cx)
                .unwrap();
        });
        let sent = sent.borrow();
        assert!(sent[0].contains(&format!(
            "Go: #{proposal} Implement\n  Still open: #{choose} You do: Choose the format\n  Still open: #40 Question: JST or UTC?\n"
        )));
        assert!(sent[0].contains("This Go and its note do not answer them"));
    }

    #[gpui::test]
    fn sorting_orders_each_group_and_moves_off_task_items_apart(cx: &mut TestAppContext) {
        let todos = store(cx);
        let mut next_id = 1;
        let task = Uuid::new_v4();
        let scope = TodoScope {
            task_id: Some(task),
            arena_paths: Vec::new(),
            arena_names: Vec::new(),
        };
        let mut add = |kind, title: &str, cx: &mut TestAppContext| {
            todos.update(cx, |todos, cx| todos.add(draft(kind, title, Some(task)), &mut next_id, cx).unwrap())
        };
        let first = add(InboxTodoKind::Proposal, "First", cx);
        let second = add(InboxTodoKind::Proposal, "Second", cx);
        let user = add(InboxTodoKind::UserTask, "Verify", cx);
        let third = add(InboxTodoKind::Proposal, "Third", cx);
        let shown = |cx: &mut TestAppContext| {
            todos.read_with(cx, |todos, _| {
                let mut items: Vec<&TodoItem> =
                    todos.items().iter().filter(|item| item.is_open()).collect();
                items.sort_by_key(|item| todo_display_key(item, chrono::Utc::now()));
                items.iter().map(|item| item.id).collect::<Vec<_>>()
            })
        };
        // Unsorted, each group keeps the order the items were added in.
        assert_eq!(shown(cx), vec![first, second, third, user]);

        todos
            .update(cx, |todos, cx| todos.sort(&scope, &[third, user, first], &[second], cx))
            .unwrap();
        assert_eq!(shown(cx), vec![third, first, user, second]);
        todos.read_with(cx, |todos, _| assert!(todos.item(second).unwrap().aside));

        // An item added since the last sort waits at the end of its group.
        let added = add(InboxTodoKind::Proposal, "Added", cx);
        assert_eq!(shown(cx), vec![third, first, added, user, second]);
        let error = todos
            .update(cx, |todos, cx| todos.sort(&scope, &[third, user, first], &[second], cx))
            .unwrap_err();
        assert!(error.to_string().contains(&format!("missing #{added}")), "{error}");

        todos.update(cx, |todos, cx| todos.set_aside(second, false, cx)).unwrap();
        assert_eq!(shown(cx), vec![third, first, second, added, user]);
    }

    fn make_stale(todos: &Entity<InboxTodos>, todo_id: u64, cx: &mut TestAppContext) {
        todos.update(cx, |todos, cx| {
            todos.item_mut(todo_id).unwrap().updated_at -= STALE_AFTER + chrono::TimeDelta::days(1);
            cx.notify();
        });
    }

    fn is_stale(todos: &Entity<InboxTodos>, todo_id: u64, cx: &mut TestAppContext) -> bool {
        todos.read_with(cx, |todos, _| todos.item(todo_id).unwrap().is_stale(chrono::Utc::now()))
    }

    #[test]
    fn only_an_untouched_open_proposal_goes_stale() {
        let now = chrono::Utc::now();
        let item = |kind, age: chrono::TimeDelta| TodoItem {
            id: 1,
            task_id: None,
            arena_path: None,
            arena_name: "zed".to_string(),
            branch: None,
            kind,
            title: "x".to_string(),
            detail: None,
            created_by: TodoCreator::Human,
            assigned: Vec::new(),
            state: TodoState::Open,
            request: None,
            resolution: None,
            created_at: now - age,
            updated_at: now - age,
            rank: None,
            aside: false,
        };
        let second = chrono::TimeDelta::seconds(1);

        let recent = item(InboxTodoKind::Proposal, STALE_AFTER - second);
        assert!(!recent.is_stale(now));
        assert!(recent.counts_as_pending(now));
        let stale = item(InboxTodoKind::Proposal, STALE_AFTER);
        assert!(stale.is_stale(now));
        assert!(!stale.counts_as_pending(now));

        let user_task = item(InboxTodoKind::UserTask, STALE_AFTER * 10);
        assert!(!user_task.is_stale(now), "what the user promised to do never goes stale");
        assert!(user_task.counts_as_pending(now));
        let aside = TodoItem {
            aside: true,
            ..item(InboxTodoKind::Proposal, STALE_AFTER)
        };
        assert!(!aside.is_stale(now), "Off task wins");
        assert!(!aside.counts_as_pending(now));
        let done = TodoItem {
            state: TodoState::Done,
            ..item(InboxTodoKind::Proposal, STALE_AFTER)
        };
        assert!(!done.is_stale(now));
        assert!(!done.counts_as_pending(now));
    }

    #[gpui::test]
    fn stale_items_list_after_you_do_and_before_off_task(cx: &mut TestAppContext) {
        let todos = store(cx);
        let mut next_id = 1;
        let task = Uuid::new_v4();
        let scope = TodoScope {
            task_id: Some(task),
            arena_paths: Vec::new(),
            arena_names: Vec::new(),
        };
        let mut add = |kind, title: &str, cx: &mut TestAppContext| {
            todos.update(cx, |todos, cx| todos.add(draft(kind, title, Some(task)), &mut next_id, cx).unwrap())
        };
        let fresh = add(InboxTodoKind::Proposal, "Fresh", cx);
        let old_a = add(InboxTodoKind::Proposal, "Old A", cx);
        let old_b = add(InboxTodoKind::Proposal, "Old B", cx);
        let user = add(InboxTodoKind::UserTask, "Verify", cx);
        let off = add(InboxTodoKind::Proposal, "Off", cx);
        todos
            .update(cx, |todos, cx| todos.sort(&scope, &[old_b, fresh, old_a, user], &[off], cx))
            .unwrap();
        for todo_id in [old_a, old_b, user, off] {
            make_stale(&todos, todo_id, cx);
        }
        let shown = todos.read_with(cx, |todos, _| {
            let now = chrono::Utc::now();
            let mut items: Vec<&TodoItem> = todos.items().iter().filter(|item| item.is_open()).collect();
            items.sort_by_key(|item| todo_display_key(item, now));
            items.iter().map(|item| item.id).collect::<Vec<_>>()
        });
        // Stale keeps the sorted order among its items.
        assert_eq!(shown, vec![fresh, user, old_b, old_a, off]);
    }

    #[gpui::test]
    fn touching_a_stale_item_brings_it_back_but_sorting_does_not(cx: &mut TestAppContext) {
        let todos = store(cx);
        let mut next_id = 1;
        let task = Uuid::new_v4();
        let scope = TodoScope {
            task_id: Some(task),
            arena_paths: Vec::new(),
            arena_names: Vec::new(),
        };
        let mut add = |title: &str, cx: &mut TestAppContext| {
            todos.update(cx, |todos, cx| {
                todos.add(draft(InboxTodoKind::Proposal, title, Some(task)), &mut next_id, cx).unwrap()
            })
        };
        let kept = add("Kept", cx);
        let updated = add("Updated", cx);
        let assigned = add("Assigned", cx);
        let taken = add("Taken", cx);
        let withdrawn = add("Withdrawn", cx);
        let moved_back = add("Moved back by the user", cx);
        let sorted = add("Sorted", cx);
        let sorted_back = add("Sorted back from Off task", cx);
        todos.update(cx, |todos, cx| {
            todos.take(withdrawn, assignee("s1", None), cx).unwrap();
            todos.set_aside(moved_back, true, cx).unwrap();
            todos.set_aside(sorted_back, true, cx).unwrap();
        });
        let all = [kept, updated, assigned, taken, withdrawn, moved_back, sorted, sorted_back];
        for todo_id in all {
            make_stale(&todos, todo_id, cx);
        }
        assert!(!is_stale(&todos, moved_back, cx), "Off task items never go stale");

        todos.update(cx, |todos, cx| {
            todos.keep(kept, cx).unwrap();
            todos.update(updated, &TodoCreator::Human, Some("Updated title"), None, cx).unwrap();
            todos.assign(assigned, assignee("s1", None), cx).unwrap();
            todos.take(taken, assignee("s1", None), cx).unwrap();
            todos.withdraw(withdrawn, cx).unwrap();
            todos.set_aside(moved_back, false, cx).unwrap();
        });
        for todo_id in [kept, updated, assigned, taken, withdrawn, moved_back] {
            assert!(!is_stale(&todos, todo_id, cx), "#{todo_id} is back in Pick");
        }

        // The Task Coordinator sorts after every batch; if that counted as a
        // touch, no item of a coordinated task would ever go stale.
        assert!(is_stale(&todos, sorted, cx));
        todos.update(cx, |todos, cx| todos.sort(&scope, &all, &[], cx)).unwrap();
        assert!(is_stale(&todos, sorted, cx));
        assert!(is_stale(&todos, sorted_back, cx), "leaving Off task through a sort is no touch either");

        todos
            .update(cx, |todos, cx| todos.done(kept, TodoCreator::Human, TodoOutcome::Completed, None, cx))
            .unwrap();
        assert!(todos.update(cx, |todos, cx| todos.keep(kept, cx)).is_err());
    }

    #[test]
    fn a_sort_must_name_every_open_item_once() {
        assert!(check_sort(&[1, 2, 3], &[3, 1], &[2]).is_ok());
        assert!(check_sort(&[], &[], &[]).is_ok());
        let error = check_sort(&[1, 2, 3], &[3, 9, 3], &[]).unwrap_err().to_string();
        assert!(error.contains("missing #1, #2"), "{error}");
        assert!(error.contains("not open in this task #9"), "{error}");
        assert!(error.contains("listed twice #3"), "{error}");
        let error = check_sort(&[1, 2], &[1], &[1, 2]).unwrap_err().to_string();
        assert!(error.contains("listed twice #1"), "{error}");
    }

    #[gpui::test]
    fn take_requests_and_unassign_reopens(cx: &mut TestAppContext) {
        let todos = store(cx);
        let mut next_id = 1;
        let id = todos.update(cx, |todos, cx| {
            todos.add(draft(InboxTodoKind::UserTask, "Verify", None), &mut next_id, cx).unwrap()
        });
        todos.update(cx, |todos, cx| todos.take(id, assignee("s1", Some("/src/zed")), cx)).unwrap();
        todos.read_with(cx, |todos, _| {
            let item = todos.item(id).unwrap();
            assert_eq!(item.state, TodoState::Requested);
            assert_eq!(
                item.request.as_ref().map(|request| request.by.clone()),
                Some(TodoCreator::Session { asker: claude("s1") })
            );
        });
        assert!(todos.update(cx, |todos, cx| todos.unassign(id, &claude("nobody"), cx)).is_err());
        todos.update(cx, |todos, cx| todos.unassign(id, &claude("s1"), cx)).unwrap();
        todos.read_with(cx, |todos, _| {
            let item = todos.item(id).unwrap();
            assert!(item.assigned.is_empty());
            assert_eq!(item.state, TodoState::Open);
        });

        // A user's Go condition outlives unassign + take by another session.
        let requested = todos.update(cx, |todos, cx| {
            let id = todos.add(draft(InboxTodoKind::Proposal, "Conditioned", None), &mut next_id, cx).unwrap();
            todos.assign(id, assignee("s1", None), cx).unwrap();
            todos.set_choice(id, Some(TodoChoice::Go), cx);
            todos.send(&[id], &HashMap::from([(id, "only on main".to_string())]), &[], |_, _, _| Ok(()), cx).unwrap();
            todos.unassign(id, &claude("s1"), cx).unwrap();
            todos.take(id, assignee("s2", None), cx).unwrap();
            id
        });
        todos.read_with(cx, |todos, _| {
            let item = todos.item(requested).unwrap();
            assert_eq!(item.state, TodoState::Requested);
            let request = item.request.as_ref().unwrap();
            assert_eq!(request.note.as_deref(), Some("only on main"));
            assert_eq!(request.by, TodoCreator::Human);
        });
    }

    fn send_go(todos: &Entity<InboxTodos>, ids: &[u64], cx: &mut TestAppContext) {
        todos.update(cx, |todos, cx| {
            for id in ids {
                todos.set_choice(*id, Some(TodoChoice::Go), cx);
            }
            todos.send(ids, &HashMap::new(), &[], |_, _, _| Ok(()), cx).unwrap();
        });
    }

    #[gpui::test]
    fn a_busy_codex_works_only_on_go_items_that_reached_its_turn(cx: &mut TestAppContext) {
        let todos = store(cx);
        let mut next_id = 1;
        let task = Uuid::new_v4();
        let thread_id = Uuid::new_v4();
        let codex = InboxAsker::Codex { thread_id };
        let [first, second] = todos.update(cx, |todos, cx| {
            ["Current", "Queued"].map(|title| {
                let id = todos.add(draft(InboxTodoKind::Proposal, title, Some(task)), &mut next_id, cx)
                    .expect("add");
                let mut target = assignee("s1", None);
                target.asker = codex.clone();
                todos.assign(id, target, cx).expect("assign");
                id
            })
        });
        send_go(&todos, &[first], cx);
        todos.update(cx, |todos, cx| {
            assert!(todos.working_for(task, &codex).is_empty());
            let current = crate::codex_native::TodoActivity {
                working: [first].into(),
                ..Default::default()
            };
            todos.sync_codex(thread_id, &current, cx);
            assert_eq!(todos.working_for(task, &codex), [first]);
        });
        send_go(&todos, &[second], cx);
        todos.update(cx, |todos, cx| {
            let mut activity = crate::codex_native::TodoActivity {
                working: [first].into(),
                queued: [second].into(),
            };
            todos.sync_codex(thread_id, &activity, cx);
            assert_eq!(todos.working_for(task, &codex), [first]);
            assert_eq!(todos.status(todos.item(second).expect("queued"), |_| true), Some(ItemStatus::Queued));
            todos.set_choice(second, Some(TodoChoice::Go), cx);
            let sent = Cell::new(false);
            assert!(todos.send(&[second], &HashMap::new(), &[], |_, _, _| {
                sent.set(true);
                Ok(())
            }, cx).is_err());
            assert!(!sent.get());
            assert!(todos.withdraw(second, cx).is_err());
            todos.set_choice(second, Some(TodoChoice::Skip), cx);
            assert!(todos.send(&[second], &HashMap::new(), &[], |_, _, _| Ok(()), cx).is_err());
            todos.set_choice(second, None, cx);
            activity.working.clear();
            todos.sync_codex(thread_id, &activity, cx);
            assert!(todos.working_for(task, &codex).is_empty());
            assert_eq!(todos.status(todos.item(second).expect("queued"), |_| false), Some(ItemStatus::Queued));
            activity.queued.clear();
            activity.working.insert(second);
            todos.sync_codex(thread_id, &activity, cx);
            assert_eq!(todos.working_for(task, &codex), [second]);
            todos.sync_codex(thread_id, &Default::default(), cx);
            assert!(todos.working_for(task, &codex).is_empty());
        });
    }

    #[gpui::test]
    fn working_items_belong_to_one_task_and_holder(cx: &mut TestAppContext) {
        let todos = store(cx);
        let mut next_id = 1;
        let task = Uuid::new_v4();
        let [first, second] = todos.update(cx, |todos, cx| {
            [task, Uuid::new_v4()].map(|task| {
                let draft = draft(InboxTodoKind::Proposal, "Review", Some(task));
                let id = todos.add(draft, &mut next_id, cx).expect("add proposal");
                todos.assign(id, assignee("s1", None), cx).expect("assign");
                id
            })
        });
        send_go(&todos, &[first, second], cx);
        todos.update(cx, |todos, cx| {
            assert_eq!(todos.working_for(task, &claude("s1")), [first]);
            assert!(todos.working_for(task, &claude("s2")).is_empty());
            todos.session_stopped(&claude("s1"), cx);
            assert!(todos.working_for(task, &claude("s1")).is_empty());
        });
    }

    #[gpui::test]
    fn a_go_is_held_by_its_session_until_done_its_next_go_or_a_stop(cx: &mut TestAppContext) {
        let todos = store(cx);
        let mut next_id = 1;
        let [first, second, third] = todos.update(cx, |todos, cx| {
            ["Add tests", "Fix flake", "Open a PR"].map(|title| {
                let id = todos.add(draft(InboxTodoKind::Proposal, title, None), &mut next_id, cx).unwrap();
                todos.assign(id, assignee("s1", None), cx).unwrap();
                id
            })
        });

        send_go(&todos, &[first, second], cx);
        todos.read_with(cx, |todos, _| {
            assert_eq!(todos.holders(first), [claude("s1")]);
            assert_eq!(todos.holders(second), [claude("s1")]);
            let item = todos.item(first).expect("requested proposal");
            assert_eq!(todos.status(item, |asker| *asker == claude("s1")), Some(ItemStatus::Working));
            assert_eq!(todos.status(item, |asker| *asker == claude("s2")), Some(ItemStatus::Requested));
        });

        // The next Go moves the session on without interrupting anything.
        send_go(&todos, &[third], cx);
        todos.update(cx, |todos, cx| {
            assert!(todos.holders(first).is_empty());
            assert_eq!(todos.holders(third), [claude("s1")]);
            todos.session_stopped(&claude("s2"), cx);
            assert_eq!(todos.holders(third), [claude("s1")]);
            todos.session_stopped(&claude("s1"), cx);
            assert!(todos.holders(third).is_empty());
            assert!(todos.is_interrupted(third));
            assert!(!todos.is_interrupted(first));
            assert_eq!(todos.item(third).unwrap().state, TodoState::Requested);
        });

        send_go(&todos, &[third], cx);
        todos.update(cx, |todos, cx| {
            assert!(!todos.is_interrupted(third));
            assert_eq!(todos.holders(third), [claude("s1")]);
            todos
                .done(third, TodoCreator::Session { asker: claude("s1") }, TodoOutcome::Completed, None, cx)
                .unwrap();
            assert!(todos.holders(third).is_empty());
            todos.session_stopped(&claude("s1"), cx);
            assert!(!todos.is_interrupted(third));
        });
    }

    #[gpui::test]
    fn withdrawing_returns_a_requested_proposal_to_assigned(cx: &mut TestAppContext) {
        let todos = store(cx);
        let mut next_id = 1;
        let (proposal, user_task) = todos.update(cx, |todos, cx| {
            let proposal = todos.add(draft(InboxTodoKind::Proposal, "Add tests", None), &mut next_id, cx).unwrap();
            todos.assign(proposal, assignee("s1", None), cx).unwrap();
            let user_task = todos
                .add(session_draft(InboxTodoKind::UserTask, "Push the branch", "s1", false), &mut next_id, cx)
                .unwrap();
            todos.set_choice(proposal, Some(TodoChoice::Go), cx);
            todos
                .send(&[proposal], &HashMap::from([(proposal, "only on main".to_string())]), &[], |_, _, _| Ok(()), cx)
                .unwrap();
            todos.session_stopped(&claude("s1"), cx);
            (proposal, user_task)
        });

        todos.update(cx, |todos, cx| {
            todos.withdraw(proposal, cx).unwrap();
            let item = todos.item(proposal).unwrap();
            assert_eq!(item.state, TodoState::Assigned);
            assert!(item.request.is_none());
            assert_eq!(item.assigned.len(), 1);
            assert!(!todos.is_interrupted(proposal));
            assert!(todos.withdraw(proposal, cx).is_err(), "nothing left to withdraw");
            assert_eq!(todos.item(user_task).unwrap().state, TodoState::Requested);
            assert!(todos.withdraw(user_task, cx).is_err(), "a user task is never sent to an agent");
        });
    }

    #[gpui::test]
    fn only_a_proposal_shows_whether_it_is_requested_worked_on_or_interrupted(cx: &mut TestAppContext) {
        let todos = store(cx);
        let mut next_id = 1;
        todos.update(cx, |todos, cx| {
            let open = todos.add(draft(InboxTodoKind::Proposal, "Open", None), &mut next_id, cx).unwrap();
            let assigned = todos.add(draft(InboxTodoKind::Proposal, "Assigned", None), &mut next_id, cx).unwrap();
            todos.assign(assigned, assignee("s1", None), cx).unwrap();
            let requested = todos
                .add(session_draft(InboxTodoKind::Proposal, "Requested", "s1", false), &mut next_id, cx)
                .unwrap();
            let user_task = todos
                .add(session_draft(InboxTodoKind::UserTask, "Push", "s1", false), &mut next_id, cx)
                .unwrap();
            let status = |id: u64, working: bool, interrupted: bool| {
                item_status(todos.item(id).unwrap(), working, interrupted)
            };
            assert_eq!(status(open, false, false), None);
            assert_eq!(status(assigned, false, false), Some(ItemStatus::Assigned));
            assert_eq!(status(requested, false, false), Some(ItemStatus::Requested));
            assert_eq!(status(requested, true, false), Some(ItemStatus::Working));
            assert_eq!(status(requested, false, true), Some(ItemStatus::Interrupted));
            assert_eq!(todos.item(user_task).unwrap().state, TodoState::Requested);
            assert_eq!(status(user_task, true, false), None);
        });
    }

    #[gpui::test]
    fn sending_closes_done_and_skip_and_requests_go_per_session(cx: &mut TestAppContext) {
        let todos = store(cx);
        let mut next_id = 1;
        let (done_id, skip_id, go_a, go_b, go_unassigned) = todos.update(cx, |todos, cx| {
            let done_id = todos.add(draft(InboxTodoKind::UserTask, "Check the lane", None), &mut next_id, cx).unwrap();
            let skip_id = todos.add(draft(InboxTodoKind::Proposal, "Open a PR", None), &mut next_id, cx).unwrap();
            let go_a = todos.add(draft(InboxTodoKind::Proposal, "Add tests", None), &mut next_id, cx).unwrap();
            let go_b = todos.add(draft(InboxTodoKind::Proposal, "Fix flake", None), &mut next_id, cx).unwrap();
            let go_unassigned = todos.add(draft(InboxTodoKind::Proposal, "Nobody", None), &mut next_id, cx).unwrap();
            todos.assign(go_a, assignee("s1", None), cx).unwrap();
            todos.assign(go_b, assignee("s1", None), cx).unwrap();
            todos.set_choice(done_id, Some(TodoChoice::Done), cx);
            todos.set_choice(skip_id, Some(TodoChoice::Skip), cx);
            todos.set_choice(go_a, Some(TodoChoice::Go), cx);
            todos.set_choice(go_b, Some(TodoChoice::Go), cx);
            todos.set_choice(go_unassigned, Some(TodoChoice::Go), cx);
            // Done does not fit a proposal: ignored.
            todos.set_choice(skip_id, Some(TodoChoice::Done), cx);
            (done_id, skip_id, go_a, go_b, go_unassigned)
        });
        let notes = HashMap::from([
            (go_a, "with the Failed lane".to_string()),
            (skip_id, "not now".to_string()),
        ]);
        let ids = [done_id, skip_id, go_a, go_b, go_unassigned];

        // Delivery rejected: the Go items stay with their choices; the rest
        // still closed. The unassigned Go is reported.
        let result = todos.update(cx, |todos, cx| {
            todos.send(&ids, &notes, &[], |_, _, _| anyhow::bail!("tab is busy"), cx)
        });
        let error = format!("{:#}", result.unwrap_err());
        assert!(error.contains("tab is busy") && error.contains("assign a session"));
        todos.read_with(cx, |todos, _| {
            assert_eq!(todos.item(done_id).unwrap().state, TodoState::Done);
            let skipped = todos.item(skip_id).unwrap();
            assert_eq!(skipped.resolution.as_ref().unwrap().outcome, TodoOutcome::Skipped);
            assert_eq!(skipped.resolution.as_ref().unwrap().note.as_deref(), Some("not now"));
            assert!(skipped.request.is_none());
            assert_eq!(todos.item(go_a).unwrap().state, TodoState::Assigned);
            assert_eq!(todos.choice(go_a), Some(TodoChoice::Go));
        });

        let delivered = Rc::new(RefCell::new(Vec::new()));
        let result = todos.update(cx, |todos, cx| {
            let delivered = delivered.clone();
            todos.send(&[go_a, go_b], &notes, &[], move |asker, text, _| {
                delivered.borrow_mut().push((asker.clone(), text.to_string()));
                Ok(())
            }, cx)
        });
        let report = result.expect("delivered");
        assert_eq!((report.requested, report.closed), (2, 0));
        let delivered = delivered.borrow();
        assert_eq!(delivered.len(), 1, "one message per session");
        assert_eq!(delivered[0].0, claude("s1"));
        assert_eq!(
            delivered[0].1,
            format!(
                "[from: Task Overview]\nTo do\nGo: #{go_a} Add tests\n  Note: with the Failed lane\n\nGo: #{go_b} Fix flake\n\nRun `agentium todo done <id>` for each item once it is finished."
            )
        );
        todos.read_with(cx, |todos, _| {
            let item = todos.item(go_a).unwrap();
            assert_eq!(item.state, TodoState::Requested);
            assert_eq!(item.request.as_ref().unwrap().note.as_deref(), Some("with the Failed lane"));
            assert_eq!(item.request.as_ref().unwrap().by, TodoCreator::Human);
            assert!(todos.choice(go_a).is_none());
        });
        // Two assignees: both get a message naming the item, and the item is
        // Requested only once both were reached.
        let shared = todos.update(cx, |todos, cx| {
            let shared = todos.add(draft(InboxTodoKind::Proposal, "Shared", None), &mut next_id, cx).unwrap();
            todos.assign(shared, assignee("s1", None), cx).unwrap();
            todos.assign(shared, assignee("s2", None), cx).unwrap();
            todos.set_choice(shared, Some(TodoChoice::Go), cx);
            shared
        });
        let shared_notes = HashMap::from([(shared, "carefully".to_string())]);
        let result = todos.update(cx, |todos, cx| {
            todos.send(&[shared], &shared_notes, &[], |asker, _, _| {
                if *asker == claude("s2") { anyhow::bail!("s2 is busy") } else { Ok(()) }
            }, cx)
        });
        assert!(result.is_err());
        todos.read_with(cx, |todos, _| {
            assert_eq!(todos.item(shared).unwrap().state, TodoState::Assigned);
            assert_eq!(todos.choice(shared), Some(TodoChoice::Go));
        });
        // The retry reaches only the session that missed the request.
        let reached = Rc::new(RefCell::new(Vec::new()));
        let report = todos.update(cx, |todos, cx| {
            let reached = reached.clone();
            todos.send(&[shared], &shared_notes, &[], move |asker, _, _| {
                reached.borrow_mut().push(asker.clone());
                Ok(())
            }, cx)
        }).expect("both reached");
        assert_eq!(report.requested, 1);
        assert_eq!(*reached.borrow(), vec![claude("s2")]);
        todos.read_with(cx, |todos, _| {
            let item = todos.item(shared).unwrap();
            assert_eq!(item.state, TodoState::Requested);
            assert_eq!(item.request.as_ref().unwrap().note.as_deref(), Some("carefully"));
        });

        // Mixed retry: X (A done, B pending) sent together with Y (A busy).
        // B receives X, A rejects Y; X is Requested, Y is not.
        let (x, y) = todos.update(cx, |todos, cx| {
            let x = todos.add(draft(InboxTodoKind::Proposal, "X", None), &mut next_id, cx).unwrap();
            let y = todos.add(draft(InboxTodoKind::Proposal, "Y", None), &mut next_id, cx).unwrap();
            todos.assign(x, assignee("s1", None), cx).unwrap();
            todos.assign(x, assignee("s2", None), cx).unwrap();
            todos.assign(y, assignee("s1", None), cx).unwrap();
            todos.set_choice(x, Some(TodoChoice::Go), cx);
            todos.set_choice(y, Some(TodoChoice::Go), cx);
            todos.send(&[x], &HashMap::new(), &[], |asker, _, _| {
                if *asker == claude("s2") { anyhow::bail!("s2 is busy") } else { Ok(()) }
            }, cx).unwrap_err();
            (x, y)
        });
        let result = todos.update(cx, |todos, cx| {
            todos.send(&[x, y], &HashMap::new(), &[], |asker, _, _| {
                if *asker == claude("s1") { anyhow::bail!("s1 is busy") } else { Ok(()) }
            }, cx)
        });
        assert!(result.is_err());
        todos.read_with(cx, |todos, _| {
            assert_eq!(todos.item(x).unwrap().state, TodoState::Requested);
            assert_eq!(todos.item(y).unwrap().state, TodoState::Assigned);
            assert_eq!(todos.choice(y), Some(TodoChoice::Go));
        });

        // Editing the note after a partial delivery starts over: every
        // session gets the new condition, and that is what is recorded.
        let edited = todos.update(cx, |todos, cx| {
            let id = todos.add(draft(InboxTodoKind::Proposal, "Edited", None), &mut next_id, cx).unwrap();
            todos.assign(id, assignee("s1", None), cx).unwrap();
            todos.assign(id, assignee("s2", None), cx).unwrap();
            todos.set_choice(id, Some(TodoChoice::Go), cx);
            todos.send(&[id], &HashMap::from([(id, "N1".to_string())]), &[], |asker, _, _| {
                if *asker == claude("s2") { anyhow::bail!("s2 is busy") } else { Ok(()) }
            }, cx).unwrap_err();
            id
        });
        let reached = Rc::new(RefCell::new(Vec::new()));
        todos.update(cx, |todos, cx| {
            let reached = reached.clone();
            todos.send(&[edited], &HashMap::from([(edited, "N2".to_string())]), &[], move |asker, text, _| {
                reached.borrow_mut().push((asker.clone(), text.contains("Note: N2")));
                Ok(())
            }, cx)
        }).expect("resent to both");
        assert_eq!(reached.borrow().len(), 2);
        assert!(reached.borrow().iter().all(|(_, has_new_note)| *has_new_note));
        todos.read_with(cx, |todos, _| {
            assert_eq!(todos.item(edited).unwrap().request.as_ref().unwrap().note.as_deref(), Some("N2"));
        });

        // An overlong Go note is rejected before anything is sent.
        let long_id = todos.update(cx, |todos, cx| {
            let id = todos.add(draft(InboxTodoKind::Proposal, "Long", None), &mut next_id, cx).unwrap();
            todos.assign(id, assignee("s1", None), cx).unwrap();
            todos.set_choice(id, Some(TodoChoice::Go), cx);
            id
        });
        let long_note = HashMap::from([(long_id, "x".repeat(super::MAX_TODO_TEXT_CHARS + 1))]);
        let sent = Rc::new(Cell::new(false));
        let result = todos.update(cx, |todos, cx| {
            let sent = sent.clone();
            todos.send(&[long_id], &long_note, &[], move |_, _, _| { sent.set(true); Ok(()) }, cx)
        });
        assert!(result.is_err() && !sent.get());
        assert!(todos.read_with(cx, |todos, _| todos.item(long_id).unwrap().state == TodoState::Assigned));

        // The condition survives reassignment and closing.
        todos.update(cx, |todos, cx| {
            todos.unassign(go_a, &claude("s1"), cx).unwrap();
            todos.assign(go_a, assignee("s2", None), cx).unwrap();
            todos.done(go_a, TodoCreator::Session { asker: claude("s2") }, TodoOutcome::Completed, None, cx).unwrap();
        });
        todos.read_with(cx, |todos, _| {
            let item = todos.item(go_a).unwrap();
            assert_eq!(item.request.as_ref().unwrap().note.as_deref(), Some("with the Failed lane"));
            assert!(item.resolution.is_some());
        });
    }

    #[test]
    fn legacy_lists_become_items_with_the_tab_as_assignee() {
        let task = Uuid::new_v4();
        let content = serde_json::json!([
            {
                "id": 5,
                "title": "Fix the Inbox",
                "arena_name": "zed",
                "updated_at": "2026-10-01T00:00:00Z",
                "asker": { "kind": "claude_session", "session_id": "c8832ec2" },
                "items": [
                    { "kind": "user_task", "title": "Check the lane", "detail": "red" },
                    { "kind": "proposal", "title": "Add tests" }
                ],
                "branch": "feature",
                "arena_path": "/src/zed"
            },
            {
                "id": 2,
                "title": "shell",
                "arena_name": "scala",
                "updated_at": "2026-10-02T00:00:00Z",
                "asker": null,
                "items": [{ "kind": "proposal", "title": "Legacy" }]
            }
        ]);
        let resolve = |path: &Path| (path == Path::new("/src/zed")).then_some(task);
        let mut next_id = 10;
        let (items, migrated) = parse_todo_file(content.to_string().as_bytes(), &resolve, &mut next_id)
            .expect("migrated");
        assert!(migrated);
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].id, 10);
        assert_eq!(items[0].task_id, Some(task));
        assert_eq!(items[0].branch.as_deref(), Some("feature"));
        assert_eq!(items[0].state, TodoState::Requested);
        assert_eq!(items[0].assigned, vec![assignee("c8832ec2", Some("/src/zed"))]);
        assert_eq!(items[0].created_by, TodoCreator::Session { asker: claude("c8832ec2") });
        assert_eq!(items[0].detail.as_deref(), Some("red"));
        assert_eq!(items[2].task_id, None);
        assert_eq!(items[2].arena_path, None);
        assert_eq!(items[2].arena_name, "scala");
        assert_eq!(items[2].state, TodoState::Open);
        assert_eq!(items[2].created_by, TodoCreator::Human);
        assert!(items[2].assigned.is_empty());
        // Past the migrated items and past the old list ids.
        assert_eq!(next_id, 13);

        let file = serde_json::json!({ "version": 2, "items": items });
        let (reread, migrated) = parse_todo_file(file.to_string().as_bytes(), &resolve, &mut next_id).expect("v2");
        assert_eq!(reread, items);
        assert!(!migrated);
        assert!(parse_todo_file(br#"{ "version": 3, "items": [] }"#, &resolve, &mut next_id).is_err());
    }

    #[test]
    fn done_items_are_dropped_after_the_retention() {
        let now = chrono::Utc::now();
        let mut items = Vec::new();
        for (id, days_ago) in [(1, 0), (2, 29), (3, 31)] {
            let mut item = TodoItem {
                id,
                task_id: None,
                arena_path: None,
                arena_name: "zed".to_string(),
                branch: None,
                kind: InboxTodoKind::Proposal,
                title: "x".to_string(),
                detail: None,
                created_by: TodoCreator::Human,
                assigned: Vec::new(),
                state: TodoState::Done,
                request: None,
                resolution: Some(super::TodoResolution {
                    outcome: TodoOutcome::Completed,
                    note: None,
                    at: now - chrono::Duration::days(days_ago),
                    by: TodoCreator::Human,
                }),
                created_at: now,
                updated_at: now,
                rank: None,
                aside: false,
            };
            if id == 3 {
                // An open item is never pruned, however old.
                items.push(TodoItem { id: 4, state: TodoState::Open, resolution: None, ..item.clone() });
            }
            item.id = id;
            items.push(item);
        }
        let kept: Vec<u64> = prune_done(items, now).into_iter().map(|item| item.id).collect();
        assert_eq!(kept, vec![1, 2, 4]);
    }

    #[test]
    fn the_request_message_names_items_by_id() {
        let item = |id, title: &str, detail: Option<&str>| TodoItem {
            id,
            task_id: None,
            arena_path: None,
            arena_name: "zed".to_string(),
            branch: None,
            kind: InboxTodoKind::Proposal,
            title: title.to_string(),
            detail: detail.map(str::to_string),
            created_by: TodoCreator::Human,
            assigned: Vec::new(),
            state: TodoState::Assigned,
            request: None,
            resolution: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            rank: None,
            aside: false,
        };
        let a = item(3, "Add tests", Some("rebinding"));
        let b = item(8, "Open a PR", None);
        assert_eq!(
            todo_request_message(&[(&a, Some("quickly"), &[]), (&b, None, &[])]),
            "To do\nGo: #3 Add tests\n  :: rebinding\n  Note: quickly\n\nGo: #8 Open a PR\n\nRun `agentium todo done <id>` for each item once it is finished."
        );
    }

    #[test]
    fn send_button_says_whether_it_sends_closes_or_both() {
        assert_eq!(send_button_label([TodoChoice::Go, TodoChoice::Go]), "Send");
        assert_eq!(send_button_label([TodoChoice::Skip]), "Close");
        assert_eq!(send_button_label([TodoChoice::Done, TodoChoice::Skip]), "Close");
        assert_eq!(send_button_label([TodoChoice::Skip, TodoChoice::Go]), "Apply");
        assert_eq!(send_button_label([TodoChoice::Go, TodoChoice::Done]), "Apply");
    }

    #[test]
    fn multi_line_notes_stay_inside_their_item() {
        let item = TodoItem {
            id: 926,
            task_id: None,
            arena_path: None,
            arena_name: "zed".to_string(),
            branch: None,
            kind: InboxTodoKind::Proposal,
            title: "Fix the flake".to_string(),
            detail: Some("Retry once\nthen bisect".to_string()),
            created_by: TodoCreator::Human,
            assigned: Vec::new(),
            state: TodoState::Assigned,
            request: None,
            resolution: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            rank: None,
            aside: false,
        };
        assert_eq!(
            todo_request_message(&[(&item, Some("Tell me if anything else remains\nafter this"), &[])]),
            "To do\nGo: #926 Fix the flake\n  :: Retry once\n    then bisect\n  Note: Tell me if anything else remains\n    after this\n\nRun `agentium todo done <id>` for each item once it is finished."
        );
    }

    /// An arena with two panes (`left`, `right`) and an owner tab in `left`.
    async fn arena_with_owner(
        cx: &mut TestAppContext,
    ) -> (
        Entity<Arena>,
        Entity<workspace::Pane>,
        Entity<workspace::Pane>,
        Entity<TestItem>,
        &mut VisualTestContext,
    ) {
        init(cx);
        let project = Project::test(FakeFs::new(cx.executor()), [], cx).await;
        let cx = cx.add_empty_window();
        let arena = cx.new_window_entity(|window, cx| {
            Arena::test_empty("Test".into(), project, "/arena".into(), window, cx)
        });
        let left = arena.read_with(cx, |arena, _| arena.active_pane.clone());
        let owner = cx.new(TestItem::new);
        left.update_in(cx, |pane, window, cx| {
            pane.add_item(Box::new(owner.clone()), true, true, None, window, cx);
        });
        let filler = cx.new(TestItem::new);
        let right = arena.update_in(cx, |arena, window, cx| {
            arena.split_pane_with_item(
                &left,
                Box::new(filler),
                workspace::SplitDirection::Right,
                window,
                cx,
            )
        });
        (arena, left, right, owner, cx)
    }

    #[gpui::test]
    async fn the_owner_is_found_where_it_moved_and_lost_when_closed(cx: &mut TestAppContext) {
        let (arena, left, right, owner, cx) = arena_with_owner(cx).await;
        let arenas = vec![arena];
        let owner_id = owner.entity_id();
        let found = cx.update(|_, cx| find_item_location(&arenas, owner_id, cx).map(|(_, pane, _)| pane));
        assert_eq!(found.as_ref(), Some(&left));

        // Moved: both panes stay open, the stored pane is now wrong.
        left.update_in(cx, |pane, window, cx| pane.remove_item(owner_id, false, false, window, cx));
        right.update_in(cx, |pane, window, cx| {
            pane.add_item(Box::new(owner.clone()), true, true, None, window, cx);
        });
        let found = cx.update(|_, cx| find_item_location(&arenas, owner_id, cx).map(|(_, pane, _)| pane));
        assert_eq!(found.as_ref(), Some(&right));

        // Closed while this test still holds the entity: not open any more.
        right.update_in(cx, |pane, window, cx| pane.remove_item(owner_id, false, false, window, cx));
        assert!(cx.update(|_, cx| find_item_location(&arenas, owner_id, cx)).is_none());
    }

    fn scoped_view(cx: &mut TestAppContext) -> (Entity<InboxTodos>, u64, u64, Entity<InboxTodoView>, &mut VisualTestContext) {
        init(cx);
        let task = Uuid::new_v4();
        let todos = cx.new(|_| InboxTodos::new(None));
        let mut next_id = 1;
        let (go_id, done_id) = todos.update(cx, |todos, cx| {
            let go_id = todos.add(draft(InboxTodoKind::Proposal, "Add tests", Some(task)), &mut next_id, cx).unwrap();
            let done_id = todos.add(draft(InboxTodoKind::UserTask, "Check the lane", Some(task)), &mut next_id, cx).unwrap();
            // Another task's item never shows here.
            todos.add(draft(InboxTodoKind::Proposal, "Elsewhere", Some(Uuid::new_v4())), &mut next_id, cx).unwrap();
            todos.assign(go_id, assignee("s1", None), cx).unwrap();
            (go_id, done_id)
        });
        let scope = TodoScope {
            task_id: Some(task),
            arena_paths: vec![],
            arena_names: vec![],
        };
        let (view, cx) = cx.add_window_view(|window, cx| InboxTodoView::new(todos.clone(), scope, window, cx));
        (todos, go_id, done_id, view, cx)
    }

    #[gpui::test]
    async fn open_requests_share_a_line_and_wrap_between_numbers(cx: &mut TestAppContext) {
        let (todos, proposal, user_task, view, cx) = scoped_view(cx);
        todos.update(cx, |todos, cx| {
            for id in [proposal, user_task] {
                todos.item_mut(id).expect("item").created_by = TodoCreator::Session {
                    asker: claude("s1"),
                };
            }
            cx.notify();
        });
        view.update(cx, |view, cx| {
            let questions = (2201..=2220)
                .map(|id| PendingQuestion {
                    id,
                    asker: claude("s1"),
                    question: "Which branch should receive the changes before approval?".into(),
                })
                .collect::<Vec<_>>();
            let mut plans = crate::task_overview::OverviewPlans::default();
            view.set_overview_links(&mut plans, &questions, cx);
        });
        cx.simulate_resize(gpui::size(gpui::px(360.), gpui::px(600.)));
        cx.run_until_parked();

        let task = cx.debug_bounds("todo-open-ask-1-2").expect("You do number");
        let first = cx.debug_bounds("todo-open-ask-1-2201").expect("first question");
        let last = cx.debug_bounds("todo-open-ask-1-2220").expect("last question");
        assert_eq!(task.top(), first.top());
        assert!(task.right() < first.left());
        assert!(first.size.width < gpui::px(60.));
        assert!(last.top() > first.top());
        assert_eq!(last.size.height, first.size.height);
    }

    #[gpui::test]
    async fn open_request_numbers_scroll_to_questions_and_folded_tasks_without_a_plan(
        cx: &mut TestAppContext,
    ) {
        use crate::task_overview::OverviewPlans;
        use gpui::{Context, Modifiers, Window, div, point, prelude::*, px, size};

        struct Overview {
            plans: OverviewPlans,
            view: Entity<InboxTodoView>,
        }

        impl Render for Overview {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                ui::v_flex()
                    .id("overview")
                    .size_full()
                    .track_scroll(&self.plans.scroll)
                    .overflow_y_scroll()
                    .child(
                        div()
                            .id("question")
                            .anchor_scroll(self.plans.links.anchor(40))
                            .flex_none()
                            .h(px(400.))
                            .child("JST or UTC?"),
                    )
                    .child(self.view.clone())
                    .child(div().flex_none().h(px(400.)))
            }
        }

        init(cx);
        let todos = store(cx);
        todos.update(cx, |todos, cx| {
            let mut next_id = 1;
            let proposal = session_draft(InboxTodoKind::Proposal, "Implement", "s1", false);
            let user_task = session_draft(InboxTodoKind::UserTask, "Choose the format", "s1", false);
            todos.add(proposal, &mut next_id, cx).expect("proposal");
            let id = todos.add(user_task, &mut next_id, cx).expect("user task");
            todos.item_mut(id).expect("user task").aside = true;
        });
        let (overview, cx) = cx.add_window_view(|window, cx| {
            let mut plans = OverviewPlans::default();
            let scope = TodoScope {
                arena_paths: vec![PathBuf::from("/src/zed")],
                ..Default::default()
            };
            let view = cx.new(|cx| InboxTodoView::new(todos.clone(), scope, window, cx));
            let questions = [
                PendingQuestion { id: 40, asker: claude("s1"), question: "JST or UTC?".into() },
                PendingQuestion { id: 41, asker: claude("s2"), question: "Retry?".into() },
            ];
            let requested = view.update(cx, |view, cx| {
                view.set_overview_links(&mut plans, &questions, cx)
            });
            assert_eq!(requested, std::collections::HashSet::from([40]));
            Overview { plans, view }
        });
        cx.simulate_resize(size(px(480.), px(360.)));
        cx.run_until_parked();
        let scroll = overview.read_with(cx, |overview, _| overview.plans.scroll.clone());
        let click = |cx: &mut VisualTestContext, selector| {
            scroll.set_offset(point(px(0.), px(-400.)));
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
            let number = cx.debug_bounds(selector).expect("open request number");
            cx.simulate_click(number.center(), Modifiers::none());
            cx.run_until_parked();
            // The first frame schedules the scroll after layout. The next applies it.
            for _ in 0..2 {
                cx.update(|window, cx| window.simulate_next_frame(cx));
                cx.run_until_parked();
            }
        };
        assert!(cx.debug_bounds("todo-text-2-Title").is_none());
        click(cx, "todo-open-ask-1-2");
        let title = cx.debug_bounds("todo-text-2-Title").expect("revealed Off task item");
        assert!(
            title.top() >= px(0.) && title.top() < px(40.),
            "title {title:?}, scroll {:?}, maximum {:?}",
            scroll.offset(),
            scroll.max_offset()
        );
        assert!(scroll.offset().y < px(-400.));
        click(cx, "todo-open-ask-1-40");
        assert_eq!(scroll.offset().y, px(0.));
        todos.read_with(cx, |todos, _| {
            assert!(todos.choice(1).is_none());
            assert!(todos.choice(2).is_none());
        });
    }

    fn click_todo_control(cx: &mut VisualTestContext, selector: &'static str) {
        cx.run_until_parked();
        let bounds = cx.debug_bounds(selector).expect("To do control");
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn plan_folds_follow_changes_without_hiding_choices_or_you_do(cx: &mut TestAppContext) {
        use crate::task_overview::{OverviewPlans, PlanPosition};

        let (todos, proposal, user_task, view, cx) = scoped_view(cx);
        let mut plans = OverviewPlans::default();
        plans.links.positions.has_active_plan = true;
        let mut place = |position, cx: &mut VisualTestContext| {
            plans.links.positions.by_item.insert(proposal, position);
            plans.links.positions.by_item.insert(user_task, position);
            view.update(cx, |view, cx| view.set_overview_links(&mut plans, &[], cx));
            cx.run_until_parked();
            assert!(cx.debug_bounds("todo-text-2-Title").is_some());
        };

        place(PlanPosition::Upcoming, cx);
        assert!(cx.debug_bounds("todo-text-1-Title").is_none());
        click_todo_control(cx, "todo-upcoming-toggle");
        assert!(cx.debug_bounds("todo-text-1-Title").is_some());
        click_todo_control(cx, "todo-upcoming-toggle");
        assert!(cx.debug_bounds("todo-text-1-Title").is_none());

        place(PlanPosition::Current, cx);
        assert!(cx.debug_bounds("todo-text-1-Title").is_some());
        assert!(cx.debug_bounds("todo-upcoming-toggle").is_none());
        todos.update(cx, |todos, cx| todos.set_choice(proposal, Some(TodoChoice::Skip), cx));
        place(PlanPosition::Completed, cx);
        click_todo_control(cx, "todo-completed-toggle");
        assert!(cx.debug_bounds("todo-text-1-Title").is_some());
        todos.update(cx, |todos, cx| todos.set_choice(proposal, None, cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("todo-text-1-Title").is_none());

        place(PlanPosition::Archived, cx);
        assert!(cx.debug_bounds("todo-archived-toggle").is_some());
        assert!(cx.debug_bounds("todo-text-1-Title").is_none());
        view.update(cx, |view, cx| view.reveal(proposal, cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("todo-text-1-Title").is_some());
        assert!(todos.read_with(cx, |todos, _| todos.choice(proposal).is_none()));
    }

    #[gpui::test]
    async fn unlinked_proposals_keep_their_title_and_expand_on_choice(cx: &mut TestAppContext) {
        let (todos, proposal, _, view, cx) = scoped_view(cx);
        let mut plans = crate::task_overview::OverviewPlans::default();
        plans.links.positions.has_active_plan = true;
        view.update(cx, |view, cx| view.set_overview_links(&mut plans, &[], cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("todo-compact-1").is_some());
        click_todo_control(cx, "todo-card-fold-1");
        assert!(cx.debug_bounds("todo-text-1-Title").is_some());
        click_todo_control(cx, "todo-card-fold-1");
        assert!(cx.debug_bounds("todo-compact-1").is_some());

        todos.update(cx, |todos, cx| todos.set_choice(proposal, Some(TodoChoice::Go), cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("todo-text-1-Title").is_some());
        assert!(cx.debug_bounds("todo-card-fold-1").is_none());
        todos.update(cx, |todos, cx| todos.set_choice(proposal, None, cx));
        plans.links.positions.has_active_plan = false;
        view.update(cx, |view, cx| view.set_overview_links(&mut plans, &[], cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("todo-text-1-Title").is_some());
        assert!(cx.debug_bounds("todo-card-fold-1").is_none());
    }

    #[gpui::test]
    async fn off_task_cards_follow_plan_progress_and_stay_open_for_choices_and_jumps(
        cx: &mut TestAppContext,
    ) {
        use crate::task_overview::{OverviewPlans, PlanPosition};

        let (todos, proposal, _, view, cx) = scoped_view(cx);
        todos.update(cx, |todos, cx| {
            todos.set_aside(proposal, true, cx).expect("set aside");
        });
        click_todo_control(cx, "todo-aside-toggle");
        assert!(cx.debug_bounds("todo-compact-1").is_some());
        click_todo_control(cx, "todo-card-fold-1");
        assert!(cx.debug_bounds("todo-text-1-Title").is_some());
        click_todo_control(cx, "todo-card-fold-1");

        let mut plans = OverviewPlans::default();
        plans.links.positions.has_active_plan = true;
        for position in [PlanPosition::Current, PlanPosition::Upcoming] {
            plans.links.positions.by_item.insert(proposal, position);
            view.update(cx, |view, cx| view.set_overview_links(&mut plans, &[], cx));
            cx.run_until_parked();
            assert_eq!(
                cx.debug_bounds("todo-text-1-Title").is_some(),
                position == PlanPosition::Current
            );
            assert_eq!(
                cx.debug_bounds("todo-compact-1").is_some(),
                position == PlanPosition::Upcoming
            );
        }

        click_todo_control(cx, "todo-aside-toggle");
        todos.update(cx, |todos, cx| todos.set_choice(proposal, Some(TodoChoice::Go), cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("todo-text-1-Title").is_some());
        assert!(cx.debug_bounds("todo-card-fold-1").is_none());
        todos.update(cx, |todos, cx| todos.set_choice(proposal, None, cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("todo-text-1-Title").is_none());
        view.update(cx, |view, cx| view.reveal(proposal, cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("todo-text-1-Title").is_some());
        assert!(todos.read_with(cx, |todos, _| todos.choice(proposal).is_none()));
    }

    #[gpui::test]
    async fn queued_codex_go_stays_visible_until_its_turn_starts(cx: &mut TestAppContext) {
        let (todos, proposal, _, view, cx) = scoped_view(cx);
        let thread_id = Uuid::new_v4();
        let asker = InboxAsker::Codex { thread_id };
        todos.update(cx, |todos, cx| {
            todos.unassign(proposal, &claude("s1"), cx).expect("unassign");
            let mut target = assignee("s1", None);
            target.asker = asker.clone();
            todos.assign(proposal, target, cx).expect("assign");
        });
        let row = super::AssigneeRow {
            asker,
            label: "Codex".into(),
            icon: None,
            state_color: None,
            state_label: "running",
            restoring: false,
            error: None,
            status: "Running",
            busy: true,
        };
        view.update(cx, |view, cx| {
            view.set_assignees(HashMap::from([(proposal, vec![row])]), HashMap::new(), cx);
        });
        send_go(&todos, &[proposal], cx);
        let mut activity = crate::codex_native::TodoActivity {
            queued: [proposal].into(),
            ..Default::default()
        };
        todos.update(cx, |todos, cx| todos.sync_codex(thread_id, &activity, cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("todo-working-toggle").is_none());
        assert!(cx.debug_bounds("todo-compact-1").is_some());
        click_todo_control(cx, "todo-card-fold-1");
        assert!(cx.debug_bounds("todo-text-1-Title").is_some());

        activity.queued.clear();
        activity.working.insert(proposal);
        todos.update(cx, |todos, cx| todos.sync_codex(thread_id, &activity, cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("todo-working-toggle").is_some());
        assert!(cx.debug_bounds("todo-compact-1").is_none());
    }

    #[gpui::test]
    async fn only_a_busy_go_holder_moves_the_proposal_to_working(cx: &mut TestAppContext) {
        let (todos, proposal, _, view, cx) = scoped_view(cx);
        let set_busy = |busy, cx: &mut VisualTestContext| {
            let row = super::AssigneeRow {
                asker: claude("s1"),
                label: "Claude".into(),
                icon: None,
                state_color: None,
                state_label: "",
                restoring: false,
                error: None,
                status: "",
                busy,
            };
            view.update(cx, |view, cx| {
                view.set_assignees(HashMap::from([(proposal, vec![row])]), HashMap::new(), cx);
            });
            cx.run_until_parked();
        };
        set_busy(true, cx);
        assert!(cx.debug_bounds("todo-working-toggle").is_none());
        assert!(cx.debug_bounds("todo-text-1-Title").is_some());
        send_go(&todos, &[proposal], cx);
        cx.run_until_parked();
        assert!(cx.debug_bounds("todo-working-toggle").is_some());
        assert!(cx.debug_bounds("todo-text-1-Title").is_none());
        view.update(cx, |view, cx| view.reveal(proposal, cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("todo-text-1-Title").is_some());
        click_todo_control(cx, "todo-working-toggle");
        assert!(cx.debug_bounds("todo-text-1-Title").is_none());
        set_busy(false, cx);
        assert!(cx.debug_bounds("todo-working-toggle").is_none());
        assert!(cx.debug_bounds("todo-text-1-Title").is_some());

        todos.update(cx, |todos, cx| {
            todos.set_aside(proposal, true, cx).expect("set aside");
        });
        click_todo_control(cx, "todo-aside-toggle");
        assert!(cx.debug_bounds("todo-compact-1").is_some());
        set_busy(true, cx);
        assert!(cx.debug_bounds("todo-working-toggle").is_none());
        assert!(cx.debug_bounds("todo-text-1-Title").is_some());
        set_busy(false, cx);
        assert!(cx.debug_bounds("todo-compact-1").is_some());
    }

    #[gpui::test]
    async fn stale_items_stay_folded_until_one_is_chosen(cx: &mut TestAppContext) {
        let (todos, go_id, _done_id, _view, cx) = scoped_view(cx);
        assert_eq!(go_id, 1, "the selector below names item 1");
        cx.run_until_parked();
        assert!(cx.debug_bounds("todo-text-1-Title").is_some());

        todos.update(cx, |todos, cx| {
            todos.item_mut(go_id).unwrap().updated_at -= STALE_AFTER;
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("todo-text-1-Title").is_none(), "folded under Stale");

        // Sending or closing a choice the user cannot see would be a surprise.
        todos.update(cx, |todos, cx| todos.set_choice(go_id, Some(TodoChoice::Go), cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("todo-text-1-Title").is_some());
    }

    #[gpui::test]
    async fn plan_jump_opens_a_folded_group_without_sending_go(cx: &mut TestAppContext) {
        let (todos, go_id, _, view, cx) = scoped_view(cx);
        todos.update(cx, |todos, cx| {
            todos.item_mut(go_id).expect("proposal").updated_at -= STALE_AFTER;
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("todo-text-1-Title").is_none());
        view.update(cx, |view, cx| view.reveal(go_id, cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("todo-text-1-Title").is_some());
        assert!(todos.read_with(cx, |todos, _| todos.choice(go_id).is_none()));
    }

    #[gpui::test]
    async fn the_view_lists_pick_before_you_do_and_keeps_notes_per_item(cx: &mut TestAppContext) {
        let (todos, go_id, done_id, view, cx) = scoped_view(cx);
        let titles: Vec<String> = view.read_with(cx, |view, cx| view.open_items(chrono::Utc::now(), cx).into_iter().map(|item| item.title).collect());
        assert_eq!(titles, vec!["Add tests", "Check the lane"]);

        todos.update(cx, |todos, cx| {
            todos.set_choice(go_id, Some(TodoChoice::Go), cx);
            todos.set_choice(done_id, Some(TodoChoice::Done), cx);
        });
        cx.run_until_parked();
        let editor = view.read_with(cx, |view, _| view.note_editors.get(&go_id).cloned()).expect("note editor");
        assert!(view.read_with(cx, |view, _| view.note_editors.contains_key(&done_id)));
        editor.update_in(cx, |editor, window, cx| editor.set_text("with the Failed lane", window, cx));
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |view, cx| view.notes(cx)).get(&go_id).map(String::as_str),
            Some("with the Failed lane")
        );

        // Clearing one choice drops its editor and keeps the other.
        todos.update(cx, |todos, cx| todos.clear_choices(&[done_id], cx));
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(view.note_editors.get(&go_id), Some(&editor));
            assert!(!view.note_editors.contains_key(&done_id));
        });
    }

    #[gpui::test]
    async fn choices_can_be_sent_from_the_keyboard(cx: &mut TestAppContext) {
        let (todos, go_id, _done_id, view, cx) = scoped_view(cx);
        cx.update(|_, cx| {
            cx.bind_keys([
                gpui::KeyBinding::new("cmd-enter", SendAnswers, Some(super::KEY_CONTEXT)),
                gpui::KeyBinding::new(
                    "cmd-enter",
                    SendAnswers,
                    Some(&format!("{} > Editor", super::KEY_CONTEXT)),
                ),
            ])
        });
        let sent = Rc::new(Cell::new(0));
        let _subscription = cx.update({
            let sent = sent.clone();
            |_, cx| {
                cx.subscribe(&view, move |_, event: &InboxTodoViewEvent, _| {
                    if let InboxTodoViewEvent::Send { .. } = event {
                        sent.set(sent.get() + 1);
                    }
                })
            }
        });

        // Nothing chosen: the shortcut explains instead of sending.
        cx.update(|window, cx| {
            let handle = view.read(cx).focus_handle.clone();
            handle.focus(window, cx);
        });
        cx.simulate_keystrokes("cmd-enter");
        assert_eq!(sent.get(), 0);
        assert!(view.read_with(cx, |view, _| view.error.is_some()));

        todos.update(cx, |todos, cx| todos.set_choice(go_id, Some(TodoChoice::Go), cx));
        cx.run_until_parked();
        // From inside a note editor too, which binds cmd-enter itself.
        let editor = view.read_with(cx, |view, _| view.note_editors.get(&go_id).cloned()).expect("note editor");
        cx.update(|window, cx| {
            let handle = editor.read(cx).focus_handle(cx);
            handle.focus(window, cx);
        });
        cx.simulate_keystrokes("cmd-enter");
        assert_eq!(sent.get(), 1);
    }

    #[gpui::test]
    async fn details_past_three_lines_fold_behind_a_chevron(cx: &mut TestAppContext) {
        init(cx);
        let task = Uuid::new_v4();
        let todos = cx.new(|_| InboxTodos::new(None));
        let mut next_id = 1;
        todos.update(cx, |todos, cx| {
            let long = TodoDraft {
                detail: Some(
                    (1..=10)
                        .map(|n| format!("Line {n}"))
                        .collect::<Vec<_>>()
                        .join("\n"),
                ),
                ..draft(InboxTodoKind::Proposal, "Long", Some(task))
            };
            todos.add(long, &mut next_id, cx).unwrap();
            let short = TodoDraft {
                detail: Some("One line".to_string()),
                ..draft(InboxTodoKind::Proposal, "Short", Some(task))
            };
            todos.add(short, &mut next_id, cx).unwrap();
        });
        let scope = TodoScope {
            task_id: Some(task),
            arena_paths: vec![],
            arena_names: vec![],
        };
        let (view, cx) =
            cx.add_window_view(|window, cx| InboxTodoView::new(todos.clone(), scope, window, cx));
        cx.run_until_parked();
        let fold_height = cx.update(|window, cx| TextStyles::new(window, cx).detail_fold_height);

        let long_text = cx
            .debug_bounds("todo-text-1-Detail")
            .expect("long detail text");
        let folded = cx.debug_bounds("todo-detail-1").expect("long detail");
        assert!(long_text.size.height > fold_height * 2.);
        assert!(
            folded.size.height <= fold_height + gpui::px(1.),
            "{folded:?} is cut to three lines of {fold_height:?}"
        );
        let short = cx.debug_bounds("todo-detail-2").expect("short detail");
        assert!(short.size.height < fold_height);
        view.read_with(cx, |view, _| {
            assert!(view.overflowing_details.contains(&1));
            assert!(
                !view.overflowing_details.contains(&2),
                "a short detail gets no chevron"
            );
        });

        let chevron = cx.debug_bounds("todo-detail-fold-1").expect("chevron slot");
        cx.simulate_click(chevron.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        let unfolded = cx.debug_bounds("todo-detail-1").expect("long detail");
        assert_eq!(unfolded.size.height, long_text.size.height);
        let chevron_after = cx.debug_bounds("todo-detail-fold-1").expect("chevron slot");
        assert_eq!(
            chevron_after.origin, chevron.origin,
            "the chevron stays put"
        );
    }

    #[gpui::test]
    async fn titles_and_details_can_be_selected_and_copied(cx: &mut TestAppContext) {
        init(cx);
        let task = Uuid::new_v4();
        let todos = cx.new(|_| InboxTodos::new(None));
        let mut next_id = 1;
        let todo_id = todos.update(cx, |todos, cx| {
            let draft = TodoDraft {
                detail: Some("Cover the Failed lane".to_string()),
                ..draft(InboxTodoKind::Proposal, "Add tests", Some(task))
            };
            todos.add(draft, &mut next_id, cx).unwrap()
        });
        assert_eq!(todo_id, 1, "the selectors below name item 1");
        let scope = TodoScope {
            task_id: Some(task),
            arena_paths: vec![],
            arena_names: vec![],
        };
        let (_view, cx) = cx.add_window_view(|window, cx| InboxTodoView::new(todos.clone(), scope, window, cx));
        cx.update(|_, cx| cx.bind_keys([gpui::KeyBinding::new("cmd-c", markdown::Copy, Some("Markdown"))]));
        cx.run_until_parked();

        let title = cx.debug_bounds("todo-text-1-Title").expect("title");
        let detail = cx.debug_bounds("todo-text-1-Detail").expect("detail");
        assert!(
            detail.size.height < title.size.height,
            "the detail keeps its smaller text: {detail:?} vs {title:?}"
        );

        for (selector, expected) in [
            ("todo-text-1-Title", "Add tests"),
            ("todo-text-1-Detail", "Cover the Failed lane"),
        ] {
            let bounds = cx.debug_bounds(selector).expect(selector);
            let start = gpui::point(bounds.left() + gpui::px(1.), bounds.center().y);
            let end = gpui::point(bounds.right() - gpui::px(1.), bounds.center().y);
            cx.simulate_mouse_down(start, gpui::MouseButton::Left, gpui::Modifiers::none());
            cx.simulate_mouse_move(end, gpui::MouseButton::Left, gpui::Modifiers::none());
            cx.simulate_mouse_up(end, gpui::MouseButton::Left, gpui::Modifiers::none());
            cx.simulate_keystrokes("cmd-c");
            assert_eq!(
                cx.read_from_clipboard().and_then(|item| item.text()).as_deref(),
                Some(expected),
            );
        }
    }

    #[test]
    fn a_closed_assignee_is_restored_only_where_it_unambiguously_lived() {
        let open = |names: &[(&str, &str)]| {
            names
                .iter()
                .map(|(name, path)| (name.to_string(), PathBuf::from(path)))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            todo_restore_path(&assignee("c8832ec2", Some("/src/zed")), &[]),
            Ok(PathBuf::from("/src/zed"))
        );
        let thread_id = Uuid::new_v4();
        assert_eq!(
            todo_restore_path(
                &Assignee {
                    asker: InboxAsker::Codex { thread_id },
                    arena_path: Some(PathBuf::from("/src/zed")),
                    arena_name: "zed".to_string(),
                },
                &[]
            ),
            Ok(PathBuf::from("/src/zed"))
        );

        // Recorded before arena_path: the name must be unique.
        let legacy = assignee("c8832ec2", None);
        assert_eq!(
            todo_restore_path(&legacy, &open(&[("zed", "/src/zed"), ("scala", "/src/scala")])),
            Ok(PathBuf::from("/src/zed"))
        );
        let ambiguous = open(&[("zed", "/src/zed"), ("zed", "/work/zed")]);
        assert!(todo_restore_path(&legacy, &ambiguous).is_err());
        assert!(todo_restore_path(&legacy, &open(&[("scala", "/src/scala")])).is_err());
    }

    #[test]
    fn restorations_settle_on_bind_failure_or_closure() {
        let tab = gpui::EntityId::from(9u64);
        let asker = claude("s1");
        let mut pending = HashMap::from([(1, PendingRestore::Launching { asker: asker.clone() })]);

        // The launch fails: forgotten, with a reason for the row.
        let error = record_restore_launch(&mut pending, 1, Err(anyhow::anyhow!("no claude")));
        assert!(error.is_some_and(|error| error.contains("no claude")));
        assert!(pending.is_empty());

        // Retry: nothing stale blocks a new attempt.
        pending.insert(1, PendingRestore::Launching { asker: asker.clone() });
        assert_eq!(record_restore_launch(&mut pending, 1, Ok(tab)), None);
        assert_eq!(
            pending.get(&1),
            Some(&PendingRestore::Launched { asker: asker.clone(), item_id: tab })
        );

        let observe = |exists: bool, bound: bool, tab_open: bool| {
            move |_: u64, _: &PendingRestore| RestoreObservation {
                item_exists: exists,
                assignee_open: bound,
                launched_tab_open: tab_open,
            }
        };
        // Still reconnecting: kept.
        assert!(advance_pending_restores(&mut pending, observe(true, false, true)).is_empty());
        assert_eq!(pending.len(), 1);
        // The tab was closed (or claude exited) before the session reconnected.
        let outcomes = advance_pending_restores(&mut pending, observe(true, false, false));
        assert!(matches!(outcomes.as_slice(), [(1, RestoreOutcome::Failed(_))]));
        assert!(pending.is_empty());

        pending.insert(1, PendingRestore::Launched { asker: asker.clone(), item_id: tab });
        pending.insert(2, PendingRestore::Launching { asker: asker.clone() });
        pending.insert(3, PendingRestore::Launching { asker: asker.clone() });
        let outcomes = advance_pending_restores(&mut pending, |todo_id, _| RestoreObservation {
            item_exists: todo_id != 3,
            assignee_open: todo_id == 1,
            launched_tab_open: true,
        });
        assert_eq!(outcomes, vec![(1, RestoreOutcome::Open)]);
        assert_eq!(pending, HashMap::from([(2, PendingRestore::Launching { asker })]));
    }
}
