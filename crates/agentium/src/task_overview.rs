use crate::{
    AgentiumApp, PrInfo, PrStatus, QuestionTextStyles,
    board::PrRef,
    inbox_todo_view::{InboxTodoKind, InboxTodoView, ItemStatus, TodoOutcome},
    task_plan::{Document, Plan, Status, Step},
};
use gpui::{prelude::*, *};
use markdown::{Markdown, MarkdownElement};
use std::collections::{HashMap, HashSet};
use ui::{Tooltip, prelude::*};
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) enum OverviewScope {
    Task(uuid::Uuid),
    Arena(EntityId),
}

type PullRequestEntry = (PrInfo, Option<(Uuid, PrRef)>);

/// The always-visible column beside the sidebar. It is not a pane item: it
/// shows whichever task (or task-less arena) the sidebar selection points at.
pub(crate) struct TaskOverview {
    pub(crate) scope: Option<OverviewScope>,
    app: WeakEntity<AgentiumApp>,
    focus_handle: FocusHandle,
    /// The task's To do list; rebuilt when the scope changes.
    pub(crate) todo_view: Option<Entity<InboxTodoView>>,
    /// The answered questions are unfolded, as To do's Done can be.
    pub(crate) show_answered_questions: bool,
    pub(crate) show_merged_prs: bool,
    pub(crate) plans: OverviewPlans,
    _subscription: Subscription,
}

impl TaskOverview {
    pub(crate) fn new(app: Entity<AgentiumApp>, cx: &mut Context<Self>) -> Self {
        let subscription = cx.observe(&app, |_, _, cx| cx.notify());
        Self {
            scope: None,
            app: app.downgrade(),
            focus_handle: cx.focus_handle(),
            todo_view: None,
            show_answered_questions: false,
            show_merged_prs: false,
            plans: Default::default(),
            _subscription: subscription,
        }
    }

    pub(crate) fn pull_request_rows(
        &mut self,
        entries: Vec<PullRequestEntry>,
        view: &Entity<Self>,
        render_row: impl Fn(PullRequestEntry) -> AnyElement,
    ) -> Vec<AnyElement> {
        let (merged, others): (Vec<_>, Vec<_>) = entries
            .into_iter()
            .partition(|(pr, _)| pr.status == PrStatus::Merged);
        let mut rows: Vec<_> = others.into_iter().map(&render_row).collect();
        if merged.is_empty() {
            self.show_merged_prs = false;
            return rows;
        }
        rows.push(fold_toggle(
            "merged-prs",
            "Merged",
            merged.len(),
            self.show_merged_prs,
            view.downgrade(),
            |overview| overview.show_merged_prs = !overview.show_merged_prs,
        ));
        if self.show_merged_prs {
            rows.extend(merged.into_iter().map(render_row));
        }
        rows
    }
}

fn fold_toggle(
    id: &'static str,
    title: &str,
    count: usize,
    shown: bool,
    view: WeakEntity<TaskOverview>,
    toggle: fn(&mut TaskOverview),
) -> AnyElement {
    let arrow = crate::inbox_todo_view::fold_arrow(shown);
    h_flex()
        .flex_shrink_0()
        .justify_center()
        .debug_selector(|| format!("{id}-toggle"))
        .child(
            Button::new(id, format!("{arrow} {title} · {count}")).on_click(move |_, _, cx| {
                if let Some(view) = view.upgrade() {
                    view.update(cx, |overview, cx| {
                        toggle(overview);
                        cx.notify();
                    });
                }
            }),
        )
        .into_any_element()
}

impl Render for TaskOverview {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity();
        let app = self.app.clone();
        let content = match app.update(cx, |app, cx| {
            app.render_task_overview(self, view, window, cx)
        }) {
            Ok(element) => element,
            Err(_) => div()
                .child("Task is no longer available.")
                .into_any_element(),
        };
        div()
            .size_full()
            .track_focus(&self.focus_handle)
            .child(content)
    }
}

