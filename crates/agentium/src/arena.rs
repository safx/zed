use std::cell::RefCell;
use std::cmp;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{prelude::*, *};
use markdown_preview::markdown_preview_view::{MarkdownPreviewMode, MarkdownPreviewView};
use markdown_preview::{OpenPreview, OpenPreviewToTheSide};
use project::{Project, ProjectPath, WorktreeId};
use search::ProjectSearchView;
use search::project_search::{ProjectSearch, ProjectSearchBar};
use task::Shell;
use terminal::{Event as TerminalEvent, TaskStatus, Terminal};
use terminal_view::TerminalView;
use ui::{ActiveTheme, ContextMenu, Indicator, PopoverMenu, Tooltip, prelude::*};
use util::ResultExt as _;
use workspace::pane::render_item_indicator;
use workspace::{
    ActivateNextPane, ActivatePane, ActivatePaneDown, ActivatePaneLeft, ActivatePaneRight,
    ActivatePaneUp, ActivatePreviousPane, DeploySearch, DraggedTab, LeaderDecoration,
    MoveItemToPane, MoveItemToPaneInDirection, MovePaneDown, MovePaneLeft, MovePaneRight,
    MovePaneUp, NewTerminal, Pane, PaneGroup, PaneLeaderDecorator, Save, SaveAs, SaveIntent,
    SaveWithoutFormat, SplitDirection, SplitDown, SplitLeft, SplitMode, SplitRight, SplitUp,
    SwapPaneDown, SwapPaneLeft, SwapPaneRight, SwapPaneUp, ToggleFileFinder, ToggleZoom, Workspace,
    move_active_item, pane,
};

use crate::{
    NewBranchDiff, NewClaudeCode, NewCodex, NewCodexAcp, NewDiffView, NewFileBrowser, NewGitGraph,
    NewGitStatus, NewProjectSearch, OpenNewItemMenu, OpenSplitMenu, PaneContentType, ResumeAgentSession,
    ResumeCodexConversation,
    codex_acp_persistence::{SavedCodexTab, validate_title},
    codex_acp_view::CodexAcpView,
    file_browser_view::FileBrowserView,
    git_status_view::GitStatusView,
    questionnaire_view::{OpenAsText, QuestionnaireView},
    svg_view::SvgView,
};

pub(crate) enum ArenaEvent {
    CodexTabsChanged,
    CodexLimits(crate::codex_native::Limits),
    CodexSessionChanged,
    CodexStopped {
        thread_id: uuid::Uuid,
        persisted: bool,
    },
    /// The active pane or a pane's active item changed.
    ActiveItemChanged,
    TerminalKeyInput { shell_pid: u32 },
    /// The agent state read from the terminal title changed.
    TerminalTitleState { item_id: EntityId, shell_pid: u32, state: TitleState },
}

/// Agent state read from a terminal's OSC 0 title.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum TitleState {
    /// Title cleared. Codex clears its title on exit.
    Empty,
    Idle,
    Busy,
    ActionRequired,
}

// Codex spins the title for about a second while its MCP servers start, before
// any prompt was sent. Reporting Busy only after it persisted this long keeps a
// freshly opened Codex tab from flashing green and then landing on Completed.
// ponytail: fixed hold; read Codex's `run-state` title words if startup ever
// exceeds it.
const TITLE_BUSY_HOLD: Duration = Duration::from_secs(2);

/// Watches a terminal's OSC 0 title for an agent's busy spinner.
struct TitleWatch {
    shell_pid: u32,
    state: TitleState,
    busy_since: Option<Instant>,
    _subscription: Subscription,
}

pub(crate) struct Arena {
    pub(crate) id: usize,
    pub(crate) name: String,
    pub(crate) working_directory: Option<PathBuf>,
    pub(crate) active_pane: Entity<Pane>,
    pub(crate) center: PaneGroup,
    pub(crate) zoomed_pane: Option<AnyWeakView>,
    pub(crate) workspace: WeakEntity<Workspace>,
    pub(crate) project: Entity<Project>,
    pub(crate) session_state: crate::SharedSessionState,
    terminal_title_watches: HashMap<EntityId, TitleWatch>,
    codex_tab_subscriptions: HashMap<EntityId, Subscription>,
}

fn agent_tab_title(
    title: Option<String>,
    titles: &HashSet<String>,
    base: &str,
) -> anyhow::Result<String> {
    if let Some(title) = title {
        validate_title(&title)?;
        anyhow::ensure!(
            !titles.contains(&title),
            "A tab titled {title:?} already exists"
        );
        return Ok(title);
    }
    let mut title = base.to_owned();
    let mut number = 2;
    while titles.contains(&title) {
        title = format!("{base} {number}");
        number += 1;
    }
    Ok(title)
}

