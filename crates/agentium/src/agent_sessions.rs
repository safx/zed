use std::{
    collections::BTreeMap,
    io::{BufRead as _, BufReader},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, UNIX_EPOCH},
};

use anyhow::{Context as _, Result, ensure};
use gpui::{
    App, Context, DismissEvent, Entity, EntityId, EventEmitter, FocusHandle, Focusable,
    PromptLevel, Render, SharedString, Subscription, Task, Window, div, prelude::*, rems,
};
use picker::{Picker, PickerDelegate};
use serde::{Deserialize, Serialize};
use terminal_view::TerminalView;
use ui::{ListItem, ListItemSpacing, prelude::*};
use util::ResultExt as _;
use workspace::{Item, ModalView};

use crate::{
    AgentiumApp, InboxAsker, arena::Arena, codex_native, inbox_todo_view::find_item_location,
};

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Saved {
    pub asker: InboxAsker,
    pub title: String,
}

impl Saved {
    fn provider(&self) -> &'static str {
        match self.asker {
            InboxAsker::ClaudeSession { .. } => "Claude",
            InboxAsker::Codex { .. } => "Codex",
            InboxAsker::CodexAcp { .. } => "Codex (ACP)",
        }
    }
}

pub(super) type Store = BTreeMap<PathBuf, Vec<Saved>>;

pub(super) fn load(path: &Path) -> Result<Store> {
    match std::fs::read(path) {
        Ok(data) => Ok(serde_json::from_slice(&data)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Store::new()),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn save(path: &Path, store: &Store) -> Result<()> {
    let directory = path.parent().context("Missing session storage directory")?;
    std::fs::create_dir_all(directory)?;
    let temporary = tempfile::NamedTempFile::new_in(directory)?;
    serde_json::to_writer_pretty(&temporary, store)?;
    temporary.persist(path)?;
    Ok(())
}

pub(super) struct Sleeping {
    pub session: Saved,
    focus: FocusHandle,
    launching: bool,
    pub armed: bool,
}

impl Sleeping {
    pub fn new(session: Saved, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        cx.on_focus(&focus, window, |this, window, cx| {
            if !this.armed || this.launching {
                return;
            }
            let id = cx.entity_id();
            window.defer(cx, move |window, cx| {
                if let Some(app) = window.root::<AgentiumApp>().flatten() {
                    app.update(cx, |app, cx| {
                        if let Some((_, _, item)) = find_item_location(&app.arenas, id, cx)
                            && let Some(tab) = item.act_as::<Sleeping>(cx)
                            && !tab.read(cx).launching
                        {
                            let task = app.wake(tab, None, window, cx);
                            report(task, window, cx);
                        }
                    });
                }
            });
        })
        .detach();
        Self {
            session,
            focus,
            launching: false,
            armed: false,
        }
    }
}

impl EventEmitter<()> for Sleeping {}
impl Focusable for Sleeping {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}
impl Render for Sleeping {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .track_focus(&self.focus)
            .child(Label::new(if self.launching {
                "Resuming…"
            } else {
                "Select this tab to resume"
            }))
    }
}
impl Item for Sleeping {
    type Event = ();
    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        self.session.title.clone().into()
    }
    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        Some(Icon::new(IconName::Clock).color(Color::Muted))
    }
}

fn report(task: Task<Result<()>>, window: &mut Window, cx: &mut Context<AgentiumApp>) {
    cx.spawn_in(window, async move |_, cx| {
        if let Err(error) = task.await {
            cx.update(|window, cx| {
                window.prompt(
                    PromptLevel::Critical,
                    "Could not resume session",
                    Some(&format!("{error:#}")),
                    &["OK"],
                    cx,
                )
            })?
            .await?;
        }
        anyhow::Ok(())
    })
    .detach_and_log_err(cx);
}