impl Focusable for TaskOverview {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

type StepKey = (Uuid, String);

#[derive(Clone, PartialEq, Eq, Hash)]
enum PlanSection {
    Group(StepKey),
    Proposals(Uuid),
}

#[derive(Clone)]
struct Backlink {
    view: WeakEntity<TaskOverview>,
    section: Option<PlanSection>,
    key: StepKey,
    title: String,
    status: Status,
    anchor: ScrollAnchor,
}

// A proposal may belong to several steps or plans. The earliest position wins.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum PlanPosition {
    Current,
    Upcoming,
    Completed,
    Archived,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct PlanPositions {
    pub has_active_plan: bool,
    pub by_item: HashMap<u64, PlanPosition>,
}

impl PlanPositions {
    pub(crate) fn include(&mut self, document: &Document, archived: bool) {
        self.has_active_plan |= !archived;
        let mut use_next = !document.steps.iter().any(|step| step.status.current());
        for step in &document.steps {
            let position = if archived {
                PlanPosition::Archived
            } else if step.status == Status::Done {
                PlanPosition::Completed
            } else if step.status.current() || use_next {
                use_next = false;
                PlanPosition::Current
            } else {
                PlanPosition::Upcoming
            };
            for &id in &step.links {
                self.by_item
                    .entry(id)
                    .and_modify(|existing| *existing = position.min(*existing))
                    .or_insert(position);
            }
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct PlanLinks {
    items: HashMap<u64, ScrollAnchor>,
    steps: HashMap<u64, Vec<Backlink>>,
    pub positions: PlanPositions,
}

impl PlanLinks {
    pub fn anchor(&self, id: u64) -> Option<ScrollAnchor> {
        self.items.get(&id).cloned()
    }

    pub fn buttons(&self, id: u64) -> Vec<AnyElement> {
        self.steps
            .get(&id)
            .into_iter()
            .flatten()
            .map(|link| {
                let link = link.clone();
                let (icon, color, label) = link.status.style();
                let (icon, color) = if link.status.current() {
                    (icon, color)
                } else {
                    (IconName::ListTree, Color::Muted)
                };
                IconButton::new(
                    SharedString::from(format!("plan-back-{id}-{}-{}", link.key.0, link.key.1)),
                    icon,
                )
                .icon_color(color)
                .icon_size(IconSize::Small)
                .tooltip(Tooltip::text(format!(
                    "Show in Plan · {label} · {}",
                    link.title
                )))
                .on_click(move |_, window, cx| {
                    if let Some(section) = &link.section
                        && let Some(view) = link.view.upgrade()
                    {
                        view.update(cx, |overview, cx| {
                            overview.plans.sections.insert(section.clone(), true);
                            overview.plans.expanded.insert(link.key.clone());
                            cx.notify();
                        });
                    }
                    scroll_to_item(&link.anchor, window);
                })
                .into_any_element()
            })
            .collect()
    }
}

#[derive(Default)]
pub(crate) struct OverviewPlans {
    pub scroll: ScrollHandle,
    pub links: PlanLinks,
    previous_items: HashMap<u64, ScrollAnchor>,
    sections: HashMap<PlanSection, bool>,
    expanded: HashSet<StepKey>,
    step_anchors: HashMap<StepKey, ScrollAnchor>,
    markdown: HashMap<StepKey, Entity<Markdown>>,
    baseline: HashMap<Uuid, Document>,
    show_archived: bool,
    archive_error: Option<(Uuid, String)>,
}

impl OverviewPlans {
    fn begin_render(&mut self) {
        self.links.steps.clear();
        self.links.positions = PlanPositions::default();
        // A click can reveal a folded target on the next frame. Reuse its anchor
        // without keeping questions from a now-hidden plan in the overview.
        self.previous_items = std::mem::take(&mut self.links.items);
    }

    fn archive_toggle(&self, count: usize, view: WeakEntity<TaskOverview>) -> AnyElement {
        fold_toggle(
            "archived-plans",
            "Archived",
            count,
            self.show_archived,
            view,
            |overview| overview.plans.show_archived = !overview.plans.show_archived,
        )
    }

    pub(crate) fn item_anchor(&mut self, id: u64) -> ScrollAnchor {
        self.links
            .items
            .entry(id)
            .or_insert_with(|| {
                self.previous_items
                    .remove(&id)
                    .unwrap_or_else(|| ScrollAnchor::for_handle(self.scroll.clone()))
            })
            .clone()
    }
}

pub(crate) fn scroll_to_item(target: &ScrollAnchor, window: &mut Window) {
    let target = target.clone();
    // Folded groups have no anchor position until their next layout.
    window.on_next_frame(move |window, cx| {
        target.scroll_to(window, cx);
        window.on_next_frame(|window, _| window.refresh());
    });
}

impl Status {
    fn link_priority(self) -> u8 {
        match self {
            Self::InProgress => 0,
            Self::Waiting | Self::Blocked => 1,
            Self::Pending => 2,
            Self::Done => 3,
        }
    }

    fn emphasis(self) -> PlanEmphasis {
        match self {
            Self::Done => PlanEmphasis::Complete,
            Self::InProgress => PlanEmphasis::Active,
            Self::Pending | Self::Waiting | Self::Blocked => PlanEmphasis::Waiting,
        }
    }

    fn style(self) -> (IconName, Color, &'static str) {
        match self {
            Self::Pending => (IconName::Circle, Color::Muted, "Pending"),
            Self::InProgress => (IconName::ArrowCircle, Color::Accent, "In progress"),
            Self::Waiting => (IconName::Clock, Color::Warning, "Waiting"),
            Self::Blocked => (IconName::Warning, Color::Error, "Blocked"),
            Self::Done => (IconName::Check, Color::Success, "Done"),
        }
    }
}

fn change_label(before: &Document, step: &Step) -> Option<&'static str> {
    match before.step(&step.id) {
        None => Some("New"),
        Some(old) if old != step => Some("Updated"),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PlanEmphasis {
    Complete,
    Active,
    Waiting,
}

impl PlanEmphasis {
    fn text_style(self, theme: &theme::Theme) -> (Hsla, FontWeight) {
        match self {
            Self::Complete => (theme.colors().text_muted, FontWeight::NORMAL),
            Self::Waiting => (theme.colors().text, FontWeight::NORMAL),
            Self::Active => {
                let color = if theme.appearance().is_light() {
                    black()
                } else {
                    white()
                };
                (color, FontWeight::BOLD)
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum LinkState {
    Question,
    Assumed,
    Answered,
    YouDo,
    Proposal(Option<ItemStatus>),
    Resolved(InboxTodoKind, TodoOutcome),
}

impl LinkState {
    fn label(self) -> &'static str {
        match self {
            Self::Question => "Question",
            Self::Assumed => "Assumed",
            Self::Answered => "Answered",
            Self::YouDo => "You do",
            Self::Proposal(None) => "Open",
            Self::Proposal(Some(status)) => status.label(),
            Self::Resolved(_, TodoOutcome::Completed) => "Done",
            Self::Resolved(_, TodoOutcome::Skipped) => "Skipped",
            Self::Resolved(_, TodoOutcome::Dismissed) => "Dismissed",
        }
    }

    fn working(self) -> bool {
        matches!(self, Self::Proposal(Some(ItemStatus::Working)))
    }

    fn needs_user(self) -> bool {
        matches!(self, Self::Question | Self::YouDo)
    }

    fn icon(self) -> (IconName, Color) {
        let icon = match self {
            Self::Question | Self::Assumed | Self::Answered => IconName::CircleHelp,
            Self::YouDo | Self::Resolved(InboxTodoKind::UserTask, _) => IconName::Person,
            Self::Proposal(_) | Self::Resolved(InboxTodoKind::Proposal, _) => IconName::ListTodo,
        };
        let color = if self.needs_user() {
            Color::Warning
        } else {
            Color::Accent
        };
        (icon, color)
    }

    fn emphasis(self, step: Status) -> PlanEmphasis {
        match self {
            Self::Answered | Self::Resolved(..) => PlanEmphasis::Complete,
            Self::Question | Self::Proposal(Some(ItemStatus::Working)) => PlanEmphasis::Active,
            Self::Assumed => PlanEmphasis::Waiting,
            // A user action can unblock a current step or outlive a completed one.
            Self::YouDo if step != Status::Pending => PlanEmphasis::Active,
            Self::Proposal(_) if matches!(step, Status::InProgress | Status::Done) => {
                PlanEmphasis::Active
            }
            Self::YouDo | Self::Proposal(_) => PlanEmphasis::Waiting,
        }
    }
}

struct ItemLabel {
    title: String,
    state: LinkState,
}

struct PlanLink<'a> {
    primary: &'a Step,
    item: Option<ItemLabel>,
}

fn plan_links(
    document: &Document,
    mut lookup: impl FnMut(u64) -> Option<ItemLabel>,
) -> HashMap<u64, PlanLink<'_>> {
    let mut links = HashMap::new();
    for step in &document.steps {
        for &id in &step.links {
            let link = links.entry(id).or_insert_with(|| PlanLink {
                primary: step,
                item: lookup(id),
            });
            // Equal priorities keep the first step in the plan, even across groups.
            if step.status.link_priority() < link.primary.status.link_priority() {
                link.primary = step;
            }
        }
    }
    links
}

impl AgentiumApp {
    fn plan_item(&self, task: Uuid, id: u64, cx: &App) -> Option<ItemLabel> {
        if let Some(question) = self
            .inbox_questions
            .iter()
            .find(|question| question.id == id && question.hub_task == Some(task))
        {
            return Some(ItemLabel {
                title: question.question.clone(),
                state: if question.resolution.is_some() {
                    LinkState::Answered
                } else if question.assumed {
                    LinkState::Assumed
                } else {
                    LinkState::Question
                },
            });
        }
        let todos = self.inbox_todos.read(cx);
        let item = todos.item(id).filter(|item| item.task_id == Some(task))?;
        let state = match &item.resolution {
            Some(resolution) => LinkState::Resolved(item.kind, resolution.outcome),
            None if item.kind == InboxTodoKind::UserTask => LinkState::YouDo,
            None => LinkState::Proposal(todos.status(item, |asker| {
                self.tab_for_asker(asker, cx)
                    .and_then(|tab| tab.live())
                    .is_some_and(|(arena, _, tab)| {
                        matches!(
                            self.tab_info(tab.as_ref(), &arena, cx).state,
                            Some("running" | "permission")
                        )
                    })
            })),
        };
        Some(ItemLabel {
            title: item.title.clone(),
            state,
        })
    }

    pub(crate) fn render_plans(
        &mut self,
        task: Uuid,
        overview: &mut TaskOverview,
        view: &Entity<TaskOverview>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let mut elements = Vec::new();
        let colors = cx.theme().colors().clone();
        if let Some(error) = self
            .plans
            .load_error
            .clone()
            .or_else(|| self.plans.writer.failure().map(|error| error.to_string()))
        {
            elements.push(
                div()
                    .text_sm()
                    .text_color(cx.theme().status().error)
                    .child(error)
                    .when(self.plans.load_error.is_none(), |row| {
                        row.child(Button::new("retry-plans", "Retry").on_click(cx.listener(
                            |this, _, _, cx| {
                                this.save_plan_view(cx);
                                cx.notify();
                            },
                        )))
                    })
                    .into_any_element(),
            );
        }
        let state = &mut overview.plans;
        state.begin_render();
        // Folding a plan or hiding the archive must not change the To do list.
        let mut archived_count = 0;
        for plan in self.plans.for_task(task, true) {
            state.links.positions.include(&plan.document, plan.archived);
            archived_count += usize::from(plan.archived);
        }
        if archived_count == 0 {
            state.show_archived = false;
        }
        let mut plans: Vec<_> = self
            .plans
            .for_task(task, state.show_archived)
            .map(|plan| {
                let tab = self
                    .tab_for_asker(&plan.owner, cx)
                    .and_then(|tab| tab.live());
                let name = tab
                    .as_ref()
                    .map(|(arena, _, item)| self.tab_info(item.as_ref(), arena, cx).title);
                (plan.clone(), name)
            })
            .collect();
        plans.sort_by_key(|(plan, name)| (plan.archived, name.is_none()));
        if plans.is_empty() && archived_count == 0 {
            return elements;
        }
        elements.push(crate::overview_section_header("Plans", &colors).into_any_element());
        let style = QuestionTextStyles::new(window, cx);
        let mut archived_heading =
            (archived_count > 0).then(|| state.archive_toggle(archived_count, view.downgrade()));
        for (plan, name) in plans {
            if plan.archived {
                elements.extend(archived_heading.take());
            }
            let id = plan.id;
            let closed = name.is_none();
            let collapsed = plan.collapsed.unwrap_or(closed || plan.archived);
            let name = name.unwrap_or_else(|| format!("{} (closed)", plan.name));
            let card = PlanCard {
                plan: &plan,
                name: &name,
                restore_conflict: if plan.archived {
                    self.plans
                        .active_for_owner(task, &plan.owner)
                        .map(|active| active.document.goal.as_str())
                } else {
                    None
                },
                collapsed,
                links: plan_links(&plan.document, |id| self.plan_item(task, id, cx)),
                view: view.downgrade(),
                style: &style,
            };
            let owner = plan.owner.clone();
            let revision = plan.revision;
            let archive = !plan.archived;
            let overview = view.downgrade();
            let mut element = card.render(
                state,
                cx.listener(move |this, _, _, cx| {
                    if let Some(plan) = this.plans.entries.iter_mut().find(|plan| plan.id == id) {
                        plan.collapsed = Some(!collapsed);
                        this.save_plan_view(cx);
                        cx.notify();
                    }
                }),
                cx.listener(move |this, _, _, cx| {
                    let error = match this.plans.set_archived(task, id, revision, &owner, archive) {
                        Ok(_) => {
                            this.save_plan_view(cx);
                            None
                        }
                        Err(error) => Some((id, error.to_string())),
                    };
                    if let Some(view) = overview.upgrade() {
                        view.update(cx, |view, cx| {
                            view.plans.archive_error = error;
                            cx.notify();
                        });
                    }
                    cx.notify();
                }),
                cx,
            );
            if !collapsed && plan.seen.as_ref() != Some(&plan.document) {
                let app = cx.weak_entity();
                element = element.on_children_prepainted(move |bounds, window, cx| {
                    if window.is_window_active()
                        && bounds
                            .iter()
                            .any(|child| window.content_mask().bounds.intersects(child))
                    {
                        let app = app.clone();
                        cx.defer(move |cx| {
                            if let Some(app) = app.upgrade() {
                                app.update(cx, |app, cx| {
                                    if let Some(plan) =
                                        app.plans.entries.iter_mut().find(|plan| plan.id == id)
                                        && plan.revision == revision
                                        && plan.seen.as_ref() != Some(&plan.document)
                                    {
                                        plan.seen = Some(plan.document.clone());
                                        app.save_plan_view(cx);
                                    }
                                });
                            }
                        });
                    }
                });
            }
            elements.push(element.into_any_element());
        }
        elements.extend(archived_heading);
        elements
    }

    fn save_plan_view(&mut self, cx: &mut Context<Self>) {
        self.plans.save(cx);
        if let Some(write) = self.plans.writer.last() {
            cx.spawn(async move |this, cx| {
                if write.await.is_err()
                    && let Some(app) = this.upgrade()
                {
                    app.update(cx, |_, cx| cx.notify());
                }
            })
            .detach();
        }
    }
}

struct PlanCard<'a> {
    plan: &'a Plan,
    name: &'a str,
    restore_conflict: Option<&'a str>,
    collapsed: bool,
    links: HashMap<u64, PlanLink<'a>>,
    view: WeakEntity<TaskOverview>,
    style: &'a QuestionTextStyles,
}

impl PlanCard<'_> {
    fn primary_items(&self, step: &Step) -> impl Iterator<Item = (u64, LinkState)> {
        step.links.iter().filter_map(|id| {
            let link = self.links.get(id)?;
            if link.primary.id != step.id {
                return None;
            }
            Some((*id, link.item.as_ref()?.state))
        })
    }

    fn working(&self, step: &Step) -> bool {
        step.status == Status::InProgress
            || (step.status != Status::Done
                && self.primary_items(step).any(|(_, item)| item.working()))
    }

    fn in_summary(&self, step: &Step) -> bool {
        step.status.current() || self.working(step)
    }

    fn render(
        &self,
        state: &mut OverviewPlans,
        toggle: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
        archive: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
        cx: &mut App,
    ) -> Div {
        let plan = self.plan;
        let id = plan.id;
        let collapsed = self.collapsed;
        let colors = cx.theme().colors().clone();
        let document = &plan.document;
        let done = document
            .steps
            .iter()
            .filter(|step| step.status == Status::Done)
            .count();
        let before = state
            .baseline
            .entry(id)
            .or_insert_with(|| plan.seen.clone().unwrap_or_else(|| document.clone()))
            .clone();
        let changed = !plan.archived && before != *document;
        let action = if plan.archived {
            "Unarchive"
        } else {
            "Archive"
        };
        let tooltip = match self.restore_conflict {
            Some(goal) => format!("Archive “{goal}” before restoring this plan"),
            None => format!("{action} this plan"),
        };
        let mut card = v_flex()
            .min_w_0()
            .flex_shrink_0()
            .gap_1()
            .p_2()
            .border_1()
            .border_color(colors.border_variant)
            .rounded_md()
            .bg(colors.element_background)
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .id(SharedString::from(format!("plan-{id}")))
                            .cursor_pointer()
                            .hover(|row| row.bg(colors.element_hover))
                            .debug_selector(|| format!("plan-heading-{id}"))
                            .on_click(toggle)
                            .child(
                                Icon::new(if collapsed {
                                    IconName::ChevronRight
                                } else {
                                    IconName::ChevronDown
                                })
                                .size(IconSize::Small),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(self.name.to_owned()),
                            )
                            .when(changed, |row| {
                                row.child(
                                    div()
                                        .text_xs()
                                        .text_color(colors.text_accent)
                                        .child("Updated"),
                                )
                            })
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(colors.text_muted)
                                    .child(format!("{done}/{}", document.steps.len())),
                            ),
                    )
                    .when(
                        !collapsed
                            && document
                                .steps
                                .iter()
                                .any(|step| step.group_title().is_some()),
                        |row| row.child(self.expand_all_button(state)),
                    )
                    .child(
                        div()
                            .flex_none()
                            .debug_selector(|| format!("plan-archive-{id}"))
                            .child(
                                Button::new(
                                    SharedString::from(format!("plan-archive-{id}")),
                                    action,
                                )
                                .label_size(LabelSize::Small)
                                .disabled(self.restore_conflict.is_some())
                                .tooltip(Tooltip::text(tooltip))
                                .on_click(archive),
                            ),
                    ),
            )
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .when(collapsed, |row| row.truncate())
                    .child(document.goal.clone()),
            );
        if let Some((error_id, message)) = &state.archive_error
            && *error_id == id
        {
            card = card.child(
                div()
                    .text_xs()
                    .text_color(cx.theme().status().error)
                    .child(message.clone()),
            );
        }
        if plan.archived && collapsed {
            return card;
        }
        if !collapsed {
            card = card.child(
                div()
                    .text_sm()
                    .text_color(colors.text_muted)
                    .child(document.approach.clone()),
            );
            let removed = before
                .steps
                .iter()
                .filter(|step| document.step(&step.id).is_none())
                .count();
            if removed > 0 {
                card = card.child(
                    div()
                        .text_xs()
                        .text_color(colors.text_accent)
                        .child(format!("Removed · {removed}")),
                );
            }
        }
        let next = if document.steps.iter().any(|step| self.working(step)) {
            None
        } else {
            document
                .steps
                .iter()
                .find(|step| step.status != Status::Done)
        };
        for steps in document.groups() {
            let Some(first) = steps.first() else { continue };
            let mut section = None;
            let mut open = !collapsed;
            let mut explicitly_closed = false;
            if let Some(title) = first.group_title() {
                let key = PlanSection::Group((id, first.id.clone()));
                if collapsed {
                    if steps.iter().any(|step| self.in_summary(step)) {
                        // A previously hidden group must not hide the summary on reopening.
                        if state.sections.get(&key) == Some(&false) {
                            state.sections.remove(&key);
                        }
                        card = card.child(
                            div()
                                .mt_1()
                                .text_xs()
                                .text_color(colors.text_muted)
                                .child(title.to_owned()),
                        );
                    }
                } else {
                    let working = steps.iter().any(|step| self.working(step));
                    let questions = steps
                        .iter()
                        .flat_map(|step| self.primary_items(step))
                        .any(|(_, item)| matches!(item, LinkState::Question));
                    let preference = state.sections.get(&key).copied();
                    explicitly_closed = preference == Some(false);
                    open = preference.unwrap_or_else(|| {
                        working
                            || questions
                            || next.is_some_and(|step| {
                                steps.iter().any(|candidate| candidate.id == step.id)
                            })
                    });
                    let header = self.section_header(key.clone(), title, steps.len(), open, cx);
                    card = card.child(self.group_labels(header, steps, working, &before, open, cx));
                    section = Some(key);
                }
            }
            for step in steps {
                if collapsed && !self.in_summary(step) {
                    continue;
                }
                let anchor = self.register_step(step, section.as_ref(), state);
                if !explicitly_closed && (open || self.in_summary(step)) {
                    card =
                        card.child(self.render_plan_step(step, &before, anchor, !open, state, cx));
                }
            }
        }
        if !plan.proposals.is_empty() {
            if collapsed {
                return card.child(
                    div()
                        .text_xs()
                        .text_color(colors.text_muted)
                        .child(format!("Proposed changes · {}", plan.proposals.len())),
                );
            }
            let section = PlanSection::Proposals(id);
            let open = state.sections.get(&section).copied().unwrap_or(false);
            card = card.child(self.section_header(
                section,
                "Proposed changes",
                plan.proposals.len(),
                open,
                cx,
            ));
            if open {
                for proposal in &plan.proposals {
                    card = card.child(
                        div()
                            .debug_selector(|| format!("plan-proposal-{}", proposal.id))
                            .ml_5()
                            .text_sm()
                            .child(format!("{} · {}", proposal.author, proposal.message)),
                    );
                }
            }
        }
        card
    }