impl Arena {
    pub(crate) fn validate_tab_title(
        &self,
        item_id: EntityId,
        title: &str,
        cx: &App,
    ) -> anyhow::Result<()> {
        validate_title(title)?;
        for pane in self.center.panes() {
            for item in pane.read(cx).items() {
                if item.item_id() != item_id {
                    anyhow::ensure!(
                        item.tab_content_text(0, cx).as_ref() != title,
                        "A tab titled {title:?} already exists"
                    );
                }
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn test_empty(
        name: String,
        project: Entity<Project>,
        working_directory: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let workspace = WeakEntity::new_invalid();
        let session_state = crate::SharedSessionState::new();
        let pane = new_agentium_pane(
            workspace.clone(),
            project.clone(),
            session_state.clone(),
            window,
            cx,
        );
        Self {
            id: 0,
            name,
            working_directory: Some(working_directory),
            active_pane: pane.clone(),
            center: PaneGroup::new(pane),
            zoomed_pane: None,
            workspace,
            project,
            session_state,
            terminal_title_watches: HashMap::new(),
            codex_tab_subscriptions: HashMap::new(),
        }
    }

    pub(crate) fn resume_codex_tab(
        &mut self,
        session_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let titles = self
            .center
            .panes()
            .iter()
            .flat_map(|pane| {
                pane.read(cx)
                    .items()
                    .map(|item| item.tab_content_text(0, cx).to_string())
                    .collect::<Vec<_>>()
            })
            .collect();
        let saved = SavedCodexTab {
            id: uuid::Uuid::new_v4(),
            title: agent_tab_title(None, &titles, "Codex ACP")?,
            session_id,
        };
        self.add_codex_acp(None, Some(saved), window, cx)
    }

    pub(crate) fn add_codex_acp(
        &mut self,
        title: Option<String>,
        saved: Option<SavedCodexTab>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let titles: HashSet<String> = self
            .center
            .panes()
            .iter()
            .flat_map(|pane| {
                pane.read(cx)
                    .items()
                    .map(|item| item.tab_content_text(0, cx).to_string())
                    .collect::<Vec<_>>()
            })
            .collect();
        let title = if let Some(saved) = &saved {
            saved.title.clone()
        } else {
            agent_tab_title(title, &titles, "Codex ACP")?
        };
        self.activate_context(cx);
        let arena = cx.weak_entity();
        let view = cx.new(|cx| {
            let mut view = crate::codex_acp_view::CodexAcpView::new(
                self.project.clone(),
                self.workspace.clone(),
                self.working_directory.clone(),
                title,
                saved,
                window,
                cx,
            );
            view.set_arena(arena);
            view
        });
        self.active_pane.update(cx, |pane, cx| {
            pane.add_item(Box::new(view), true, true, None, window, cx);
        });
        Ok(())
    }

    pub(crate) fn codex_tabs(&self, cx: &App) -> Vec<SavedCodexTab> {
        self.center
            .panes()
            .iter()
            .flat_map(|pane| {
                pane.read(cx)
                    .items_of_type::<CodexAcpView>()
                    .filter_map(|view| view.read(cx).saved_tab())
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    fn observe_codex_tabs(&mut self, cx: &mut Context<Self>) {
        let views: Vec<_> = self
            .center
            .panes()
            .iter()
            .flat_map(|pane| {
                pane.read(cx)
                    .items_of_type::<CodexAcpView>()
                    .collect::<Vec<_>>()
            })
            .collect();
        self.codex_tab_subscriptions
            .retain(|id, _| views.iter().any(|view| view.entity_id() == *id));
        for view in views {
            self.codex_tab_subscriptions
                .entry(view.entity_id())
                .or_insert_with(|| {
                    cx.observe(&view, |_, _, cx| cx.emit(ArenaEvent::CodexTabsChanged))
                });
        }
        cx.emit(ArenaEvent::CodexTabsChanged);
    }

    pub(crate) fn new(
        id: usize,
        name: String,
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        working_directory: Option<PathBuf>,
        session_state: crate::SharedSessionState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let pane = new_agentium_pane(
            workspace.clone(),
            project.clone(),
            session_state.clone(),
            window,
            cx,
        );
        let center = PaneGroup::new(pane.clone());

        let terminal_task = project.update(cx, |project, cx| {
            project.create_terminal_shell(working_directory.clone(), cx)
        });
        let workspace_weak = workspace.clone();
        let project_weak = project.downgrade();
        let active_pane = pane.clone();
        let pids_for_terminal = session_state.ready_shell_pids.clone();
        cx.spawn_in(window, async move |_this, cx| {
            let terminal = terminal_task.await;
            // The first restored item briefly receives focus while the arena's
            // initial shell is starting. That focus isn't a request to resume.
            active_pane.update(cx, |pane, cx| {
                let tabs = pane
                    .items_of_type::<crate::agent_sessions::Sleeping>()
                    .collect::<Vec<_>>();
                for tab in tabs {
                    tab.update(cx, |tab, _| tab.armed = true);
                }
            });
            let terminal = terminal?;
            cx.update(|window, cx| {
                add_terminal_view_to_pane(
                    terminal,
                    workspace_weak,
                    project_weak,
                    pids_for_terminal,
                    &active_pane,
                    true,
                    window,
                    cx,
                );
            })?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);

        Self {
            id,
            name,
            working_directory,
            active_pane: pane,
            center,
            zoomed_pane: None,
            workspace,
            project,
            session_state,
            terminal_title_watches: HashMap::new(),
            codex_tab_subscriptions: HashMap::new(),
        }
    }

    pub(crate) fn worktree_id(&self, cx: &App) -> Option<WorktreeId> {
        let working_directory = self.working_directory.as_ref()?;
        self.project.read(cx).visible_worktrees(cx).find_map(|wt| {
            let wt = wt.read(cx);
            if wt.abs_path().as_ref() == working_directory.as_path() {
                Some(wt.id())
            } else {
                None
            }
        })
    }

    pub(crate) fn activate_context(&self, cx: &mut App) {
        let worktree_id = self.worktree_id(cx);

        let git_store = self.project.read(cx).git_store().clone();
        if let Some(worktree_id) = worktree_id {
            let project_path = ProjectPath {
                worktree_id,
                path: Arc::from(util::rel_path::RelPath::empty()),
            };
            git_store.update(cx, |git_store, cx| {
                git_store.set_active_repo_for_path(&project_path, cx);
            });
        } else {
            git_store.update(cx, |git_store, cx| {
                git_store.clear_active_repository(cx);
            });
        }
    }

    pub(crate) fn add_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let terminal_task = self.project.update(cx, |project, cx| {
            project.create_terminal_shell(self.working_directory.clone(), cx)
        });
        let workspace_weak = self.workspace.clone();
        let project_weak = self.project.downgrade();
        let active_pane = self.active_pane.clone();
        let pids = self.session_state.ready_shell_pids.clone();

        cx.spawn_in(window, async move |_this, cx| {
            let terminal = terminal_task.await?;
            cx.update(|window, cx| {
                add_terminal_view_to_pane(
                    terminal,
                    workspace_weak,
                    project_weak,
                    pids,
                    &active_pane,
                    true,
                    window,
                    cx,
                );
            })?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    pub(crate) fn add_codex(
        &mut self,
        title: Option<String>,
        resume: Option<uuid::Uuid>,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let launch = self.start_codex(title, resume, focus, window, cx);
        cx.spawn_in(window, async move |_, cx| {
            if let Err(error) = launch.await {
                cx.update(|window, cx| {
                    window.prompt(
                        PromptLevel::Critical,
                        "Could not open Codex",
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

    pub(crate) fn start_codex(
        &mut self,
        title: Option<String>,
        resume: Option<uuid::Uuid>,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<EntityId>> {
        use anyhow::Context as _;
        use settings::Settings as _;
        use terminal::terminal_settings::TerminalSettings;

        let Some(directory) = self.working_directory.clone() else {
            return Task::ready(Err(anyhow::anyhow!("The arena has no working directory")));
        };
        let location = self
            .worktree_id(cx)
            .map(|worktree_id| settings::SettingsLocation {
                worktree_id,
                path: util::rel_path::RelPath::empty(),
            });
        let terminal_env = TerminalSettings::get(location, cx).env.clone();
        let profile = crate::codex_native::permission_profile(cx);
        let login = cx
            .try_global::<crate::codex_acp_view::LoginEnvironmentReady>()
            .cloned();
        let project = self.project.clone();
        let workspace = self.workspace.clone();
        let pane = self.active_pane.downgrade();

        cx.spawn_in(window, async move |arena, cx| {
            if let Some(login) = login {
                login
                    .0
                    .await
                    .context("Login shell environment loading was cancelled")?;
            }
            let environment = project.read_with(cx, |project, _| project.environment().clone());
            let mut environment = environment
                .update(cx, |environment, cx| {
                    environment.local_directory_environment(
                        &Shell::System,
                        Arc::from(directory.as_path()),
                        cx,
                    )
                })
                .await
                .unwrap_or_default();
            environment.extend(terminal_env);
            let launch = cx
                .background_spawn({
                    let directory = directory.clone();
                    async move { crate::codex_native::Launch::start(&directory, environment).await }
                })
                .await?;
            let mut args = vec![
                "--remote".to_string(),
                launch.endpoint.clone(),
                "-C".into(),
                directory.to_string_lossy().into_owned(),
            ];
            if let Some(id) = resume {
                args.extend(["resume".into(), id.to_string()]);
            }
            let shell = Shell::WithArguments {
                program: "codex".into(),
                args,
                title_override: Some("Codex".into()),
            };
            let terminal = project
                .update(cx, |project, cx| {
                    project.create_terminal_with_shell(Some(directory), shell, cx)
                })
                .await?;
            arena.update_in(cx, |arena, window, cx| {
                let pane = pane.upgrade().context("The target pane was closed")?;
                let titles = arena
                    .center
                    .panes()
                    .iter()
                    .flat_map(|pane| {
                        pane.read(cx)
                            .items()
                            .map(|item| item.tab_content_text(0, cx).to_string())
                            .collect::<Vec<_>>()
                    })
                    .collect();
                let title = agent_tab_title(title, &titles, "Codex")?;
                let pid = terminal
                    .read(cx)
                    .pid_getter()
                    .context("Codex terminal did not start")?
                    .fallback_pid()
                    .as_u32();
                let tabs = arena.session_state.native_codex.clone();
                let view = cx.new(|cx| {
                    let mut view = TerminalView::new(
                        terminal,
                        workspace,
                        None,
                        project.downgrade(),
                        window,
                        cx,
                    );
                    view.set_custom_title(Some(title), cx);
                    view.set_prompt_waiting_pids(arena.session_state.ready_shell_pids.clone());
                    let id = cx.entity_id();
                    let tabs = Rc::downgrade(&tabs);
                    cx.on_release(move |_, _| {
                        if let Some(tabs) = tabs.upgrade() {
                            tabs.borrow_mut().remove(&id);
                        }
                    })
                    .detach();
                    view
                });
                let item_id = view.entity_id();
                let (tab, events) = launch.attach(profile, cx);
                tabs.borrow_mut().insert(item_id, tab);
                pane.update(cx, |pane, cx| {
                    pane.add_item(Box::new(view), true, focus, None, window, cx);
                });
                cx.spawn_in(window, async move |arena, cx| {
                    let mut last = None;
                    while let Ok(event) = events.recv().await {
                        arena.update_in(cx, |arena, window, cx| {
                            if !arena
                                .session_state
                                .native_codex
                                .borrow()
                                .contains_key(&item_id)
                            {
                                return;
                            }
                            match event {
                                crate::codex_native::Event::Limits(limits) => {
                                    cx.emit(ArenaEvent::CodexLimits(limits))
                                }
                                crate::codex_native::Event::State(state) => {
                                    if let Some(id) = state.thread_id {
                                        if let Some((thread_id, persisted)) = last
                                            && thread_id != id
                                        {
                                            cx.emit(ArenaEvent::CodexStopped {
                                                thread_id,
                                                persisted,
                                            });
                                        }
                                        if last != Some((id, state.persisted)) {
                                            last = Some((id, state.persisted));
                                            cx.emit(ArenaEvent::CodexSessionChanged);
                                        }
                                    }
                                    cx.emit(ArenaEvent::TerminalTitleState {
                                        item_id,
                                        shell_pid: pid,
                                        state: state.status.unwrap_or(TitleState::Empty),
                                    });
                                    cx.emit(ArenaEvent::ActiveItemChanged);
                                }
                                crate::codex_native::Event::Error(detail) => {
                                    drop(window.prompt(
                                        PromptLevel::Critical,
                                        "Codex",
                                        Some(&detail),
                                        &["OK"],
                                        cx,
                                    ));
                                }
                            }
                        })?;
                    }
                    arena.update(cx, |_, cx| {
                        cx.emit(ArenaEvent::TerminalTitleState {
                            item_id,
                            shell_pid: pid,
                            state: TitleState::Empty,
                        });
                        if let Some((thread_id, persisted)) = last {
                            cx.emit(ArenaEvent::CodexStopped {
                                thread_id,
                                persisted,
                            });
                        }
                    })
                })
                .detach_and_log_err(cx);
                anyhow::Ok(item_id)
            })?
        })
    }

    pub(crate) fn add_claude_code(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.start_claude_code(window, cx).detach_and_log_err(cx);
    }

    /// Starts a fresh Claude Code tab and resolves to its item id, so a
    /// caller can watch for the session the hooks will report for it.
    pub(crate) fn start_claude_code(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<EntityId>> {
        let shell = Shell::WithArguments {
            program: "claude".to_string(),
            args: vec![],
            title_override: Some("Claude Code".to_string()),
        };
        let terminal_task = self.project.update(cx, |project, cx| {
            project.create_terminal_with_shell(self.working_directory.clone(), shell, cx)
        });
        let workspace_weak = self.workspace.clone();
        let project_weak = self.project.downgrade();
        let active_pane = self.active_pane.clone();
        let pids = self.session_state.ready_shell_pids.clone();

        cx.spawn_in(window, async move |_this, cx| {
            let terminal = terminal_task.await?;
            cx.update(|window, cx| {
                add_terminal_view_to_pane(
                    terminal,
                    workspace_weak,
                    project_weak,
                    pids,
                    &active_pane,
                    true,
                    window,
                    cx,
                )
            })
        })
    }

    fn save_active_item(
        &self,
        save_intent: SaveIntent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let project = self.project.clone();
        let pane = self.active_pane.clone();
        let item = self.active_pane.read(cx).active_item();
        cx.spawn_in(window, async move |_this, cx| {
            if let Some(item) = item {
                Pane::save_item(project, pane, item.as_ref(), save_intent, cx)
                    .await
                    .map(|_| ())?;
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    pub(crate) fn add_diff_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.activate_context(cx);
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let project_diff = cx.new(|cx| {
            git_ui::project_diff::ProjectDiff::new(self.project.clone(), workspace, window, cx)
        });
        self.active_pane.update(cx, |pane, cx| {
            pane.add_item(Box::new(project_diff), true, true, None, window, cx);
        });
    }

    pub(crate) fn add_branch_diff(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.activate_context(cx);
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let project = self.project.clone();
        let active_pane = self.active_pane.clone();
        cx.spawn_in(window, async move |_this, cx| {
            let project_diff = cx
                .update(|window, cx| {
                    git_ui::branch_diff::BranchDiff::new_with_default_branch(
                        project, workspace, window, cx,
                    )
                })?
                .await?;
            cx.update(|window, cx| {
                active_pane.update(cx, |pane, cx| {
                    pane.add_item(Box::new(project_diff), true, true, None, window, cx);
                });
            })?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn new_project_search(&self, cx: &mut Context<Self>) -> Entity<ProjectSearch> {
        let worktree_id = self.worktree_id(cx);
        cx.new(|cx| match worktree_id {
            Some(id) => {
                ProjectSearch::new_scoped(self.project.clone(), self.workspace.clone(), id, cx)
            }
            None => ProjectSearch::new(self.project.clone(), self.workspace.clone(), cx),
        })
    }

    fn deploy_project_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for pane in self.center.panes() {
            let found = pane.read(cx).items_of_type::<ProjectSearchView>().next();
            if let Some(search_view) = found {
                let entity_id = search_view.entity_id();
                self.active_pane = pane.clone();
                pane.update(cx, |pane, cx| {
                    let index = pane
                        .items()
                        .position(|item| item.item_id() == entity_id);
                    if let Some(index) = index {
                        pane.activate_item(index, true, true, window, cx);
                    }
                });
                search_view.update(cx, |view, cx| {
                    view.focus_query_editor(window, cx);
                });
                return;
            }
        }
        self.add_project_search(window, cx);
    }

    pub(crate) fn add_project_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.activate_context(cx);
        let project_search = self.new_project_search(cx);
        let workspace_weak = self.workspace.clone();
        let view =
            cx.new(|cx| ProjectSearchView::new(workspace_weak, project_search, window, cx, None));
        view.update(cx, |view, cx| {
            view.focus_query_editor(window, cx);
        });
        self.active_pane.update(cx, |pane, cx| {
            pane.add_item(Box::new(view), true, true, None, window, cx);
        });
    }

    pub(crate) fn add_git_status(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.activate_context(cx);
        let view =
            cx.new(|cx| GitStatusView::new(self.project.clone(), self.workspace.clone(), cx));
        self.active_pane.update(cx, |pane, cx| {
            pane.add_item(Box::new(view), true, true, None, window, cx);
        });
    }

    pub(crate) fn add_file_browser(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.activate_context(cx);
        let worktree_id = self.worktree_id(cx);
        let view = cx.new(|cx| {
            FileBrowserView::new(
                self.project.clone(),
                self.workspace.clone(),
                worktree_id,
                cx,
            )
        });
        self.active_pane.update(cx, |pane, cx| {
            pane.add_item(Box::new(view), true, true, None, window, cx);
        });
    }

    fn find_repository(
        &self,
        cx: &App,
    ) -> Option<(project::git_store::RepositoryId, Arc<std::path::Path>)> {
        let working_dir = self.working_directory.as_ref()?;
        let git_store = self.project.read(cx).git_store().read(cx);
        git_store
            .repositories()
            .iter()
            .filter_map(|(id, repo)| {
                let repo = repo.read(cx);
                let repo_path = &repo.work_directory_abs_path;
                if working_dir.starts_with(repo_path.as_ref()) {
                    Some((*id, repo_path.clone()))
                } else {
                    None
                }
            })
            .max_by_key(|(_, path)| path.clone())
    }

    pub(crate) fn add_git_graph(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.activate_context(cx);
        let Some((repo_id, _)) = self.find_repository(cx) else {
            return;
        };
        let git_store = self.project.read(cx).git_store().clone();
        let view = cx.new(|cx| {
            git_ui::git_graph::GitGraph::new(
                repo_id,
                git_store,
                self.workspace.clone(),
                None,
                window,
                cx,
            )
        });
        self.active_pane.update(cx, |pane, cx| {
            pane.add_item(Box::new(view), true, true, None, window, cx);
        });
    }

    /// `focus` is honored by terminal tabs only; every other view focuses itself.
    pub(crate) fn add_tab(
        &mut self,
        content_type: PaneContentType,
        title: Option<String>,
        command: Vec<String>,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<Task<anyhow::Result<()>>> {
        match content_type {
            PaneContentType::Codex { resume } => {
                anyhow::ensure!(
                    command.is_empty(),
                    "Codex tabs do not accept a terminal command"
                );
                if let Some(title) = title.as_deref() {
                    validate_title(title)?;
                    anyhow::ensure!(
                        !self.center.panes().iter().any(|pane| pane
                            .read(cx)
                            .items()
                            .any(|item| item.tab_content_text(0, cx).as_ref() == title)),
                        "A tab titled {title:?} already exists"
                    );
                }
                let launch = self.start_codex(title, resume, focus, window, cx);
                return Ok(cx.spawn(async move |arena, cx| {
                    let id = launch.await?;
                    for _ in 0..300 {
                        let state = arena
                            .read_with(cx, |arena, _| {
                                arena
                                    .session_state
                                    .native_codex
                                    .borrow()
                                    .get(&id)
                                    .map(|tab| tab.state())
                            })?
                            .ok_or_else(|| anyhow::anyhow!("Codex closed during startup"))?;
                        if let Some(thread_id) = state.thread_id {
                            anyhow::ensure!(
                                resume.is_none_or(|expected| expected == thread_id),
                                "Codex opened a different thread"
                            );
                            return Ok(());
                        }
                        cx.background_executor()
                            .timer(Duration::from_millis(100))
                            .await;
                    }
                    anyhow::bail!(
                        "No writable Codex conversation was reported. Check the Codex tab"
                    )
                }));
            }
            PaneContentType::CodexAcp => {
                anyhow::ensure!(
                    command.is_empty(),
                    "ACP tabs do not accept a terminal command"
                );
                self.add_codex_acp(title, None, window, cx)?;
            }
            PaneContentType::Terminal => {
                let terminal_task = if command.is_empty() {
                    self.project.update(cx, |project, cx| {
                        project.create_terminal_shell(self.working_directory.clone(), cx)
                    })
                } else {
                    let program = command[0].clone();
                    let args = command[1..].to_vec();
                    let shell = Shell::WithArguments {
                        program,
                        args,
                        title_override: title,
                    };
                    self.project.update(cx, |project, cx| {
                        project.create_terminal_with_shell(
                            self.working_directory.clone(),
                            shell,
                            cx,
                        )
                    })
                };
                let workspace_weak = self.workspace.clone();
                let project_weak = self.project.downgrade();
                let active_pane = self.active_pane.clone();
                let pids = self.session_state.ready_shell_pids.clone();
                cx.spawn_in(window, async move |_this, cx| {
                    let terminal = terminal_task.await?;
                    cx.update(|window, cx| {
                        add_terminal_view_to_pane(
                            terminal,
                            workspace_weak,
                            project_weak,
                            pids,
                            &active_pane,
                            focus,
                            window,
                            cx,
                        );
                    })?;
                    anyhow::Ok(())
                })
                .detach_and_log_err(cx);
            }
            PaneContentType::Diff => {
                self.add_diff_view(window, cx);
            }
            PaneContentType::BranchDiff => {
                self.add_branch_diff(window, cx);
            }
            PaneContentType::GitStatus => {
                self.add_git_status(window, cx);
            }
            PaneContentType::ProjectSearch => {
                self.add_project_search(window, cx);
            }
            PaneContentType::FileBrowser => {
                self.add_file_browser(window, cx);
            }
            PaneContentType::GitGraph => {
                self.add_git_graph(window, cx);
            }
        }
        Ok(Task::ready(Ok(())))
    }

    pub(crate) fn split_active_pane(
        &mut self,
        direction: SplitDirection,
        content_type: PaneContentType,
        keep_focus: bool,
        command: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match content_type {
            PaneContentType::Codex { .. } => log::error!("Use tab new to start Codex"),
            PaneContentType::CodexAcp => {
                log::error!("Codex ACP tabs do not support pane split");
            }
            PaneContentType::Terminal => {
                self.split_with_terminal(direction, keep_focus, command, window, cx);
            }
            PaneContentType::Diff => {
                self.activate_context(cx);
                let Some(workspace) = self.workspace.upgrade() else {
                    return;
                };
                let item = cx.new(|cx| {
                    git_ui::project_diff::ProjectDiff::new(
                        self.project.clone(),
                        workspace,
                        window,
                        cx,
                    )
                });
                self.split_with_item(Box::new(item), direction, keep_focus, window, cx);
            }
            PaneContentType::BranchDiff => {
                self.activate_context(cx);
                self.split_with_branch_diff(direction, keep_focus, window, cx);
            }
            PaneContentType::GitStatus => {
                self.activate_context(cx);
                let item = cx
                    .new(|cx| GitStatusView::new(self.project.clone(), self.workspace.clone(), cx));
                self.split_with_item(Box::new(item), direction, keep_focus, window, cx);
            }
            PaneContentType::ProjectSearch => {
                self.activate_context(cx);
                let project_search = self.new_project_search(cx);
                let workspace_weak = self.workspace.clone();
                let item = cx.new(|cx| {
                    ProjectSearchView::new(workspace_weak, project_search, window, cx, None)
                });
                self.split_with_item(Box::new(item), direction, keep_focus, window, cx);
            }
            PaneContentType::FileBrowser => {
                self.activate_context(cx);
                let worktree_id = self.worktree_id(cx);
                let item = cx.new(|cx| {
                    FileBrowserView::new(
                        self.project.clone(),
                        self.workspace.clone(),
                        worktree_id,
                        cx,
                    )
                });
                self.split_with_item(Box::new(item), direction, keep_focus, window, cx);
            }
            PaneContentType::GitGraph => {
                self.activate_context(cx);
                let Some((repo_id, _)) = self.find_repository(cx) else {
                    return;
                };
                let git_store = self.project.read(cx).git_store().clone();
                let item = cx.new(|cx| {
                    git_ui::git_graph::GitGraph::new(
                        repo_id,
                        git_store,
                        self.workspace.clone(),
                        None,
                        window,
                        cx,
                    )
                });
                self.split_with_item(Box::new(item), direction, keep_focus, window, cx);
            }
        }
    }

    fn split_with_item(
        &mut self,
        item: Box<dyn workspace::ItemHandle>,
        direction: SplitDirection,
        keep_focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let active_pane = self.active_pane.clone();
        let new_pane = self.split_pane_with_item(&active_pane, item, direction, window, cx);
        if !keep_focus {
            window.focus(&new_pane.focus_handle(cx), cx);
        }
    }

    /// Reopens a Claude Code session closed with its tab (e.g. by an Agentium
    /// restart) in a new terminal tab of the active pane. Resolves to the new
    /// tab, or to the error if the terminal could not be started.
    pub(crate) fn resume_claude_session(
        &mut self,
        session_id: String,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<EntityId>> {
        let shell = Shell::WithArguments {
            program: "claude".to_string(),
            args: vec!["--resume".to_string(), session_id],
            title_override: None,
        };
        let terminal_task = self.project.update(cx, |project, cx| {
            project.create_terminal_with_shell(self.working_directory.clone(), shell, cx)
        });
        let workspace_weak = self.workspace.clone();
        let project_weak = self.project.downgrade();
        let ready_shell_pids = self.session_state.ready_shell_pids.clone();
        let pane = self.active_pane.clone();
        cx.spawn_in(window, async move |_this, cx| {
            let terminal = terminal_task.await?;
            cx.update(|window, cx| {
                add_terminal_view_to_pane(
                    terminal,
                    workspace_weak,
                    project_weak,
                    ready_shell_pids,
                    &pane,
                    focus,
                    window,
                    cx,
                )
            })
        })
    }

    pub(crate) fn split_pane_with_item(
        &mut self,
        pane: &Entity<Pane>,
        item: Box<dyn workspace::ItemHandle>,
        direction: SplitDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<Pane> {
        let new_pane = new_agentium_pane(
            self.workspace.clone(),
            self.project.clone(),
            self.session_state.clone(),
            window,
            cx,
        );
        new_pane.update(cx, |pane, cx| {
            pane.add_item(item, true, true, None, window, cx);
        });
        self.center.split(pane, &new_pane, direction);
        new_pane
    }

    fn split_with_terminal(
        &mut self,
        direction: SplitDirection,
        keep_focus: bool,
        command: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let terminal_task = if command.is_empty() {
            self.project.update(cx, |project, cx| {
                project.create_terminal_shell(self.working_directory.clone(), cx)
            })
        } else {
            let program = command[0].clone();
            let args = command[1..].to_vec();
            let shell = Shell::WithArguments {
                program,
                args,
                title_override: None,
            };
            self.project.update(cx, |project, cx| {
                project.create_terminal_with_shell(self.working_directory.clone(), shell, cx)
            })
        };

        let workspace_weak = self.workspace.clone();
        let project = self.project.clone();
        let session_state = self.session_state.clone();
        let active_pane = self.active_pane.clone();

        cx.spawn_in(window, async move |this, cx| {
            let terminal = terminal_task.await?;

            this.update_in(cx, move |this, window, cx| {
                let terminal_view = Box::new(cx.new(|cx| {
                    TerminalView::new(
                        terminal,
                        workspace_weak.clone(),
                        None,
                        project.downgrade(),
                        window,
                        cx,
                    )
                }));
                let new_pane =
                    new_agentium_pane(workspace_weak, project, session_state, window, cx);
                new_pane.update(cx, |pane, cx| {
                    pane.add_item(terminal_view, true, true, None, window, cx);
                });
                this.center.split(&active_pane, &new_pane, direction);
                if !keep_focus {
                    window.focus(&new_pane.focus_handle(cx), cx);
                }
            })?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn split_with_branch_diff(
        &mut self,
        direction: SplitDirection,
        keep_focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let project = self.project.clone();
        let workspace_weak = self.workspace.clone();
        let session_state = self.session_state.clone();
        let active_pane = self.active_pane.clone();

        cx.spawn_in(window, async move |this, cx| {
            let project_diff = cx
                .update(|window, cx| {
                    git_ui::branch_diff::BranchDiff::new_with_default_branch(
                        project.clone(),
                        workspace,
                        window,
                        cx,
                    )
                })?
                .await?;

            this.update_in(cx, |this, window, cx| {
                let new_pane =
                    new_agentium_pane(workspace_weak, project, session_state, window, cx);
                new_pane.update(cx, |pane, cx| {
                    pane.add_item(Box::new(project_diff), true, true, None, window, cx);
                });
                this.center.split(&active_pane, &new_pane, direction);
                if !keep_focus {
                    window.focus(&new_pane.focus_handle(cx), cx);
                }
            })?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn new_pane_with_terminal(
        &mut self,
        clone: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Option<Entity<Pane>>> {
        let workspace_weak = self.workspace.clone();
        let project = self.project.clone();
        let session_state = self.session_state.clone();
        let working_directory = if clone {
            self.active_pane
                .read(cx)
                .active_item()
                .and_then(|item| item.downcast::<TerminalView>())
                .and_then(|view| view.read(cx).terminal().read(cx).working_directory())
        } else {
            None
        };

        let terminal_task = self.project.update(cx, |project, cx| {
            project.create_terminal_shell(working_directory, cx)
        });

        cx.spawn_in(window, async move |this, cx| {
            let terminal = terminal_task.await.log_err()?;

            this.update_in(cx, move |_this, window, cx| {
                let pane = new_agentium_pane(
                    workspace_weak.clone(),
                    project.clone(),
                    session_state.clone(),
                    window,
                    cx,
                );
                add_terminal_view_to_pane(
                    terminal,
                    workspace_weak,
                    project.downgrade(),
                    session_state.ready_shell_pids,
                    &pane,
                    true,
                    window,
                    cx,
                );
                Some(pane)
            })
            .ok()
            .flatten()
        })
    }

    fn handle_key_input(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(terminal_view) = self
            .active_pane
            .read(cx)
            .active_item()
            .and_then(|item| item.downcast::<TerminalView>())
        else {
            return;
        };
        let terminal = terminal_view.read(cx).terminal().read(cx);
        let Some(pid) = terminal
            .pid_getter()
            .map(|g| g.fallback_pid().as_u32())
        else {
            return;
        };

        if event.keystroke.key == "enter"
            && !event.keystroke.modifiers.modified()
            && terminal_view.focus_handle(cx).is_focused(window)
            && !self.session_state.permission_shell_pids.borrow().contains(&pid)
            && let Some(info) = self
                .session_state
                .terminal_pid_cache
                .borrow_mut()
                .get_mut(&terminal_view.entity_id())
        {
            info.agent_submitted = false;
        }

        // Claude session clearing routes through AgentiumApp (via event) because
        // claude_sessions state lives there. Non-Claude task acknowledgment is
        // handled locally via the shared acknowledged_task_pids set.
        let is_claude_completed = self.session_state.ready_shell_pids.borrow().contains(&pid);
        if is_claude_completed {
            cx.emit(ArenaEvent::TerminalKeyInput { shell_pid: pid });
            return;
        }

        if let Some(task) = terminal.task() {
            if matches!(task.status, TaskStatus::Completed { .. }) {
                let was_new = self
                    .session_state
                    .acknowledged_task_pids
                    .borrow_mut()
                    .insert(pid);
                if was_new {
                    self.active_pane.update(cx, |_, cx| cx.notify());
                }
            }
        }
    }

    /// Subscribe to a terminal's title changes to track the agent's spinner.
    fn watch_terminal_title(
        &mut self,
        entity_id: EntityId,
        shell_pid: u32,
        terminal: Entity<Terminal>,
        cx: &mut Context<Self>,
    ) {
        let subscription =
            cx.subscribe(&terminal, move |this, terminal, event: &TerminalEvent, cx| {
                if matches!(event, TerminalEvent::BreadcrumbsChanged) {
                    let state = classify_title(&terminal.read(cx).breadcrumb_text);
                    this.update_terminal_title_state(entity_id, shell_pid, state, cx);
                }
            });
        self.terminal_title_watches.insert(
            entity_id,
            TitleWatch {
                shell_pid,
                state: TitleState::Empty,
                busy_since: None,
                _subscription: subscription,
            },
        );
    }

    /// Emit only when the title's state class changes. Busy is held back for
    /// `TITLE_BUSY_HOLD`; the spinner redraws the title every 100ms-1s, so the
    /// hold expires on a later frame without a timer.
    fn update_terminal_title_state(
        &mut self,
        entity_id: EntityId,
        shell_pid: u32,
        observed: TitleState,
        cx: &mut Context<Self>,
    ) {
        let Some(watch) = self.terminal_title_watches.get_mut(&entity_id) else {
            return;
        };
        let state = if observed == TitleState::Busy {
            let since = *watch.busy_since.get_or_insert_with(Instant::now);
            if since.elapsed() < TITLE_BUSY_HOLD {
                return;
            }
            TitleState::Busy
        } else {
            watch.busy_since = None;
            observed
        };
        if watch.state != state {
            watch.state = state;
            cx.emit(ArenaEvent::TerminalTitleState { item_id: entity_id, shell_pid, state });
        }
    }

    fn handle_pane_event(
        &mut self,
        pane: &Entity<Pane>,
        event: &pane::Event,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(
            event,
            pane::Event::AddItem { .. } | pane::Event::RemovedItem { .. }
        ) {
            cx.defer_in(window, |this, _, cx| this.observe_codex_tabs(cx));
        }
        match event {
            pane::Event::Remove { focus_on_pane } => {
                let pane_count = self.center.panes().len();
                self.center.remove(pane).log_err();
                if pane_count > 1 {
                    if let Some(focus_pane) =
                        focus_on_pane.as_ref().or_else(|| self.center.panes().pop())
                    {
                        focus_pane.focus_handle(cx).focus(window, cx);
                    }
                }
            }
            pane::Event::ZoomIn => {
                if *pane == self.active_pane {
                    pane.update(cx, |pane, cx| pane.set_zoomed(true, cx));
                    if pane.read(cx).has_focus(window, cx) {
                        self.zoomed_pane = Some(pane.downgrade().into());
                    }
                    cx.notify();
                }
            }
            pane::Event::ZoomOut => {
                pane.update(cx, |pane, cx| pane.set_zoomed(false, cx));
                self.zoomed_pane = None;
                cx.notify();
            }
            pane::Event::AddItem { item } => {
                if let Some(workspace) = self.workspace.upgrade() {
                    workspace.update(cx, |workspace, cx| {
                        item.added_to_pane(workspace, pane.clone(), window, cx)
                    });
                }
                if let Some(tv) = item.downcast::<TerminalView>() {
                    let terminal_entity = tv.read(cx).terminal().clone();
                    let terminal = terminal_entity.read(cx);
                    if let Some(getter) = terminal.pid_getter() {
                        let shell_pid = getter.fallback_pid().as_u32();
                        self.session_state.terminal_pid_cache.borrow_mut().insert(
                            tv.entity_id(),
                            crate::TerminalPidInfo {
                                pid: shell_pid,
                                is_task_terminal: terminal.task().is_some(),
                                agent_submitted: false,
                            },
                        );
                        if !self
                            .session_state
                            .native_codex
                            .borrow()
                            .contains_key(&tv.entity_id())
                        {
                            self.watch_terminal_title(
                                tv.entity_id(),
                                shell_pid,
                                terminal_entity,
                                cx,
                            );
                        }
                    }
                }
            }
            pane::Event::RemovedItem { item } => {
                if let Some(tv) = item.downcast::<TerminalView>() {
                    self.session_state
                        .terminal_pid_cache
                        .borrow_mut()
                        .remove(&tv.entity_id());
                    if let Some(watch) = self.terminal_title_watches.remove(&tv.entity_id()) {
                        if watch.state != TitleState::Empty {
                            cx.emit(ArenaEvent::TerminalTitleState {
                                item_id: tv.entity_id(),
                                shell_pid: watch.shell_pid,
                                state: TitleState::Empty,
                            });
                        }
                    }
                }
            }
            &pane::Event::Split { direction, mode } => match mode {
                SplitMode::ClonePane | SplitMode::EmptyPane => {
                    let clone = matches!(mode, SplitMode::ClonePane);
                    let new_pane_task = self.new_pane_with_terminal(clone, window, cx);
                    let pane = pane.clone();
                    cx.spawn_in(window, async move |this, cx| {
                        let Some(new_pane) = new_pane_task.await else {
                            return;
                        };
                        this.update_in(cx, |this, window, cx| {
                            this.center.split(&pane, &new_pane, direction);
                            window.focus(&new_pane.focus_handle(cx), cx);
                        })
                        .ok();
                    })
                    .detach();
                }
                SplitMode::MovePane => {
                    let Some(item) = pane.update(cx, |pane, cx| pane.take_active_item(window, cx))
                    else {
                        return;
                    };
                    let new_pane = new_agentium_pane(
                        self.workspace.clone(),
                        self.project.clone(),
                        self.session_state.clone(),
                        window,
                        cx,
                    );
                    new_pane.update(cx, |pane, cx| {
                        pane.add_item(item, true, true, None, window, cx);
                    });
                    self.center.split(pane, &new_pane, direction);
                    window.focus(&new_pane.focus_handle(cx), cx);
                }
            },
            pane::Event::ActivateItem { .. } => cx.emit(ArenaEvent::ActiveItemChanged),
            pane::Event::Focus => {
                self.active_pane = pane.clone();
                if let Some(workspace) = self.workspace.upgrade() {
                    workspace.update(cx, |workspace, _cx| {
                        workspace.set_last_active_center_pane(pane);
                    });
                }
                cx.emit(ArenaEvent::ActiveItemChanged);
                cx.notify();
            }
            _ => {}
        }
    }

    fn activate_pane_in_direction(
        &mut self,
        direction: SplitDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(pane) = self
            .center
            .find_pane_in_direction(&self.active_pane, direction, cx)
        {
            window.focus(&pane.focus_handle(cx), cx);
        }
    }

    fn swap_pane_in_direction(&mut self, direction: SplitDirection, cx: &mut Context<Self>) {
        if let Some(to) = self
            .center
            .find_pane_in_direction(&self.active_pane, direction, cx)
            .cloned()
        {
            self.center.swap(&self.active_pane, &to);
            cx.notify();
        }
    }

    fn open_markdown_preview(&mut self, side: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace_entity) = self.workspace.upgrade() else {
            return;
        };
        let active_pane = self.active_pane.clone();
        let Some(editor) = active_pane
            .read(cx)
            .active_item()
            .and_then(|item| item.act_as::<editor::Editor>(cx))
        else {
            return;
        };
        if !MarkdownPreviewView::is_markdown_file(&editor, cx) {
            return;
        }

        let target_pane = if side {
            self.pane_to_the_right(window, cx)
        } else {
            active_pane
        };

        let existing_preview_idx = MarkdownPreviewView::find_existing_independent_preview_item_idx(
            target_pane.read(cx),
            &editor,
            cx,
        );

        if let Some((_, existing_idx)) = existing_preview_idx {
            target_pane.update(cx, |pane, cx| {
                pane.activate_item(existing_idx, true, true, window, cx);
            });
            return;
        }

        workspace_entity.update(cx, |workspace, cx| {
            let language_registry = workspace.project().read(cx).languages().clone();
            let workspace_handle = workspace.weak_handle();
            let view = MarkdownPreviewView::new(
                MarkdownPreviewMode::Default,
                editor.clone(),
                workspace_handle,
                language_registry,
                window,
                cx,
            );
            target_pane.update(cx, |pane, cx| {
                let focus = !side;
                pane.add_item(Box::new(view), focus, focus, None, window, cx);
            });
        });

        if side {
            editor.focus_handle(cx).focus(window, cx);
        }
    }

    fn pane_to_the_right(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<Pane> {
        if let Some(pane) = self
            .center
            .find_pane_in_direction(&self.active_pane, SplitDirection::Right, cx)
            .cloned()
        {
            return pane;
        }
        let new_pane = new_agentium_pane(
            self.workspace.clone(),
            self.project.clone(),
            self.session_state.clone(),
            window,
            cx,
        );
        self.center
            .split(&self.active_pane, &new_pane, SplitDirection::Right);
        new_pane
    }

    // Same-pane is impossible: panes dedupe items by entry id.
    fn open_active_item_as_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace_entity) = self.workspace.upgrade() else {
            return;
        };
        let Some(active_item) = self.active_pane.read(cx).active_item() else {
            return;
        };
        let Some(buffer) = active_item
            .act_as::<QuestionnaireView>(cx)
            .map(|view| view.read(cx).buffer(cx))
            .or_else(|| {
                active_item
                    .act_as::<SvgView>(cx)
                    .map(|view| view.read(cx).buffer(cx))
            })
        else {
            return;
        };
        let target_pane = self.pane_to_the_right(window, cx);
        workspace_entity.update(cx, |workspace, cx| {
            workspace.open_project_item::<editor::Editor>(
                Some(target_pane),
                buffer,
                true,
                true,
                false,
                false,
                window,
                cx,
            );
        });
    }

    fn move_pane_to_border(&mut self, direction: SplitDirection, cx: &mut Context<Self>) {
        if self
            .center
            .move_to_border(&self.active_pane, direction)
            .log_err()
            .is_some_and(|moved| moved)
        {
            cx.notify();
        }
    }
}

impl EventEmitter<ArenaEvent> for Arena {}

impl Focusable for Arena {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.active_pane.focus_handle(cx)
    }
}

impl Render for Arena {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let search_actions_div = cx
            .try_global::<workspace::PaneSearchBarCallbacks>()
            .map(|callbacks| {
                (callbacks.wrap_div_with_search_actions)(div(), self.active_pane.clone())
            })
            .unwrap_or_else(div);
        let ready_pids = self.session_state.ready_shell_pids.borrow().clone();
        let permission_pids = self.session_state.permission_shell_pids.borrow().clone();
        self.workspace
            .update(cx, |_workspace, cx| {
                let decorator = AgentiumPaneDecorator {
                    active_pane: &self.active_pane,
                    workspace: &self.workspace,
                    ready_shell_pids: &ready_pids,
                    permission_shell_pids: &permission_pids,
                };
                search_actions_div
                    .relative()
                    .size_full()
                    .child(
                        self.center
                            .render(self.zoomed_pane.as_ref(), None, &decorator, window, cx),
                    )
                    .children(self.zoomed_pane.as_ref().and_then(|view| {
                        let zoomed_view = view.upgrade()?;
                        let colors = cx.theme().colors();
                        Some(
                            div()
                                .occlude()
                                .absolute()
                                .overflow_hidden()
                                .bg(colors.background)
                                .child(zoomed_view)
                                .inset_0()
                                .shadow_lg(),
                        )
                    }))
            })
            .ok()
            .map(|pane_group| {
                let mut context = KeyContext::new_with_defaults(cx.platform_info().os);
                context.add("Workspace");

                div()
                    .key_context(context)
                    .relative()
                    .size_full()
                    .capture_key_down(cx.listener(Self::handle_key_input))
                    .on_action(cx.listener(|this, action: &ToggleFileFinder, window, cx| {
                        let worktree_id = this.worktree_id(cx);
                        let Some(workspace) = this.workspace.upgrade() else {
                            return;
                        };
                        workspace.update(cx, |workspace, cx| {
                            if workspace
                                .active_modal::<file_finder::FileFinder>(cx)
                                .is_some()
                            {
                                workspace.hide_modal(window, cx);
                            } else if let Some(worktree_id) = worktree_id {
                                file_finder::FileFinder::open_scoped(
                                    workspace,
                                    action.separate_history,
                                    worktree_id,
                                    window,
                                    cx,
                                )
                                .detach();
                            } else {
                                file_finder::FileFinder::open(
                                    workspace,
                                    action.separate_history,
                                    None,
                                    None,
                                    window,
                                    cx,
                                )
                                .detach();
                            }
                        });
                    }))
                    .on_action(cx.listener(|this, action: &Save, window, cx| {
                        this.save_active_item(
                            action.save_intent.unwrap_or(SaveIntent::Save),
                            window,
                            cx,
                        );
                    }))
                    .on_action(cx.listener(|this, _: &SaveWithoutFormat, window, cx| {
                        this.save_active_item(SaveIntent::SaveWithoutFormat, window, cx);
                    }))
                    .on_action(cx.listener(|this, _: &SaveAs, window, cx| {
                        this.save_active_item(SaveIntent::SaveAs, window, cx);
                    }))
                    .child(pane_group)
                    .on_action(cx.listener(|this, _: &OpenPreview, window, cx| {
                        this.open_markdown_preview(false, window, cx);
                    }))
                    .on_action(cx.listener(|this, _: &OpenPreviewToTheSide, window, cx| {
                        this.open_markdown_preview(true, window, cx);
                    }))
                    .on_action(cx.listener(|this, _: &OpenAsText, window, cx| {
                        this.open_active_item_as_text(window, cx);
                    }))
                    .on_action(cx.listener(|this, _: &NewClaudeCode, window, cx| {
                        this.add_claude_code(window, cx);
                    }))
                    .on_action(cx.listener(|this, _: &NewCodex, window, cx| {
                        this.add_codex(None, None, true, window, cx);
                    }))
                    .on_action(cx.listener(|this, _: &NewCodexAcp, window, cx| {
                        this.add_codex_acp(None, None, window, cx).log_err();
                    }))
                    .on_action(cx.listener(|this, _: &ResumeAgentSession, window, cx| {
                        this.workspace
                            .update(cx, |workspace, cx| {
                                workspace.toggle_modal(
                                    window,
                                    cx,
                                    crate::agent_sessions::History::new,
                                );
                            })
                            .log_err();
                    }))
                    .on_action(cx.listener(|this, _: &ResumeCodexConversation, window, cx| {
                        let Some(directory) = this.working_directory.clone() else {
                            return;
                        };
                        let arena = cx.entity().downgrade();
                        let project = this.project.clone();
                        let workspace = this.workspace.clone();
                        workspace.update(cx, |workspace, cx| {
                            workspace.toggle_modal(window, cx, |window, cx| {
                                crate::codex_acp_resume::CodexResume::new(
                                    arena, directory, project, window, cx,
                                )
                            });
                        }).log_err();
                    }))
                    .on_action(cx.listener(|this, _: &NewTerminal, window, cx| {
                        this.add_terminal(window, cx);
                    }))
                    .on_action(cx.listener(|this, _: &NewDiffView, window, cx| {
                        this.add_diff_view(window, cx);
                    }))
                    .on_action(cx.listener(|this, _: &NewBranchDiff, window, cx| {
                        this.add_branch_diff(window, cx);
                    }))
                    .on_action(cx.listener(|this, _: &NewProjectSearch, window, cx| {
                        this.add_project_search(window, cx);
                    }))
                    .on_action(cx.listener(|this, _: &DeploySearch, window, cx| {
                        this.deploy_project_search(window, cx);
                    }))
                    .on_action(cx.listener(|this, _: &NewGitStatus, window, cx| {
                        this.add_git_status(window, cx);
                    }))
                    .on_action(cx.listener(|this, _: &NewFileBrowser, window, cx| {
                        this.add_file_browser(window, cx);
                    }))
                    .on_action(cx.listener(|this, _: &NewGitGraph, window, cx| {
                        this.add_git_graph(window, cx);
                    }))
                    .on_action(cx.listener(|this, _: &OpenNewItemMenu, window, cx| {
                        let handle = this
                            .active_pane
                            .read(cx)
                            .new_item_context_menu_handle
                            .clone();
                        handle.toggle(window, cx);
                    }))
                    .on_action(cx.listener(|this, _: &OpenSplitMenu, window, cx| {
                        let handle = this
                            .active_pane
                            .read(cx)
                            .split_item_context_menu_handle
                            .clone();
                        handle.toggle(window, cx);
                    }))
                    .on_action(cx.listener(|this, _: &ActivatePaneLeft, window, cx| {
                        this.activate_pane_in_direction(SplitDirection::Left, window, cx);
                    }))
                    .on_action(cx.listener(|this, _: &ActivatePaneRight, window, cx| {
                        this.activate_pane_in_direction(SplitDirection::Right, window, cx);
                    }))
                    .on_action(cx.listener(|this, _: &ActivatePaneUp, window, cx| {
                        this.activate_pane_in_direction(SplitDirection::Up, window, cx);
                    }))
                    .on_action(cx.listener(|this, _: &ActivatePaneDown, window, cx| {
                        this.activate_pane_in_direction(SplitDirection::Down, window, cx);
                    }))
                    .on_action(cx.listener(|this, _: &ActivateNextPane, window, cx| {
                        let panes = this.center.panes();
                        if let Some(ix) = panes.iter().position(|pane| **pane == this.active_pane) {
                            let next_ix = (ix + 1) % panes.len();
                            window.focus(&panes[next_ix].focus_handle(cx), cx);
                        }
                    }))
                    .on_action(cx.listener(|this, _: &ActivatePreviousPane, window, cx| {
                        let panes = this.center.panes();
                        if let Some(ix) = panes.iter().position(|pane| **pane == this.active_pane) {
                            let prev_ix = cmp::min(ix.wrapping_sub(1), panes.len() - 1);
                            window.focus(&panes[prev_ix].focus_handle(cx), cx);
                        }
                    }))
                    .on_action(cx.listener(|this, action: &ActivatePane, window, cx| {
                        let panes = this.center.panes();
                        if let Some(&pane) = panes.get(action.0) {
                            window.focus(&pane.read(cx).focus_handle(cx), cx);
                        }
                    }))
                    .on_action(cx.listener(|this, _: &SwapPaneLeft, _, cx| {
                        this.swap_pane_in_direction(SplitDirection::Left, cx);
                    }))
                    .on_action(cx.listener(|this, _: &SwapPaneRight, _, cx| {
                        this.swap_pane_in_direction(SplitDirection::Right, cx);
                    }))
                    .on_action(cx.listener(|this, _: &SwapPaneUp, _, cx| {
                        this.swap_pane_in_direction(SplitDirection::Up, cx);
                    }))
                    .on_action(cx.listener(|this, _: &SwapPaneDown, _, cx| {
                        this.swap_pane_in_direction(SplitDirection::Down, cx);
                    }))
                    .on_action(cx.listener(|this, _: &MovePaneLeft, _, cx| {
                        this.move_pane_to_border(SplitDirection::Left, cx);
                    }))
                    .on_action(cx.listener(|this, _: &MovePaneRight, _, cx| {
                        this.move_pane_to_border(SplitDirection::Right, cx);
                    }))
                    .on_action(cx.listener(|this, _: &MovePaneUp, _, cx| {
                        this.move_pane_to_border(SplitDirection::Up, cx);
                    }))
                    .on_action(cx.listener(|this, _: &MovePaneDown, _, cx| {
                        this.move_pane_to_border(SplitDirection::Down, cx);
                    }))
                    .on_action(cx.listener(|this, action: &MoveItemToPane, window, cx| {
                        let Some(&target_pane) = this.center.panes().get(action.destination) else {
                            return;
                        };
                        move_active_item(
                            &this.active_pane,
                            target_pane,
                            action.focus,
                            true,
                            window,
                            cx,
                        );
                    }))
                    .on_action(cx.listener(
                        |this, action: &MoveItemToPaneInDirection, window, cx| {
                            if let Some(destination) = this
                                .center
                                .find_pane_in_direction(&this.active_pane, action.direction, cx)
                                .cloned()
                            {
                                move_active_item(
                                    &this.active_pane,
                                    &destination,
                                    action.focus,
                                    true,
                                    window,
                                    cx,
                                );
                            }
                        },
                    ))
                    .on_action(cx.listener(
                        |this, action: &crate::ForkClaudeSession, window, cx| {
                            let shell = Shell::WithArguments {
                                program: "claude".to_string(),
                                args: vec![
                                    "--resume".to_string(),
                                    action.session_id.clone(),
                                    "--fork-session".to_string(),
                                ],
                                title_override: None,
                            };
                            let terminal_task = this.project.update(cx, |project, cx| {
                                project.create_terminal_with_shell(
                                    this.working_directory.clone(),
                                    shell,
                                    cx,
                                )
                            });
                            let workspace_weak = this.workspace.clone();
                            let project_weak = this.project.downgrade();
                            let ready_shell_pids = this.session_state.ready_shell_pids.clone();
                            let pane = this.active_pane.clone();
                            cx.spawn_in(window, async move |_this, cx| {
                                let terminal = terminal_task.await?;
                                cx.update(|window, cx| {
                                    add_terminal_view_to_pane(
                                        terminal,
                                        workspace_weak,
                                        project_weak,
                                        ready_shell_pids,
                                        &pane,
                                        true,
                                        window,
                                        cx,
                                    );
                                })?;
                                anyhow::Ok(())
                            })
                            .detach_and_log_err(cx);
                        },
                    ))
            })
            .unwrap_or_else(|| div().size_full())
    }
}

struct AgentiumPaneDecorator<'a> {
    active_pane: &'a Entity<Pane>,
    workspace: &'a WeakEntity<Workspace>,
    ready_shell_pids: &'a HashSet<u32>,
    permission_shell_pids: &'a HashSet<u32>,
}

impl PaneLeaderDecorator for AgentiumPaneDecorator<'_> {
    fn decorate(&self, pane: &Entity<Pane>, cx: &App) -> LeaderDecoration {
        if let Some(view) = pane
            .read(cx)
            .active_item()
            .and_then(|item| item.downcast::<crate::codex_acp_view::CodexAcpView>())
        {
            use crate::codex_acp_view::CodexAcpState;
            let border = match view.read(cx).state() {
                CodexAcpState::Permission => Some(cx.theme().status().warning),
                CodexAcpState::Completed => Some(cx.theme().colors().border_focused),
                CodexAcpState::Error => Some(cx.theme().status().error),
                _ => None,
            };
            return LeaderDecoration {
                border,
                status_box: None,
            };
        }
        let active_pid = pane
            .read(cx)
            .active_item()
            .and_then(|item| item.downcast::<TerminalView>())
            .and_then(|tv| {
                let terminal = tv.read(cx).terminal().read(cx);
                terminal.pid_getter().map(|g| g.fallback_pid().as_u32())
            });

        if let Some(pid) = active_pid {
            if self.permission_shell_pids.contains(&pid) {
                return LeaderDecoration {
                    border: Some(cx.theme().status().warning),
                    status_box: None,
                };
            }
            if self.ready_shell_pids.contains(&pid) {
                return LeaderDecoration {
                    border: Some(cx.theme().colors().border_focused),
                    status_box: None,
                };
            }
        }
        LeaderDecoration::default()
    }

    fn active_pane(&self) -> &Entity<Pane> {
        self.active_pane
    }

    fn workspace(&self) -> &WeakEntity<Workspace> {
        self.workspace
    }
}

fn add_terminal_view_to_pane(
    terminal: Entity<Terminal>,
    workspace: WeakEntity<Workspace>,
    project: WeakEntity<Project>,
    ready_shell_pids: Rc<RefCell<HashSet<u32>>>,
    pane: &Entity<Pane>,
    focus: bool,
    window: &mut Window,
    cx: &mut App,
) -> EntityId {
    let terminal_view = cx.new(|cx| {
        let mut view = TerminalView::new(terminal, workspace, None, project, window, cx);
        view.set_prompt_waiting_pids(ready_shell_pids);
        view
    });
    let item_id = terminal_view.entity_id();
    pane.update(cx, |pane, cx| {
        pane.add_item(Box::new(terminal_view), true, focus, None, window, cx);
    });
    item_id
}

/// Claude leads its title with ◐/◑ and Codex with a braille spinner only while
/// busy; Codex shows "Action Required" while it waits for an approval. Only the
/// first character counts: Codex also spins at the end of "renaming... ⠧" while
/// naming the thread after the turn has already finished.
fn classify_title(title: &str) -> TitleState {
    if title.contains("Action Required") {
        return TitleState::ActionRequired;
    }
    match title.chars().next() {
        None => TitleState::Empty,
        Some('\u{25D0}' | '\u{25D1}' | '\u{2800}'..='\u{28FF}') => TitleState::Busy,
        Some(_) => TitleState::Idle,
    }
}

fn indicator_for_terminal(
    pid: u32,
    task_status: Option<&TaskStatus>,
    permission_pids: &RefCell<HashSet<u32>>,
    running_pids: &RefCell<HashSet<u32>>,
    ready_pids: &RefCell<HashSet<u32>>,
    acknowledged_pids: &RefCell<HashSet<u32>>,
) -> Option<Indicator> {
    if permission_pids.borrow().contains(&pid) {
        return Some(Indicator::dot().color(Color::Warning));
    }
    if running_pids.borrow().contains(&pid) {
        return Some(Indicator::dot().color(Color::Success));
    }
    if ready_pids.borrow().contains(&pid) {
        return Some(Indicator::dot().color(Color::Accent));
    }
    if let Some(status) = task_status {
        match status {
            TaskStatus::Running => {
                return Some(Indicator::dot().color(Color::Success));
            }
            TaskStatus::Completed { success } => {
                if !acknowledged_pids.borrow().contains(&pid) {
                    let color = if *success { Color::Accent } else { Color::Error };
                    return Some(Indicator::dot().color(color));
                }
            }
            TaskStatus::Unknown => {}
        }
    }
    None
}

pub(crate) fn new_agentium_pane(
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    session_state: crate::SharedSessionState,
    window: &mut Window,
    cx: &mut Context<Arena>,
) -> Entity<Pane> {
    let arena = cx.entity().downgrade();

    let pane = cx.new(|cx| {
        let mut pane = Pane::new(
            workspace.clone(),
            project.clone(),
            Default::default(),
            None,
            NewTerminal::default().boxed_clone(),
            false,
            window,
            cx,
        );
        pane.display_nav_history_buttons(None);
        pane.set_should_display_tab_bar(|_, _| true);
        pane.set_zoom_out_on_close(false);
        pane.set_show_external_drop_overlay(false);

        pane.set_tab_context_menu_extension({
            let pid_to_session_id = session_state.pid_to_session_id.clone();
            move |item, _window, cx| {
                let Some(entity) = item.act_as_type(std::any::TypeId::of::<TerminalView>(), cx)
                else {
                    return Vec::new();
                };
                let Ok(terminal_view) = entity.downcast::<TerminalView>() else {
                    return Vec::new();
                };
                let terminal = terminal_view.read(cx).terminal().read(cx);
                let Some(shell_pid) = terminal.pid_getter().map(|g| g.fallback_pid().as_u32())
                else {
                    return Vec::new();
                };
                let session_id_map = pid_to_session_id.borrow();
                let Some(session_id) = session_id_map.get(&shell_pid) else {
                    return Vec::new();
                };
                let session_id = session_id.clone();
                vec![(
                    "Fork Session".into(),
                    Box::new(crate::ForkClaudeSession { session_id }) as Box<dyn Action>,
                )]
            }
        });

        let split_predicate_workspace = arena.clone();
        pane.set_can_split(Some(Arc::new(move |pane, dragged_item, _window, cx| {
            if let Some(tab) = dragged_item.downcast_ref::<DraggedTab>() {
                let is_current_pane = tab.pane == cx.entity();
                let Some(can_drag_away) = split_predicate_workspace
                    .read_with(cx, |arena, _| {
                        let panes = arena.center.panes();
                        !panes.contains(&&tab.pane)
                            || panes.len() > 1
                            || (!is_current_pane || pane.items_len() > 1)
                    })
                    .ok()
                else {
                    return false;
                };
                if can_drag_away {
                    let item = if is_current_pane {
                        pane.item_for_index(tab.ix)
                    } else {
                        tab.pane.read(cx).item_for_index(tab.ix)
                    };
                    if item.is_some() {
                        return true;
                    }
                }
            }
            false
        })));

        let split_handler_arena = arena.clone();
        let split_handler_workspace = workspace.clone();
        let split_handler_project = project.clone();
        let split_handler_session = session_state.clone();
        // Pane's API requires Arc even though this closure only runs on the
        // foreground thread (the captured Entity handles are not Send).
        #[allow(clippy::arc_with_non_send_sync)]
        pane.set_custom_split_handler(Some(Arc::new(
            move |pane_to_split, direction, window, cx| {
                split_handler_arena
                    .update(cx, |arena, cx| {
                        let new_pane = new_agentium_pane(
                            split_handler_workspace.clone(),
                            split_handler_project.clone(),
                            split_handler_session.clone(),
                            window,
                            cx,
                        );
                        arena.center.split(&pane_to_split, &new_pane, direction);
                        cx.notify();
                        new_pane
                    })
                    .unwrap_or(pane_to_split)
            },
        )));

        let toolbar = pane.toolbar().clone();
        if let Some(callbacks) = cx.try_global::<workspace::PaneSearchBarCallbacks>() {
            let languages = Some(project.read(cx).languages().clone());
            (callbacks.setup_search_bar)(languages, &toolbar, window, cx);
        }

        let project_search_bar = cx.new(|_| ProjectSearchBar::new());
        toolbar.update(cx, |toolbar, cx| {
            toolbar.add_item(project_search_bar, window, cx);
            let agent_diff_toolbar = cx.new(agent_ui::AgentDiffToolbar::new);
            toolbar.add_item(agent_diff_toolbar, window, cx);
        });

        pane
    });

    pane.update(cx, |pane, cx| {
        pane.set_render_tab_bar_buttons(cx, |pane, _window, cx| {
            let focus_handle = pane.focus_handle(cx);
            let right_children = h_flex()
                .gap(DynamicSpacing::Base02.rems(cx))
                .child(
                    PopoverMenu::new("agentium-tab-bar-popover-menu")
                        .trigger_with_tooltip(
                            IconButton::new("plus", IconName::Plus).icon_size(IconSize::Small),
                            Tooltip::text("New…"),
                        )
                        .anchor(Anchor::TopRight)
                        .with_handle(pane.new_item_context_menu_handle.clone())
                        .menu({
                            let focus_handle = focus_handle.clone();
                            move |_window, cx| {
                                let focus_handle = focus_handle.clone();
                                Some(ContextMenu::build(
                                    _window,
                                    cx,
                                    |menu: ui::ContextMenu, _, _| {
                                        menu.key_context("AgentiumNewItemMenu")
                                            .context(focus_handle.clone())
                                            .action("Claude Code", NewClaudeCode.boxed_clone())
                                            .action("Codex", NewCodex.boxed_clone())
                                            .action("Codex (ACP)", NewCodexAcp.boxed_clone())
                                            .action("Resume Agent Session…", ResumeAgentSession.boxed_clone())
                                            .action("Resume Codex (ACP)…", ResumeCodexConversation.boxed_clone())
                                            .action("Terminal", NewTerminal::default().boxed_clone())
                                            .action("Git Status", NewGitStatus.boxed_clone())
                                            .action("Git Graph", NewGitGraph.boxed_clone())
                                            .action("Git Diff", NewDiffView.boxed_clone())
                                            .action("Git Diff (Branch)", NewBranchDiff.boxed_clone())
                                            .action("Project Search", NewProjectSearch.boxed_clone())
                                            .action("File Browser", NewFileBrowser.boxed_clone())
                                    },
                                ))
                            }
                        }),
                )
                .child(
                    PopoverMenu::new("agentium-pane-tab-bar-split")
                        .trigger_with_tooltip(
                            IconButton::new("agentium-pane-split", IconName::Split)
                                .icon_size(IconSize::Small),
                            Tooltip::text("Split Pane"),
                        )
                        .anchor(Anchor::TopRight)
                        .with_handle(pane.split_item_context_menu_handle.clone())
                        .menu(move |window, cx| {
                            let focus_handle = focus_handle.clone();
                            ContextMenu::build(window, cx, |menu: ui::ContextMenu, _, _| {
                                menu.key_context("AgentiumSplitMenu")
                                    .context(focus_handle.clone())
                                    .action("Split Left", SplitLeft::default().boxed_clone())
                                    .action("Split Down", SplitDown::default().boxed_clone())
                                    .action("Split Up", SplitUp::default().boxed_clone())
                                    .action("Split Right", SplitRight::default().boxed_clone())
                            })
                            .into()
                        }),
                )
                .child({
                    let zoomed = pane.is_zoomed();
                    IconButton::new("toggle_zoom", IconName::Maximize)
                        .icon_size(IconSize::Small)
                        .toggle_state(zoomed)
                        .selected_icon(IconName::Minimize)
                        .on_click(cx.listener(|pane, _, window, cx| {
                            pane.toggle_zoom(&ToggleZoom, window, cx);
                        }))
                        .tooltip(move |_window, cx| {
                            Tooltip::for_action(
                                if zoomed { "Zoom Out" } else { "Zoom In" },
                                &ToggleZoom,
                                cx,
                            )
                        })
                })
                .into_any_element()
                .into();
            (None, right_children)
        });

        pane.set_tab_bar_drag_area(true);

        let permission_pids = session_state.permission_shell_pids.clone();
        let running_pids = session_state.running_shell_pids.clone();
        let ready_pids = session_state.ready_shell_pids.clone();
        let acknowledged_pids = session_state.acknowledged_task_pids.clone();
        let terminal_pid_cache = session_state.terminal_pid_cache.clone();
        pane.set_render_item_indicator(move |item, cx| {
            if let Some(view) = item.downcast::<crate::codex_acp_view::CodexAcpView>() {
                return view.read(cx).state().indicator();
            }
            if let Some(tv) = item.downcast::<TerminalView>() {
                let cached = terminal_pid_cache.borrow().get(&tv.entity_id()).copied();
                if let Some(info) = cached {
                    let task_status = if info.is_task_terminal {
                        tv.read(cx)
                            .terminal()
                            .read(cx)
                            .task()
                            .map(|t| t.status)
                    } else {
                        None
                    };
                    if let Some(ind) = indicator_for_terminal(
                        info.pid,
                        task_status.as_ref(),
                        &permission_pids,
                        &running_pids,
                        &ready_pids,
                        &acknowledged_pids,
                    ) {
                        return Some(ind);
                    }
                } else {
                    let terminal = tv.read(cx).terminal().read(cx);
                    if let Some(pid_getter) = terminal.pid_getter() {
                        let pid = pid_getter.fallback_pid().as_u32();
                        let task_status = terminal.task().map(|t| t.status);
                        if let Some(ind) = indicator_for_terminal(
                            pid,
                            task_status.as_ref(),
                            &permission_pids,
                            &running_pids,
                            &ready_pids,
                            &acknowledged_pids,
                        ) {
                            return Some(ind);
                        }
                    }
                }
            }
            render_item_indicator(item, cx)
        });
    });

    cx.subscribe_in(&pane, window, Arena::handle_pane_event)
        .detach();
    cx.observe(&pane, |_, _, cx| cx.notify()).detach();
    cx.on_focus_out(&pane.focus_handle(cx), window, |_, _, _, cx| {
        // Sidebar focus does not activate another pane, but must clear the Overview highlight.
        cx.emit(ArenaEvent::ActiveItemChanged);
    })
    .detach();

    pane
}

#[cfg(test)]
mod tests {
    // Not `use super::*`: that would pull gpui's `test` attribute macro into
    // scope and make `#[test]` expand recursively.
    use super::{TitleState, classify_title};

    #[test]
    fn codex_names_are_unique_and_validated() -> anyhow::Result<()> {
        let titles =
            std::collections::HashSet::from_iter(["Codex ACP".to_owned(), "Codex ACP 2".to_owned()]);
        assert_eq!(super::agent_tab_title(None, &titles, "Codex ACP")?, "Codex ACP 3");
        assert_eq!(
            super::agent_tab_title(Some("Reviewer".into()), &titles, "Codex ACP")?,
            "Reviewer"
        );
        for title in ["Codex ACP", "", " ", "bad\nname"] {
            assert!(super::agent_tab_title(Some(title.into()), &titles, "Codex ACP").is_err());
        }
        Ok(())
    }

    #[test]
    fn classify_title_reads_claude_and_codex_titles() {
        // Titles observed from Claude Code 2.1.x and Codex 0.154.0.
        assert_eq!(classify_title(""), TitleState::Empty);
        assert_eq!(classify_title("✳ Fixing tests"), TitleState::Idle);
        assert_eq!(classify_title("◐ Fixing tests"), TitleState::Busy);
        assert_eq!(classify_title("project-themepark_claude"), TitleState::Idle);
        assert_eq!(classify_title("⠙ project-themepark_claude"), TitleState::Busy);
        assert_eq!(classify_title("⠋ renaming... ⠧ | project"), TitleState::Busy);
        // Thread naming keeps spinning after the turn itself has finished.
        assert_eq!(classify_title("renaming... ⠧ | project"), TitleState::Idle);
        assert_eq!(classify_title("Reply ok | project"), TitleState::Idle);
        assert_eq!(
            classify_title("[ ! ] Action Required | Run curl | project"),
            TitleState::ActionRequired
        );
        assert_eq!(
            classify_title("[ . ] Action Required | Run curl | project"),
            TitleState::ActionRequired
        );
    }
}