impl AgentiumApp {
    pub(super) fn snapshot_sessions(&self, cx: &App) -> Option<Store> {
        let mut store = self.saved_sessions.clone()?;
        for arena in &self.arenas {
            let arena = arena.read(cx);
            let Some(directory) = &arena.working_directory else {
                continue;
            };
            let mut saved = Vec::new();
            for pane in arena.center.panes() {
                for item in pane.read(cx).items() {
                    let session = if let Some(tab) = item.act_as::<Sleeping>(cx) {
                        tab.read(cx).session.clone()
                    } else {
                        let asker = if let Some(tab) = self
                            .session_state
                            .native_codex
                            .borrow()
                            .get(&item.item_id())
                        {
                            let Some(thread_id) = tab.saved_thread() else {
                                continue;
                            };
                            InboxAsker::Codex { thread_id }
                        } else if let Some(asker @ InboxAsker::ClaudeSession { .. }) =
                            self.inbox_asker(item.as_ref(), cx)
                        {
                            asker
                        } else {
                            continue;
                        };
                        Saved {
                            asker,
                            title: item.tab_content_text(0, cx).to_string(),
                        }
                    };
                    if !saved
                        .iter()
                        .any(|entry: &Saved| entry.asker == session.asker)
                    {
                        saved.push(session)
                    }
                }
            }
            if saved.is_empty() {
                store.remove(directory);
            } else {
                store.insert(directory.clone(), saved);
            }
        }
        Some(store)
    }

    pub(super) fn open_session(
        &mut self,
        asker: InboxAsker,
        directory: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.focus_session(&asker, window, cx) {
            return;
        }
        self.add_arena_with_path(directory.clone(), window, cx);
        if self.focus_session(&asker, window, cx) {
            return;
        }
        let Some(canonical) = directory.canonicalize().log_err() else {
            drop(window.prompt(
                PromptLevel::Critical,
                "Cannot open worktree",
                Some(&directory.display().to_string()),
                &["OK"],
                cx,
            ));
            return;
        };
        let Some(arena) = self
            .arenas
            .iter()
            .find(|arena| arena.read(cx).working_directory.as_ref() == Some(&canonical))
        else {
            return;
        };
        let launch = resume(arena, &asker, true, window, cx);
        let task = cx.spawn(async move |_, _| launch.await.map(|_| ()));
        report(task, window, cx);
    }

    pub(super) fn focus_session(
        &mut self,
        asker: &InboxAsker,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Some(task) = self.activate_session(asker, window, cx) {
            report(task, window, cx);
            return true;
        }
        false
    }