    fn expand_all_button(&self, state: &OverviewPlans) -> Div {
        let id = self.plan.id;
        let steps: Vec<_> = self
            .plan
            .document
            .steps
            .iter()
            .map(|step| (id, step.id.clone()))
            .collect();
        let mut sections: Vec<_> = self
            .plan
            .document
            .groups()
            .filter_map(|group| group.first().filter(|step| step.group_title().is_some()))
            .map(|first| PlanSection::Group((id, first.id.clone())))
            .collect();
        if !self.plan.proposals.is_empty() {
            sections.push(PlanSection::Proposals(id));
        }
        let expanded = steps.iter().all(|key| state.expanded.contains(key))
            && sections
                .iter()
                .all(|key| state.sections.get(key) == Some(&true));
        let view = self.view.clone();
        div()
            .flex_none()
            .debug_selector(|| "plan-expand-all".into())
            .child(
                Button::new(
                    SharedString::from(format!("plan-expand-{id}")),
                    if expanded { "Reset view" } else { "Expand all" },
                )
                .label_size(LabelSize::Small)
                .on_click(move |_, _, cx| {
                    if let Some(view) = view.upgrade() {
                        view.update(cx, |overview, cx| {
                            let plans = &mut overview.plans;
                            if expanded {
                                for key in &steps {
                                    plans.expanded.remove(key);
                                }
                                for key in &sections {
                                    plans.sections.remove(key);
                                }
                            } else {
                                plans.expanded.extend(steps.iter().cloned());
                                plans
                                    .sections
                                    .extend(sections.iter().cloned().map(|key| (key, true)));
                            }
                            cx.notify();
                        });
                    }
                }),
            )
    }

    fn section_header(
        &self,
        section: PlanSection,
        title: &str,
        count: usize,
        open: bool,
        cx: &App,
    ) -> Stateful<Div> {
        let colors = cx.theme().colors();
        let view = self.view.clone();
        let name = match &section {
            PlanSection::Group((_, first)) => format!("plan-group-{first}"),
            PlanSection::Proposals(_) => "plan-proposals".to_owned(),
        };
        h_flex()
            .id(SharedString::from(format!("{name}-{}", self.plan.id)))
            .debug_selector(|| name)
            .border_t_1()
            .border_color(colors.border_variant)
            .min_w_0()
            .py_1()
            .gap_1()
            .text_xs()
            .cursor_pointer()
            .hover(|row| row.bg(colors.element_hover))
            .tooltip(Tooltip::text(title.to_owned()))
            .on_click(move |_, _, cx| {
                if let Some(view) = view.upgrade() {
                    view.update(cx, |overview, cx| {
                        overview.plans.sections.insert(section.clone(), !open);
                        cx.notify();
                    });
                }
            })
            .child(
                Icon::new(if open {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                })
                .size(IconSize::Small)
                .color(Color::Muted),
            )
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(title.to_owned()),
            )
            .child(
                div()
                    .flex_none()
                    .text_color(colors.text_muted)
                    .child(format!("· {count}")),
            )
            .child(div().flex_1())
    }

    fn group_labels(
        &self,
        mut header: Stateful<Div>,
        steps: &[Step],
        working: bool,
        before: &Document,
        open: bool,
        cx: &App,
    ) -> Stateful<Div> {
        let colors = cx.theme().colors();
        let status = cx.theme().status();
        if steps.iter().all(|step| step.status == Status::Done) {
            header = header.text_color(colors.text_muted);
        }
        let mut labels = h_flex()
            .flex_none()
            .max_w(relative(0.55))
            .flex_wrap()
            .justify_end()
            .gap_x_2()
            .text_xs()
            .min_w_0();
        if !open
            && steps
                .iter()
                .any(|step| change_label(before, step).is_some())
        {
            labels = labels.child(div().text_color(colors.text_accent).child("Updated"));
        }
        if working {
            labels = labels.child(div().text_color(colors.text_accent).child("Working"));
        }
        for kind in [LinkState::Question, LinkState::YouDo] {
            let mut ids = steps
                .iter()
                .flat_map(|step| self.primary_items(step))
                .filter(|(_, item)| *item == kind)
                .map(|(id, _)| id);
            if let Some(id) = ids.next() {
                let kind = kind.label();
                let others = ids.count();
                let text = if others == 0 {
                    format!("{kind} #{id}")
                } else {
                    format!("{kind} · {}", others + 1)
                };
                labels = labels.child(
                    div()
                        .debug_selector(|| format!("plan-request-{id}"))
                        .text_color(status.warning)
                        .child(text),
                );
            }
        }
        for (condition, color) in [
            (Status::Waiting, status.warning),
            (Status::Blocked, status.error),
        ] {
            let mut matches = steps.iter().filter(|step| step.status == condition);
            if let Some(step) = matches.next() {
                let count = 1 + matches.count();
                labels = labels.child(
                    div()
                        .debug_selector(|| format!("plan-status-{}", step.id))
                        .text_color(color)
                        .child(format!("{} {count}", condition.style().2)),
                );
            }
        }
        header.child(labels)
    }

    fn register_step(
        &self,
        step: &Step,
        section: Option<&PlanSection>,
        state: &mut OverviewPlans,
    ) -> ScrollAnchor {
        // A To do can point into a closed group. Keep the same anchor through
        // the layout that opens the group so the jump lands on the step.
        let key = (self.plan.id, step.id.clone());
        let anchor = state
            .step_anchors
            .entry(key.clone())
            .or_insert_with(|| ScrollAnchor::for_handle(state.scroll.clone()))
            .clone();
        for &id in &step.links {
            if self.links.get(&id).is_some_and(|link| link.item.is_some()) {
                state.item_anchor(id);
                if !self.plan.archived {
                    state.links.steps.entry(id).or_default().push(Backlink {
                        key: key.clone(),
                        section: section.cloned(),
                        view: self.view.clone(),
                        title: format!("{} · {}", self.name, step.title),
                        status: step.status,
                        anchor: anchor.clone(),
                    });
                }
            }
        }
        anchor
    }

    fn render_plan_step(
        &self,
        step: &Step,
        before: &Document,
        anchor: ScrollAnchor,
        collapsed: bool,
        state: &mut OverviewPlans,
        cx: &mut App,
    ) -> AnyElement {
        let plan = self.plan;
        let key = (plan.id, step.id.clone());
        let expanded = !collapsed && state.expanded.contains(&key);
        let done = step.status == Status::Done;
        let grouped = step.group_title().is_some() && !collapsed;
        let summary = self.in_summary(step);
        let folded = !expanded && !collapsed && (done || grouped);
        let has_details = grouped
            || step.description.is_some()
            || (done && (step.reason.is_some() || !step.links.is_empty()));
        let colors = cx.theme().colors().clone();
        let working = self.working(step);
        let (icon, color, label) = match step.status {
            Status::Pending if working => Status::InProgress.style(),
            status => status.style(),
        };
        let emphasis = if working {
            PlanEmphasis::Active
        } else {
            step.status.emphasis()
        };
        let (text_color, weight) = emphasis.text_style(cx.theme());
        // Keep the controls centered on the first line when the title wraps.
        let line_height = rems_from_px(23_f32);
        let first_line = || h_flex().flex_none().h(line_height).justify_center();
        let mut title = h_flex()
            .id("plan-step-title")
            .gap_1()
            .items_start()
            .line_height(line_height)
            .text_color(text_color)
            .font_weight(weight)
            .min_w_0()
            .child(
                first_line()
                    .w_4()
                    .debug_selector(|| format!("plan-icon-{}", step.id))
                    .child(Icon::new(icon).color(color).size(IconSize::Small)),
            )
            .child(
                div()
                    .id("step-title")
                    .flex_1()
                    .min_w_0()
                    .text_sm()
                    .debug_selector(|| format!("plan-title-{}", step.id))
                    .when(collapsed || folded, |row| row.truncate().line_clamp(1))
                    .when(folded, |row| row.tooltip(Tooltip::text(step.title.clone())))
                    .child(step.title.clone()),
            )
            .when_some(change_label(before, step), |row, change| {
                row.child(div().text_xs().child(change))
            })
            .when(
                step.status.current() && !(grouped && step.status == Status::InProgress),
                |row| row.child(div().text_xs().child(label)),
            );
        if grouped && folded {
            let user = self
                .primary_items(step)
                .any(|(_, item)| item == LinkState::YouDo);
            let count = self
                .primary_items(step)
                .filter(|(_, item)| matches!(item, LinkState::Proposal(_)) && !item.working())
                .count();
            if user && !summary {
                title = title.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().status().warning)
                        .child("You do"),
                );
            } else if count > 0 {
                title = title.child(
                    div()
                        .text_xs()
                        .text_color(colors.text_muted)
                        .child(format!("To do {count}")),
                );
            }
        }
        if has_details && !collapsed {
            let toggle = key.clone();
            let overview = self.view.clone();
            title = title
                .cursor_pointer()
                .hover(|row| row.bg(colors.element_hover))
                .on_click(move |_, _, cx| {
                    if let Some(overview) = overview.upgrade() {
                        overview.update(cx, |overview, cx| {
                            if !overview.plans.expanded.remove(&toggle) {
                                overview.plans.expanded.insert(toggle.clone());
                            }
                            cx.notify();
                        });
                    }
                });
            title = title.child(
                first_line()
                    .debug_selector(|| format!("plan-disclosure-{}", step.id))
                    .child(
                        Icon::new(if expanded {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .size(IconSize::Small)
                        .color(Color::Muted),
                    ),
            );
        }
        let mut row = v_flex()
            .min_w_0()
            .gap_1()
            .py_0p5()
            .id(SharedString::from(format!(
                "plan-step-{}-{}",
                plan.id, step.id
            )))
            .debug_selector(|| format!("plan-step-{}", step.id))
            .anchor_scroll(Some(anchor))
            .when(step.group_title().is_some() && !self.collapsed, |row| {
                row.ml_5()
            })
            .when(working, |row| {
                row.bg(colors.text_accent.opacity(0.10))
                    .border_l_2()
                    .border_color(colors.text_accent)
                    .rounded_sm()
            })
            .child(title)
            .when_some(
                step.reason.as_ref().filter(|_| !folded || summary),
                |row, reason| {
                    row.child(
                        div()
                            .debug_selector(|| format!("plan-reason-{}", step.id))
                            .ml_5()
                            .text_xs()
                            .text_color(text_color)
                            .child(reason.clone()),
                    )
                },
            );
        if expanded && let Some(description) = &step.description {
            if state
                .markdown
                .get(&key)
                .is_none_or(|markdown| markdown.read(cx).source().as_ref() != description.as_str())
            {
                let markdown =
                    cx.new(|cx| Markdown::new(description.clone().into(), None, None, cx));
                state.markdown.insert(key.clone(), markdown);
            }
            if let Some(markdown) = state.markdown.get(&key) {
                row = row.child(div().min_w_0().pl_5().child(MarkdownElement::new(
                    markdown.clone(),
                    self.style.option_label.clone(),
                )));
            }
        }
        let mut references = Vec::new();
        for &id in &step.links {
            let Some(link) = self.links.get(&id) else {
                continue;
            };
            let primary = link.primary.id == step.id;
            let Some(item) = &link.item else {
                if !collapsed && !folded {
                    let missing = div().text_xs().text_color(colors.text_muted);
                    if primary {
                        row = row.child(missing.pl_5().child(format!("#{id} unavailable")));
                    } else {
                        references.push(missing.child(format!("#{id}")).into_any_element());
                    }
                }
                continue;
            };
            let target = state.item_anchor(id);
            let preview =
                primary && (item.state.working() || matches!(item.state, LinkState::Question));
            let show_request = summary && item.state.needs_user();
            if (collapsed || folded) && !(show_request || (preview && (collapsed || grouped))) {
                continue;
            }
            let button = self.link_button(step, id, item, target);
            if !primary {
                references.push(
                    button
                        .debug_selector(|| format!("plan-ref-{}-{id}", step.id))
                        .flex_none()
                        .text_color(colors.text_muted)
                        .hover(|row| row.underline().text_color(colors.text))
                        .child(format!("#{id}"))
                        .into_any_element(),
                );
                continue;
            }
            let (icon, icon_color) = item.state.icon();
            let (text_color, weight) = item.state.emphasis(step.status).text_style(cx.theme());
            row = row.child(
                button
                    .debug_selector(|| format!("plan-full-{}-{id}", step.id))
                    .hover(|row| row.bg(colors.element_hover))
                    .pl_5()
                    .min_w_0()
                    .gap_1()
                    .text_color(text_color)
                    .font_weight(weight)
                    .child(Icon::new(icon).size(IconSize::Small).color(icon_color))
                    .child(format!("#{id}"))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(item.title.clone()),
                    )
                    .when(!(grouped && folded && item.state.working()), |row| {
                        row.child(item.state.label())
                    }),
            );
        }
        if !references.is_empty() {
            row = row.child(h_flex().pl_5().gap_x_2().flex_wrap().children(references));
        }
        row.into_any_element()
    }

    fn link_button(
        &self,
        step: &Step,
        id: u64,
        item: &ItemLabel,
        target: ScrollAnchor,
    ) -> Stateful<Div> {
        let overview = self.view.clone();
        let link_state = item.state;
        h_flex()
            .text_xs()
            .id(SharedString::from(format!(
                "plan-link-{}-{}-{id}",
                self.plan.id, step.id
            )))
            .cursor_pointer()
            .tooltip(Tooltip::text(format!(
                "{} · {}",
                item.title,
                link_state.label()
            )))
            .on_click(move |_, window, cx| {
                if let Some(overview) = overview.upgrade() {
                    overview.update(cx, |overview, cx| {
                        match link_state {
                            LinkState::Answered => overview.show_answered_questions = true,
                            LinkState::Question | LinkState::Assumed => {}
                            _ => {
                                if let Some(todos) = &overview.todo_view {
                                    todos.update(cx, |todos, cx| todos.reveal(id, cx));
                                }
                            }
                        }
                        cx.notify();
                    });
                    scroll_to_item(&target, window);
                }
            })
    }
}