    pub(super) fn activate_session(
        &mut self,
        asker: &InboxAsker,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Task<Result<()>>> {
        let id = self
            .tab_for_asker(asker, cx)
            .map(|tab| tab.item.id())
            .or_else(|| {
                for arena in &self.arenas {
                    for pane in arena.read(cx).center.panes() {
                        for tab in pane.read(cx).items_of_type::<Sleeping>() {
                            if &tab.read(cx).session.asker == asker {
                                return Some(tab.entity_id());
                            }
                        }
                    }
                }
                None
            });
        if let Some(id) = id
            && let Some((arena, pane, item)) = find_item_location(&self.arenas, id, cx)
            && let Some(index) = self.arenas.iter().position(|candidate| candidate == &arena)
        {
            self.navigate_to_item(index, &pane, item.as_ref(), window, cx);
            return Some(match item.act_as::<Sleeping>(cx) {
                Some(tab) => self.wake(tab, None, window, cx),
                None => Task::ready(Ok(())),
            });
        }
        None
    }

    pub(super) fn wake(
        &mut self,
        tab: Entity<Sleeping>,
        delivery: Option<(String, bool)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let Some((arena, pane, _)) = find_item_location(&self.arenas, tab.entity_id(), cx) else {
            return Task::ready(Err(anyhow::anyhow!("Tab closed")));
        };
        if tab.read(cx).launching {
            return Task::ready(Err(anyhow::anyhow!("Session already resuming")));
        }
        let session = tab.update(cx, |tab, cx| {
            tab.launching = true;
            cx.notify();
            tab.session.clone()
        });
        let launch = resume(&arena, &session.asker, delivery.is_none(), window, cx);
        cx.spawn_in(window, async move |this, cx| {
            let id = match launch.await {
                Ok(id) => id,
                Err(error) => {
                    tab.update(cx, |tab, cx| {
                        tab.launching = false;
                        cx.notify()
                    });
                    return Err(error);
                }
            };
            this.update_in(cx, |app, window, cx| {
                let (_, target, item) =
                    find_item_location(&app.arenas, id, cx).context("Resumed tab closed")?;
                if pane.read(cx).index_for_item(&tab).is_none() {
                    target.update(cx, |pane, cx| {
                        pane.remove_item(id, false, false, window, cx)
                    });
                    anyhow::bail!("Session closed during resume");
                }
                pane.update(cx, |pane, cx| {
                    pane.remove_item(tab.entity_id(), false, false, window, cx)
                });
                if let Some(view) = item.act_as::<TerminalView>(cx) {
                    view.update(cx, |view, cx| {
                        view.set_custom_title(Some(session.title), cx)
                    });
                }
                anyhow::Ok(())
            })??;
            for _ in 0..300 {
                let receipt = this.update_in(cx, |app, window, cx| {
                    let (_, _, item) = find_item_location(&app.arenas, id, cx)
                        .context("Resumed tab closed before delivery")?;
                    let Some(asker) = app.inbox_asker(item.as_ref(), cx) else {
                        return anyhow::Ok(None);
                    };
                    ensure!(asker == session.asker, "Conversation changed during resume");
                    if let Some((text, submit)) = &delivery {
                        return app
                            .deliver_to_tab(item.as_ref(), text, *submit, false, window, cx)
                            .map(Some);
                    }
                    Ok(Some(Task::ready(Ok(()))))
                })??;
                if let Some(receipt) = receipt {
                    return receipt.await;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(100))
                    .await;
            }
            anyhow::bail!(
                "Session could not be verified after resume. Check the tab and the agent settings"
            )
        })
    }
}

pub(super) fn resume(
    arena: &Entity<Arena>,
    asker: &InboxAsker,
    focus: bool,
    window: &mut Window,
    cx: &mut App,
) -> Task<Result<EntityId>> {
    arena.update(cx, |arena, cx| match asker {
        InboxAsker::ClaudeSession { session_id } => {
            arena.resume_claude_session(session_id.clone(), focus, window, cx)
        }
        InboxAsker::Codex { thread_id } => {
            arena.start_codex(None, Some(*thread_id), focus, window, cx)
        }
        InboxAsker::CodexAcp { .. } => {
            Task::ready(Err(anyhow::anyhow!("Use the ACP conversation picker")))
        }
    })
}

struct HistoryEntry {
    session: Saved,
    directory: PathBuf,
    updated_at: i64,
    search: String,
}

impl HistoryEntry {
    fn new(session: Saved, directory: PathBuf, updated_at: i64) -> Self {
        let search = format!(
            "{} {} {} {:?}",
            session.provider(),
            session.title,
            directory.display(),
            session.asker
        )
        .to_lowercase();
        Self {
            session,
            directory,
            updated_at,
            search,
        }
    }
}

fn claude_entry(path: &Path) -> Result<Option<HistoryEntry>> {
    let Some(id) = path.file_stem().and_then(|name| name.to_str()) else {
        return Ok(None);
    };
    if id.parse::<uuid::Uuid>().is_err() {
        return Ok(None);
    }
    let file = std::fs::File::open(path)?;
    let updated_at = file
        .metadata()?
        .modified()?
        .duration_since(UNIX_EPOCH)?
        .as_secs() as i64;
    let mut directory = None;
    let mut title = None;
    for line in BufReader::new(file).lines() {
        let Ok(row) = serde_json::from_str::<serde_json::Value>(&line?) else {
            continue;
        };
        if row["isSidechain"] == true {
            continue;
        }
        if directory.is_none() {
            directory = row["cwd"].as_str().map(PathBuf::from);
        }
        if row["type"] == "custom-title" {
            title = row["customTitle"].as_str().map(str::to_owned);
        } else if title.is_none() && row["type"] == "user" && row["isMeta"] != true {
            let content = &row["message"]["content"];
            title = content
                .as_str()
                .or_else(|| {
                    content
                        .as_array()?
                        .iter()
                        .find_map(|block| block["text"].as_str())
                })
                .map(|text| text.chars().take(160).collect());
        }
        if directory.is_some() && title.is_some() {
            break;
        }
    }
    Ok(directory.map(|directory| {
        HistoryEntry::new(
            Saved {
                asker: InboxAsker::ClaudeSession {
                    session_id: id.to_owned(),
                },
                title: title.unwrap_or_else(|| id.to_owned()),
            },
            directory,
            updated_at,
        )
    }))
}

fn claude_history(root: &Path) -> Result<Vec<HistoryEntry>> {
    let mut sessions = Vec::new();
    if !root.try_exists()? {
        return Ok(sessions);
    }
    for project in root.read_dir()? {
        let project = project?;
        if !project.file_type()?.is_dir() {
            continue;
        }
        for file in project.path().read_dir()? {
            let path = file?.path();
            if path
                .extension()
                .is_some_and(|extension| extension == "jsonl")
                && let Some(Some(entry)) = claude_entry(&path).log_err()
            {
                sessions.push(entry)
            }
        }
    }
    Ok(sessions)
}

pub(super) struct History {
    picker: Entity<Picker<Delegate>>,
    _load: Task<()>,
    _subscription: Subscription,
    warning: Option<String>,
}

impl History {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        use settings::Settings as _;
        let picker = cx.new(|cx| {
            Picker::uniform_list(Delegate::default(), window, cx)
                .initial_width(rems(42.))
                .reopenable(false, cx)
        });
        let subscription =
            cx.subscribe(&picker, |_, _, _: &DismissEvent, cx| cx.emit(DismissEvent));
        let environment = terminal::terminal_settings::TerminalSettings::get(None, cx)
            .env
            .clone();
        let login = cx
            .try_global::<crate::codex_acp_view::LoginEnvironmentReady>()
            .cloned();
        let load = cx.spawn_in(window, async move |this, cx| {
            let claude = cx.background_spawn(async {
                claude_history(&util::paths::home_dir().join(".claude/projects"))
            });
            if let Some(login) = login {
                login.0.await.log_err();
            }
            let codex = cx.background_spawn(async move {
                codex_native::Client::connect(util::paths::home_dir(), environment)
                    .await?
                    .sessions()
                    .await
            });
            let mut warnings = Vec::new();
            let mut entries = claude.await.unwrap_or_else(|error| {
                warnings.push(format!("Claude: {error:#}"));
                Vec::new()
            });
            match codex.await {
                Ok(sessions) => entries.extend(sessions.into_iter().map(|session| {
                    HistoryEntry::new(
                        Saved {
                            asker: InboxAsker::Codex {
                                thread_id: session.id,
                            },
                            title: session.name.unwrap_or(session.preview),
                        },
                        session.cwd,
                        session.updated_at,
                    )
                })),
                Err(error) => warnings.push(format!("Codex: {error:#}")),
            }
            entries.sort_by_key(|entry| std::cmp::Reverse(entry.updated_at));
            this.update_in(cx, |this, window, cx| {
                this.warning = (!warnings.is_empty()).then(|| warnings.join("\n"));
                this.picker.update(cx, |picker, cx| {
                    picker.delegate.entries = Some(entries);
                    picker.update_matches(picker.query(cx), window, cx);
                    cx.notify();
                });
                cx.notify();
            })
            .log_err();
        });
        Self {
            picker,
            _subscription: subscription,
            _load: load,
            warning: None,
        }
    }
}