#[cfg(test)]
mod tests {
    use super::{
        InboxTodoKind, ItemLabel, ItemStatus, LinkState, OverviewPlans, Plan, PlanCard,
        PlanEmphasis, QuestionTextStyles, Status, TaskOverview, TodoOutcome, change_label,
        plan_links,
    };
    use crate::{InboxAsker, PrStatus};
    use gpui::{
        AppContext as _, Context, Entity, FontWeight, InteractiveElement, IntoElement, Modifiers,
        ParentElement as _, Render, Styled, Subscription, TestAppContext, VisualTestContext,
        WeakEntity, Window, px,
    };
    use ui::{Color, IconName};
    use uuid::Uuid;

    #[test]
    fn plan_text_prioritizes_actionable_work_in_both_appearances() -> anyhow::Result<()> {
        let registry = theme::ThemeRegistry::new(Box::new(assets::Assets));
        theme_settings::load_bundled_themes(&registry);
        for name in ["Ayu Dark", "Ayu Light"] {
            let theme = registry.get(name)?;
            let (active, weight) = Status::InProgress.emphasis().text_style(&theme);
            let (waiting, waiting_weight) = Status::Pending.emphasis().text_style(&theme);
            let (done, done_weight) = Status::Done.emphasis().text_style(&theme);
            assert_eq!(weight, FontWeight::BOLD);
            assert_eq!(waiting_weight, FontWeight::NORMAL);
            assert_eq!(done_weight, FontWeight::NORMAL);
            if theme.appearance().is_light() {
                assert!(active.l < waiting.l && waiting.l < done.l);
            } else {
                assert!(active.l > waiting.l && waiting.l > done.l);
            }
        }
        Ok(())
    }

    #[test]
    fn link_icons_identify_the_work_and_emphasis_tracks_its_availability() {
        use PlanEmphasis::{Active, Complete, Waiting};

        let user = LinkState::YouDo;
        let requested = LinkState::Proposal(Some(ItemStatus::Requested));
        let working = LinkState::Proposal(Some(ItemStatus::Working));
        let done = LinkState::Resolved(InboxTodoKind::UserTask, TodoOutcome::Completed);
        assert_eq!(user.icon(), (IconName::Person, Color::Warning));
        assert_eq!(requested.icon(), (IconName::ListTodo, Color::Accent));
        assert_eq!(
            LinkState::Question.icon(),
            (IconName::CircleHelp, Color::Warning)
        );
        assert_eq!(done.icon().0, user.icon().0);
        assert_eq!(user.emphasis(Status::Done), Active);
        assert_eq!(user.emphasis(Status::Pending), Waiting);
        assert_eq!(requested.emphasis(Status::Pending), Waiting);
        assert_eq!(requested.emphasis(Status::InProgress), Active);
        assert_eq!(working.emphasis(Status::Pending), Active);
        assert_eq!(done.emphasis(Status::Waiting), Complete);
        assert_eq!(LinkState::Question.emphasis(Status::Blocked), Active);
        assert_eq!(LinkState::Answered.emphasis(Status::InProgress), Complete);
        assert_eq!(LinkState::Assumed.emphasis(Status::Blocked), Waiting);
    }

    #[test]
    fn proposals_follow_every_current_step_and_the_first_unfinished_step_per_plan() -> anyhow::Result<()> {
        use super::PlanPosition::{Archived, Completed, Current, Upcoming};
        use super::PlanPositions;

        let mut positions = PlanPositions::default();
        let archive = serde_json::from_value(serde_json::json!({
            "goal":"Old", "approach":"Previous release",
            "steps":[{"id":"old","title":"Old","status":"in_progress","links":[1,2,3,4]}]
        }))?;
        positions.include(&archive, true);
        assert!(!positions.has_active_plan);
        let rollout = serde_json::from_value(serde_json::json!({
            "goal":"Roll out", "approach":"Test before release",
            "steps":[
                {"id":"first","title":"Prepare","status":"done","links":[2,3,4]},
                {"id":"next","title":"Test","status":"pending","links":[3,5]},
                {"id":"later","title":"Release","status":"pending","links":[4,5,6]}
            ]
        }))?;
        positions.include(&rollout, false);
        assert!(positions.has_active_plan);
        let checks = serde_json::from_value(serde_json::json!({
            "goal":"Verify", "approach":"Run in parallel",
            "steps":[
                {"id":"later","title":"Later","status":"pending","links":[7]},
                {"id":"blocked","title":"Access","status":"blocked","reason":"Token","links":[6]},
                {"id":"wait","title":"CI","status":"waiting","links":[8]},
                {"id":"run","title":"Test","status":"in_progress","links":[9]}
            ]
        }))?;
        positions.include(&checks, false);
        positions.include(&archive, true);
        assert_eq!(positions.by_item, std::collections::HashMap::from([
            (1, Archived), (2, Completed), (3, Current), (4, Upcoming), (5, Current),
            (6, Current), (7, Upcoming), (8, Current), (9, Current),
        ]));
        Ok(())
    }

    #[test]
    fn each_item_uses_its_highest_priority_step_in_plan_order() -> anyhow::Result<()> {
        let document = serde_json::from_value(serde_json::json!({
            "goal":"Upgrade", "approach":"Try dev first",
            "steps":[
                {"id":"first","title":"First","status":"done","links":[1,2,3,4]},
                {"id":"next","title":"Next","status":"pending","links":[2,3,4]},
                {"id":"blocked","title":"Blocked","status":"blocked","reason":"Check","links":[3,4]},
                {"id":"wait","title":"Wait","status":"waiting","links":[3,4]},
                {"id":"run","title":"Run","status":"in_progress","group":"Other","links":[4]},
                {"id":"parallel","title":"Parallel","status":"in_progress","links":[4]}
            ]
        }))?;
        let mut lookups = 0;
        let links = plan_links(&document, |_| {
            lookups += 1;
            None
        });
        assert_eq!(lookups, 4);
        for (id, step) in [(1, "first"), (2, "next"), (3, "blocked"), (4, "run")] {
            assert_eq!(
                links.get(&id).map(|link| link.primary.id.as_str()),
                Some(step)
            );
        }
        Ok(())
    }

    struct Example {
        plan: Plan,
        restore_conflict: bool,
        view: Entity<TaskOverview>,
        _subscription: Subscription,
    }