impl ModalView for History {}
impl EventEmitter<DismissEvent> for History {}
impl Focusable for History {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}
impl Render for History {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .w(rems(42.))
            .child(self.picker.clone())
            .when_some(self.warning.clone(), |view, warning| {
                view.child(Label::new(warning).color(Color::Warning))
            })
    }
}

#[derive(Default)]
struct Delegate {
    entries: Option<Vec<HistoryEntry>>,
    matches: Vec<usize>,
    selected: usize,
}

impl PickerDelegate for Delegate {
    type ListItem = ListItem;
    fn name() -> &'static str {
        "Resume agent session"
    }
    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> Arc<str> {
        "Search Claude and Codex sessions, IDs or worktrees…".into()
    }
    fn match_count(&self) -> usize {
        self.matches.len()
    }
    fn selected_index(&self) -> usize {
        self.selected
    }
    fn set_selected_index(&mut self, index: usize, _: &mut Window, _: &mut Context<Picker<Self>>) {
        self.selected = index
    }
    fn update_matches(
        &mut self,
        query: String,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let query = query.to_lowercase();
        self.matches = self
            .entries
            .iter()
            .flatten()
            .enumerate()
            .filter(|(_, entry)| {
                query
                    .split_whitespace()
                    .all(|word| entry.search.contains(word))
            })
            .map(|(index, _)| index)
            .collect();
        self.selected = self.selected.min(self.matches.len().saturating_sub(1));
        cx.notify();
        Task::ready(())
    }
    fn no_matches_text(&self, _: &mut Window, _: &mut App) -> Option<SharedString> {
        Some(
            if self.entries.is_some() {
                "No matching sessions"
            } else {
                "Loading sessions…"
            }
            .into(),
        )
    }
    fn render_match(
        &self,
        index: usize,
        selected: bool,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Option<ListItem> {
        let entry = self.entries.as_ref()?.get(*self.matches.get(index)?)?;
        let time = chrono::DateTime::from_timestamp(entry.updated_at, 0)
            .map(|time| {
                time.with_timezone(&chrono::Local)
                    .format("%Y-%m-%d %H:%M")
                    .to_string()
            })
            .unwrap_or_default();
        let title = entry.session.title.lines().next().unwrap_or_default();
        Some(
            ListItem::new(index)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .child(
                    v_flex()
                        .overflow_hidden()
                        .child(
                            Label::new(format!("{}  {title}", entry.session.provider())).truncate(),
                        )
                        .child(
                            Label::new(format!("{time}  {}", entry.directory.display()))
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .truncate(),
                        ),
                ),
        )
    }
    fn dismissed(&mut self, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        cx.emit(DismissEvent)
    }
    fn confirm(&mut self, _: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some(entry) = self
            .matches
            .get(self.selected)
            .and_then(|index| self.entries.as_ref()?.get(*index))
        else {
            return;
        };
        let asker = entry.session.asker.clone();
        let directory = entry.directory.clone();
        cx.emit(DismissEvent);
        window.defer(cx, move |window, cx| {
            let Some(app) = window.root::<AgentiumApp>().flatten() else {
                return;
            };
            app.update(cx, |app, cx| {
                app.open_session(asker, directory, window, cx);
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sessions_round_trip_without_transcripts_and_corrupt_store_is_rejected() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("tabs.json");
        assert!(load(&path)?.is_empty());
        let directory = PathBuf::from("/project");
        let thread_id = uuid::Uuid::new_v4();
        let sessions = vec![
            Saved {
                title: "Review".into(),
                asker: InboxAsker::Codex { thread_id },
            },
            Saved {
                title: "Build".into(),
                asker: InboxAsker::ClaudeSession {
                    session_id: "claude-id".into(),
                },
            },
        ];
        save(&path, &Store::from([(directory.clone(), sessions.clone())]))?;
        let loaded = load(&path)?;
        let tabs = loaded.get(&directory).context("missing worktree")?;
        assert_eq!(tabs.len(), sessions.len());
        for (before, after) in sessions.iter().zip(tabs) {
            assert_eq!(before.title, after.title);
            assert_eq!(before.asker, after.asker);
        }
        std::fs::write(&path, b"invalid")?;
        assert!(load(&path).is_err());
        Ok(())
    }

    #[test]
    fn claude_history_uses_the_recorded_worktree_and_skips_tool_output() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let project = temp.path().join("-not-a-path");
        std::fs::create_dir(&project)?;
        let id = uuid::Uuid::new_v4();
        std::fs::write(
            project.join(format!("{id}.jsonl")),
            concat!(
                "invalid\n",
                "{\"cwd\":\"/work/tree\",\"type\":\"user\",\"message\":{\"content\":[{\"type\":\"tool_result\",\"content\":\"ignore\"}]}}\n",
                "{\"type\":\"user\",\"message\":{\"content\":\"本題\"}}\n"
            ),
        )?;
        let entries = claude_history(temp.path())?;
        let entry = entries.first().context("missing Claude history")?;
        assert_eq!(entry.directory, Path::new("/work/tree"));
        assert_eq!(entry.session.title, "本題");
        assert!(entry.search.contains(&id.to_string()));
        Ok(())
    }
}