    impl Render for Example {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let style = QuestionTextStyles::new(window, cx);
            let card = PlanCard {
                name: "Claude",
                restore_conflict: self.restore_conflict.then_some("Next plan"),
                collapsed: self.plan.collapsed.unwrap_or(self.plan.archived),
                plan: &self.plan,
                links: plan_links(&self.plan.document, |id| {
                    Some(ItemLabel {
                        title: format!("Linked item {id}"),
                        state: match id {
                            2102 => LinkState::Proposal(Some(ItemStatus::Working)),
                            2086 => LinkState::Answered,
                            1141 => LinkState::YouDo,
                            2192 => LinkState::Proposal(None),
                            _ => LinkState::Question,
                        },
                    })
                }),
                view: self.view.downgrade(),
                style: &style,
            };
            let toggle = cx.listener(|this, _, _, cx| {
                this.plan.collapsed = Some(!this.plan.collapsed.unwrap_or(this.plan.archived));
                cx.notify();
            });
            let archive = cx.listener(|this, _, _, cx| {
                this.plan.archived = !this.plan.archived;
                cx.notify();
            });
            let view = self.view.downgrade();
            self.view.update(cx, |overview, cx| {
                let state = &mut overview.plans;
                state.begin_render();
                let mut column = ui::v_flex().w(px(360.));
                if self.plan.archived {
                    column = column.child(state.archive_toggle(1, view));
                    if !state.show_archived {
                        return column;
                    }
                }
                let column = column.child(card.render(state, toggle, archive, cx));
                let backlinks = state.links.buttons(1141);
                if backlinks.is_empty() {
                    column
                } else {
                    column.child(
                        ui::h_flex()
                            .debug_selector(|| "plan-backlink-1141".into())
                            .children(backlinks)
                            .w(px(20.)),
                    )
                }
            })
        }
    }

    fn test_overview(cx: &mut TestAppContext) -> Entity<TaskOverview> {
        cx.update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
        });
        cx.new(|cx| TaskOverview {
            scope: None,
            app: WeakEntity::new_invalid(),
            focus_handle: cx.focus_handle(),
            todo_view: None,
            show_answered_questions: false,
            show_merged_prs: false,
            plans: OverviewPlans::default(),
            _subscription: Subscription::new(|| {}),
        })
    }

    fn open_plan(
        cx: &mut TestAppContext,
        steps: serde_json::Value,
    ) -> (Entity<Example>, &mut VisualTestContext) {
        let view = test_overview(cx);
        let id = Uuid::nil();
        let plan = Plan {
            id,
            task: Uuid::new_v4(),
            owner: InboxAsker::ClaudeSession {
                session_id: "agent".into(),
            },
            name: "Claude".into(),
            revision: 1,
            proposals: Vec::new(),
            archived: false,
            seen: None,
            collapsed: None,
            document: serde_json::from_value(serde_json::json!({
                "goal":"Trace sampling","approach":"Try dev first",
                "steps":steps,
            }))
            .expect("example"),
        };
        cx.add_window_view(|_, cx| Example {
            plan,
            restore_conflict: false,
            _subscription: cx.observe(&view, |_, _, cx| cx.notify()),
            view,
        })
    }

    fn toggle_step(cx: &mut VisualTestContext, selector: &'static str) {
        let arrow = cx.debug_bounds(selector).expect("step disclosure");
        cx.simulate_click(arrow.center(), Modifiers::none());
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn merged_pull_requests_fold_below_other_pull_requests(cx: &mut TestAppContext) {
        struct PullRequests {
            view: Entity<TaskOverview>,
            statuses: Vec<PrStatus>,
            _subscription: Subscription,
        }

        impl Render for PullRequests {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let entries = (1..)
                    .zip(&self.statuses)
                    .map(|(number, status)| {
                        let mut pr = crate::tests::github_pr(number, "");
                        pr.status = *status;
                        (pr, None)
                    })
                    .collect();
                let rows = self.view.update(cx, |overview, _| {
                    overview.pull_request_rows(entries, &self.view, |(pr, _)| {
                        gpui::div()
                            .debug_selector(|| format!("pr-{}", pr.number))
                            .h(px(20.))
                            .into_any_element()
                    })
                });
                ui::v_flex().w(px(360.)).children(rows)
            }
        }

        use PrStatus::{Closed, Merged, Open};
        let view = test_overview(cx);
        let (example, cx) = cx.add_window_view(|_, cx| PullRequests {
            statuses: vec![Merged, Open, Merged, Closed],
            _subscription: cx.observe(&view, |_, _, cx| cx.notify()),
            view,
        });
        cx.run_until_parked();
        let toggle = "merged-prs-toggle";
        assert!(cx.debug_bounds("pr-1").is_none());
        assert!(cx.debug_bounds("pr-3").is_none());
        toggle_step(cx, toggle);
        let positions = ["pr-2", "pr-4", toggle, "pr-1", "pr-3"]
            .map(|selector| cx.debug_bounds(selector).map(|bounds| bounds.origin.y));
        assert!(positions.iter().all(Option::is_some));
        assert!(positions.is_sorted_by(|first, second| first < second));
        toggle_step(cx, toggle);
        assert!(cx.debug_bounds("pr-1").is_none());
        assert!(cx.debug_bounds("pr-2").is_some());

        let set_statuses = |statuses, cx: &mut VisualTestContext| {
            example.update(cx, |example, cx| {
                example.statuses = statuses;
                cx.notify();
            });
            cx.run_until_parked();
        };
        set_statuses(vec![Merged; 8], cx);
        assert!(cx.debug_bounds("pr-8").is_none());
        toggle_step(cx, toggle);
        assert!(cx.debug_bounds("pr-8").is_some());
        set_statuses(vec![Open], cx);
        assert!(cx.debug_bounds(toggle).is_none());
        set_statuses(vec![Merged], cx);
        assert!(cx.debug_bounds(toggle).is_some());
        assert!(cx.debug_bounds("pr-1").is_none());
    }

    #[gpui::test]
    async fn archived_plans_can_be_reviewed_and_restored_without_active_backlinks(
        cx: &mut TestAppContext,
    ) {
        let (example, cx) = open_plan(
            cx,
            serde_json::json!([
                {"id":"build","status":"waiting","title":"Waiting for CI","links":[11]}
            ]),
        );
        cx.run_until_parked();
        let archive = "plan-archive-00000000-0000-0000-0000-000000000000";
        let heading = "plan-heading-00000000-0000-0000-0000-000000000000";
        assert!(cx.debug_bounds("archived-plans-toggle").is_none());
        assert!(cx.debug_bounds("plan-full-build-11").is_some());
        toggle_step(cx, archive);
        assert!(cx.debug_bounds(heading).is_none());
        example.read_with(cx, |example, cx| {
            assert!(example.plan.archived);
            assert_eq!(example.plan.collapsed, None);
            assert!(example.view.read(cx).plans.links.anchor(11).is_none());
            assert!(example.view.read(cx).plans.links.buttons(11).is_empty());
        });
        toggle_step(cx, "archived-plans-toggle");
        assert!(cx.debug_bounds("plan-step-build").is_none());
        toggle_step(cx, heading);
        assert!(cx.debug_bounds("plan-full-build-11").is_some());
        example.update(cx, |example, cx| {
            assert!(example.view.read(cx).plans.links.buttons(11).is_empty());
            assert!(example.view.read(cx).plans.links.anchor(11).is_some());
            example.restore_conflict = true;
            cx.notify();
        });
        cx.run_until_parked();
        toggle_step(cx, archive);
        assert!(example.read_with(cx, |example, _| example.plan.archived));
        example.update(cx, |example, cx| {
            example.restore_conflict = false;
            cx.notify();
        });
        cx.run_until_parked();
        toggle_step(cx, archive);
        assert!(cx.debug_bounds("archived-plans-toggle").is_none());
        example.read_with(cx, |example, cx| {
            assert!(!example.plan.archived);
            assert_eq!(example.view.read(cx).plans.links.buttons(11).len(), 1);
        });
    }

    #[gpui::test]
    async fn completed_steps_fold_their_details_and_links_independently(cx: &mut TestAppContext) {
        let (example, cx) = open_plan(
            cx,
            serde_json::json!([
                {"id":"start","status":"done","title":"Start"},
                {"id":"build","status":"done","title":"Update the shared version and remove the temporary override in dev","description":"**Verified** in dev.","reason":"Tests passed","links":[2102,2086]},
                {"id":"verify","status":"done","title":"Verify","links":[11]},
                {"id":"next","status":"pending","title":"Next","links":[12]}
            ]),
        );
        cx.run_until_parked();
        let single = cx.debug_bounds("plan-step-start").expect("single line");
        assert!(cx.debug_bounds("plan-disclosure-start").is_none());
        let folded = cx.debug_bounds("plan-step-build").expect("folded step");
        assert_eq!(folded.size.height, single.size.height);
        assert!(cx.debug_bounds("plan-full-build-2102").is_none());
        assert!(cx.debug_bounds("plan-full-build-2086").is_none());
        assert!(cx.debug_bounds("plan-full-next-12").is_some());
        example.read_with(cx, |example, cx| {
            let plans = &example.view.read(cx).plans;
            assert_eq!(plans.links.buttons(2102).len(), 1);
            assert!(plans.markdown.is_empty());
        });

        toggle_step(cx, "plan-disclosure-build");
        let title = cx.debug_bounds("plan-title-build").expect("full title");
        assert!(title.size.height > single.size.height);
        assert!(cx.debug_bounds("plan-full-build-2102").is_some());
        assert!(cx.debug_bounds("plan-full-build-2086").is_some());
        assert!(cx.debug_bounds("plan-full-verify-11").is_none());
        example.read_with(cx, |example, cx| {
            assert_eq!(example.view.read(cx).plans.markdown.len(), 1);
        });

        toggle_step(cx, "plan-disclosure-build");
        assert_eq!(cx.debug_bounds("plan-step-build"), Some(folded));
        assert!(cx.debug_bounds("plan-full-build-2102").is_none());
        assert!(cx.debug_bounds("plan-full-build-2086").is_none());
    }

    #[gpui::test]
    async fn shared_links_show_one_title_and_clickable_numbers(cx: &mut TestAppContext) {
        let (example, cx) = open_plan(
            cx,
            serde_json::json!([
                {"id":"generate","status":"done","title":"Generate","links":[2102]},
                {"id":"score","status":"pending","title":"Score","links":[2102,2086]},
                {"id":"compare","status":"pending","title":"Compare","links":[2102,2086]}
            ]),
        );
        cx.run_until_parked();
        assert!(cx.debug_bounds("plan-ref-generate-2102").is_none());
        toggle_step(cx, "plan-disclosure-generate");
        assert!(cx.debug_bounds("plan-ref-generate-2102").is_some());
        toggle_step(cx, "plan-disclosure-generate");
        assert!(cx.debug_bounds("plan-ref-generate-2102").is_none());
        assert!(cx.debug_bounds("plan-full-score-2102").is_some());
        assert!(cx.debug_bounds("plan-full-score-2086").is_some());
        let todo = cx
            .debug_bounds("plan-ref-compare-2102")
            .expect("To do number");
        let question = cx
            .debug_bounds("plan-ref-compare-2086")
            .expect("Question number");
        assert_eq!(todo.top(), question.top());
        assert!(todo.right() <= question.left());
        cx.simulate_click(question.center(), Modifiers::none());
        cx.run_until_parked();
        example.read_with(cx, |example, cx| {
            let view = example.view.read(cx);
            assert!(view.show_answered_questions);
            assert_eq!(view.plans.links.buttons(2102).len(), 3);
            assert_eq!(view.plans.links.buttons(2086).len(), 2);
        });
        example.update(cx, |example, cx| {
            let steps = &mut example.plan.document.steps;
            steps.last_mut().expect("comparison step").status = Status::InProgress;
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("plan-ref-score-2102").is_some());
        assert!(cx.debug_bounds("plan-full-compare-2102").is_some());
        assert!(cx.debug_bounds("plan-full-compare-2086").is_some());
    }

    #[gpui::test]
    async fn grouped_plan_focuses_on_work_and_keeps_requests_and_proposals_reachable(
        cx: &mut TestAppContext,
    ) {
        let (example, cx) = open_plan(
            cx,
            serde_json::json!([
                {"group":"Before merge","id":"check","status":"pending","title":"Check design","links":[2086]},
                {"group":"Before merge","id":"fix","status":"pending","title":"Fix display","links":[2102,2192]},
                {"group":"Release","id":"measure","status":"pending","title":"Measure","links":[1141]},
                {"group":"Separate PR for checks that can wait until after this release","id":"timeout","status":"blocked","title":"Add timeout","reason":"Waiting for API"},
                {"group":"Before merge","id":"audit","status":"pending","title":"Reconcile","links":[2102]},
                {"group":"Finished","id":"build","status":"done","title":"Build"}
            ]),
        );
        example.update(cx, |example, cx| {
            example.plan.proposals.push(crate::task_plan::Suggestion {
                id: Uuid::nil(),
                author: "Task Coordinator".into(),
                revision: 1,
                message: "Confirm the design".into(),
            });
            cx.notify();
        });
        cx.run_until_parked();

        let proposal = "plan-proposal-00000000-0000-0000-0000-000000000000";
        assert!(cx.debug_bounds("plan-step-check").is_some());
        assert!(cx.debug_bounds("plan-full-check-2086").is_none());
        assert!(cx.debug_bounds("plan-full-fix-2102").is_some());
        assert!(cx.debug_bounds("plan-full-fix-2192").is_none());
        assert!(cx.debug_bounds("plan-request-1141").is_some());
        let blocked = cx
            .debug_bounds("plan-status-timeout")
            .expect("blocked label");
        let group = cx.debug_bounds("plan-group-timeout").expect("long group");
        let short = cx.debug_bounds("plan-group-build").expect("short group");
        assert!(blocked.right() <= group.right());
        assert_eq!(group.size.height, short.size.height);
        assert!(cx.debug_bounds("plan-step-timeout").is_some());
        assert!(cx.debug_bounds("plan-reason-timeout").is_some());
        for step in [
            "plan-step-audit",
            "plan-step-measure",
            "plan-step-build",
            proposal,
        ] {
            assert!(cx.debug_bounds(step).is_none(), "{step}");
        }
        let suggestions = cx.debug_bounds("plan-proposals").expect("proposal toggle");
        assert!(
            suggestions.top()
                >= cx
                    .debug_bounds("plan-group-build")
                    .expect("last group")
                    .bottom()
        );
        toggle_step(cx, "plan-proposals");
        assert!(cx.debug_bounds(proposal).is_some());
        toggle_step(cx, "plan-proposals");
        toggle_step(cx, "plan-title-fix");
        assert!(cx.debug_bounds("plan-full-fix-2192").is_some());
        toggle_step(cx, "plan-group-check");
        assert!(cx.debug_bounds("plan-step-fix").is_none());
        toggle_step(cx, "plan-group-audit");
        assert!(cx.debug_bounds("plan-step-audit").is_some());
        assert!(cx.debug_bounds("plan-step-fix").is_none());
        toggle_step(cx, "plan-expand-all");
        assert!(cx.debug_bounds("plan-step-build").is_some());
        assert!(cx.debug_bounds("plan-ref-audit-2102").is_some());
        assert!(cx.debug_bounds("plan-full-check-2086").is_some());
        assert!(cx.debug_bounds(proposal).is_some());
        toggle_step(cx, "plan-expand-all");
        assert!(cx.debug_bounds("plan-step-build").is_none());
        assert!(cx.debug_bounds("plan-full-fix-2102").is_some());
        assert!(cx.debug_bounds("plan-full-fix-2192").is_none());
        assert!(cx.debug_bounds(proposal).is_none());

        toggle_step(cx, "plan-proposals");
        toggle_step(cx, "plan-heading-00000000-0000-0000-0000-000000000000");
        assert!(cx.debug_bounds(proposal).is_none());
        assert!(cx.debug_bounds("plan-full-fix-2102").is_some());
        assert!(cx.debug_bounds("plan-step-check").is_none());
        assert!(cx.debug_bounds("plan-step-timeout").is_some());
    }

    #[gpui::test]
    async fn expanding_a_plan_keeps_current_steps_reasons_and_requests_visible(
        cx: &mut TestAppContext,
    ) {
        let (_, cx) = open_plan(
            cx,
            serde_json::json!([
                {"group":"1　Design","id":"design","status":"pending","title":"Review design"},
                {"group":"2　Other","id":"next","status":"pending","title":"Implement"},
                {"group":"2　Other","id":"api","status":"blocked","title":"Detect invalid dates","reason":"No API","links":[1141,2192]},
                {"group":"2　Other","id":"review","status":"waiting","title":"Review","reason":"Check","links":[1141]},
                {"group":"3　Build","id":"build","status":"in_progress","title":"Build","reason":"Running CI","links":[11]}
            ]),
        );
        cx.run_until_parked();
        let heading = "plan-heading-00000000-0000-0000-0000-000000000000";
        let assert_summary = |cx: &mut VisualTestContext| {
            for selector in [
                "plan-title-api",
                "plan-reason-api",
                "plan-full-api-1141",
                "plan-title-review",
                "plan-reason-review",
                "plan-ref-review-1141",
                "plan-title-build",
                "plan-reason-build",
                "plan-full-build-11",
            ] {
                assert!(cx.debug_bounds(selector).is_some(), "{selector}");
            }
        };
        toggle_step(cx, heading);
        assert_summary(cx);
        toggle_step(cx, heading);
        assert_summary(cx);
        assert!(cx.debug_bounds("plan-step-next").is_none());
        assert!(cx.debug_bounds("plan-full-api-2192").is_none());
        toggle_step(cx, "plan-group-next");
        assert_summary(cx);
        let group = cx.debug_bounds("plan-group-next").expect("group");
        let step = cx.debug_bounds("plan-step-next").expect("sibling");
        let reason = cx.debug_bounds("plan-reason-api").expect("reason");
        assert!(step.left() > group.left());
        assert!(reason.left() > step.left());
        assert!(cx.debug_bounds("plan-full-api-2192").is_none());
        toggle_step(cx, "plan-title-api");
        assert_summary(cx);
        assert!(cx.debug_bounds("plan-full-api-2192").is_some());
        toggle_step(cx, "plan-group-next");
        assert!(cx.debug_bounds("plan-step-api").is_none());
        toggle_step(cx, heading);
        assert_summary(cx);
        toggle_step(cx, heading);
        assert_summary(cx);
        assert!(cx.debug_bounds("plan-step-next").is_none());
    }

    #[gpui::test]
    async fn default_groups_follow_work_and_backlinks_open_both_levels(cx: &mut TestAppContext) {
        let (example, cx) = open_plan(
            cx,
            serde_json::json!([
                {"group":"A","id":"done","status":"done","title":"Done"},
                {"group":"B","id":"first","status":"pending","title":"First"},
                {"group":"C","id":"second","status":"pending","title":"Second","links":[1141]},
                {"group":"D","id":"ask","status":"pending","title":"Decision","links":[11]}
            ]),
        );
        cx.run_until_parked();
        assert!(cx.debug_bounds("plan-step-done").is_none());
        assert!(cx.debug_bounds("plan-step-first").is_some());
        assert!(cx.debug_bounds("plan-step-second").is_none());
        assert!(cx.debug_bounds("plan-full-ask-11").is_some());
        toggle_step(cx, "plan-backlink-1141");
        assert!(cx.debug_bounds("plan-full-second-1141").is_some());
        example.update(cx, |example, cx| {
            example
                .plan
                .document
                .steps
                .first_mut()
                .expect("first step")
                .status = Status::InProgress;
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("plan-step-done").is_some());
        assert!(cx.debug_bounds("plan-step-first").is_none());
        assert!(cx.debug_bounds("plan-full-second-1141").is_some());
        assert!(cx.debug_bounds("plan-full-ask-11").is_some());
    }

    #[gpui::test]
    async fn collapsing_keeps_parallel_work_blockers_and_links(cx: &mut TestAppContext) {
        let (example, cx) = open_plan(
            cx,
            serde_json::json!([
                {"id":"build","status":"done","title":"Build"},
                {"id":"test","status":"in_progress","title":"Check dev","description":"**Start** here."},
                {"id":"ci","status":"waiting","title":"Check CI","links":[11]},
                {"id":"prod","status":"blocked","title":"Update the shared version and remove the temporary override in dev","links":[10,11],"reason":"Review monitors"},
                {"id":"later","status":"pending","title":"Enable rule","links":[11]}
            ]),
        );
        cx.run_until_parked();
        assert!(cx.debug_bounds("plan-step-build").is_some());
        let single = cx.debug_bounds("plan-title-test").expect("single line");
        let wrapped = cx.debug_bounds("plan-title-prod").expect("wrapped title");
        let icon = cx.debug_bounds("plan-icon-prod").expect("status icon");
        assert!(wrapped.size.height > single.size.height);
        assert_eq!(icon.top(), wrapped.top());
        assert_eq!(icon.size.height, single.size.height);
        let heading = cx
            .debug_bounds("plan-heading-00000000-0000-0000-0000-000000000000")
            .expect("heading");
        cx.simulate_click(heading.center(), Modifiers::none());
        cx.run_until_parked();
        assert!(cx.debug_bounds("plan-step-build").is_none());
        assert!(cx.debug_bounds("plan-step-later").is_none());
        assert!(cx.debug_bounds("plan-full-ci-11").is_some());
        assert!(cx.debug_bounds("plan-ref-prod-11").is_some());
        for step in ["plan-step-test", "plan-step-ci", "plan-step-prod"] {
            assert!(cx.debug_bounds(step).is_some());
        }
        example.read_with(cx, |example, cx| {
            let link = example
                .view
                .read(cx)
                .plans
                .links
                .steps
                .get(&10)
                .and_then(|links| links.first())
                .expect("link");
            assert_eq!(link.status, Status::Blocked);
            let original = &example.plan.document;
            let mut changed = original.step("test").expect("test").clone();
            assert_eq!(change_label(original, &changed), None);
            changed.status = Status::Done;
            assert_eq!(change_label(original, &changed), Some("Updated"));
            changed.id = "extra".into();
            assert_eq!(change_label(original, &changed), Some("New"));
        });
    }
}
