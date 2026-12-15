use crate::{AgentiumApp, inbox_todo_view::InboxTodoView};
use crate::{
    QuestionTextStyles,
    inbox_todo_view::{InboxTodoKind, TodoOutcome},
    task_plan::{Document, Plan, Status, Step},
};
use gpui::{prelude::*, *};
use markdown::{Markdown, MarkdownElement};
use std::collections::{HashMap, HashSet};
use ui::{Disclosure, Tooltip, prelude::*};
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) enum OverviewScope {
    Task(uuid::Uuid),
    Arena(EntityId),
}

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
            plans: Default::default(),
            _subscription: subscription,
        }
    }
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

#[derive(Clone)]
struct Backlink {
    key: StepKey,
    title: String,
    status: Status,
    anchor: ScrollAnchor,
}

#[derive(Clone, Default)]
pub(crate) struct PlanLinks {
    items: HashMap<u64, ScrollAnchor>,
    steps: HashMap<u64, Vec<Backlink>>,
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
                let anchor = link.anchor.clone();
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
                    anchor.scroll_to(window, cx);
                    window.on_next_frame(|window, _| window.refresh());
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
    expanded: HashSet<StepKey>,
    markdown: HashMap<StepKey, Entity<Markdown>>,
    baseline: HashMap<Uuid, Document>,
}

impl Status {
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

struct ItemLabel {
    title: String,
    state: String,
    question: bool,
    closed: bool,
    needs_user: bool,
}

impl AgentiumApp {
    fn plan_item(&self, task: Uuid, id: u64, cx: &App) -> Option<ItemLabel> {
        if let Some(question) = self
            .inbox_questions
            .iter()
            .find(|question| question.id == id && question.hub_task == Some(task))
        {
            let closed = question.resolution.is_some();
            return Some(ItemLabel {
                title: question.question.clone(),
                state: if closed {
                    "Answered"
                } else if question.assumed {
                    "Assumed"
                } else {
                    "Question"
                }
                .to_string(),
                question: true,
                closed,
                needs_user: !closed && !question.assumed,
            });
        }
        let item = self
            .inbox_todos
            .read(cx)
            .items()
            .iter()
            .find(|item| item.id == id && item.task_id == Some(task))?;
        let user = item.kind == InboxTodoKind::UserTask;
        let state = match &item.resolution {
            Some(resolution) => match resolution.outcome {
                TodoOutcome::Skipped => "Skipped".into(),
                TodoOutcome::Dismissed => "Dismissed".into(),
                TodoOutcome::Completed => "Done".into(),
            },
            None if user => "You do".into(),
            None => format!("{:?}", item.state),
        };
        Some(ItemLabel {
            title: item.title.clone(),
            state,
            question: false,
            closed: !item.is_open(),
            needs_user: user && item.is_open(),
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
        let mut plans: Vec<_> = self
            .plans
            .entries
            .iter()
            .filter(|plan| plan.task == task)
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
        plans.sort_by_key(|(_, name)| name.is_none());
        let state = &mut overview.plans;
        state.links.steps.clear();
        if plans.is_empty() {
            return elements;
        }
        elements.push(crate::overview_section_header("Plans", &colors).into_any_element());
        let style = QuestionTextStyles::new(window, cx);
        for (plan, name) in plans {
            let id = plan.id;
            let closed = name.is_none();
            let collapsed = plan.collapsed.unwrap_or(closed);
            let name = name.unwrap_or_else(|| format!("{} (closed)", plan.name));
            let items = plan
                .document
                .steps
                .iter()
                .flat_map(|step| &step.links)
                .filter_map(|&id| self.plan_item(task, id, cx).map(|item| (id, item)))
                .collect();
            let card = PlanCard {
                plan: &plan,
                name: &name,
                collapsed,
                items,
                view: view.downgrade(),
                style: &style,
            };
            let mut element = card.render(
                state,
                cx.listener(move |this, _, _, cx| {
                    if let Some(plan) = this.plans.entries.iter_mut().find(|plan| plan.id == id) {
                        plan.collapsed = Some(!collapsed);
                        this.save_plan_view(cx);
                        cx.notify();
                    }
                }),
                cx,
            );
            if !collapsed && plan.seen.as_ref() != Some(&plan.document) {
                let app = cx.weak_entity();
                let revision = plan.revision;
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
    collapsed: bool,
    items: HashMap<u64, ItemLabel>,
    view: WeakEntity<TaskOverview>,
    style: &'a QuestionTextStyles,
}

impl PlanCard<'_> {
    fn render(
        &self,
        state: &mut OverviewPlans,
        toggle: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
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
        let changed = before != *document;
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
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .when(collapsed, |row| row.truncate())
                    .child(document.goal.clone()),
            );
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
        if !plan.proposals.is_empty() {
            card = card.child(
                div()
                    .text_xs()
                    .text_color(colors.text_accent)
                    .child(format!("Proposed changes · {}", plan.proposals.len())),
            );
            if !collapsed {
                for proposal in &plan.proposals {
                    card = card.child(
                        div()
                            .pl_2()
                            .text_sm()
                            .child(format!("{} · {}", proposal.author, proposal.message)),
                    );
                }
            }
        }
        let mut group = None;
        for step in &document.steps {
            if collapsed && !step.status.current() {
                continue;
            }
            if group != step.group.as_ref() {
                group = step.group.as_ref();
                if let Some(title) = group {
                    card = card.child(
                        div()
                            .mt_1()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(colors.text_muted)
                            .child(title.clone()),
                    );
                }
            }
            card = card.child(self.render_plan_step(step, &before, state, cx));
        }
        card
    }

    fn render_plan_step(
        &self,
        step: &Step,
        before: &Document,
        state: &mut OverviewPlans,
        cx: &mut App,
    ) -> AnyElement {
        let plan = self.plan;
        let collapsed = self.collapsed;
        let owner = self.name;
        let key = (plan.id, step.id.clone());
        let anchor = ScrollAnchor::for_handle(state.scroll.clone());
        let colors = cx.theme().colors().clone();
        let (icon, color, label) = step.status.style();
        // Keep the controls centered on the first line when the title wraps.
        let line_height = rems_from_px(23_f32);
        let first_line = || h_flex().flex_none().h(line_height).justify_center();
        let mut title = h_flex()
            .gap_1()
            .items_start()
            .line_height(line_height)
            .min_w_0()
            .child(
                first_line()
                    .w_4()
                    .debug_selector(|| format!("plan-icon-{}", step.id))
                    .child(Icon::new(icon).color(color).size(IconSize::Small)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_sm()
                    .debug_selector(|| format!("plan-title-{}", step.id))
                    .when(collapsed, |row| row.truncate())
                    .when(!step.status.current(), |row| {
                        row.text_color(colors.text_muted)
                    })
                    .child(step.title.clone()),
            )
            .when_some(change_label(before, step), |row, change| {
                row.child(div().text_xs().text_color(colors.text_accent).child(change))
            })
            .when(step.status.current(), |row| {
                row.child(div().text_xs().text_color(color.color(cx)).child(label))
            });
        let expanded = !collapsed && state.expanded.contains(&key);
        if step.description.is_some() && !collapsed {
            let toggle = key.clone();
            let overview = self.view.clone();
            let disclosure = Disclosure::new(
                SharedString::from(format!("plan-detail-{}-{}", plan.id, step.id)),
                expanded,
            )
            .tooltip(Tooltip::text("Show or hide step details"))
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
            title = title.child(first_line().child(disclosure));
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
            .anchor_scroll(Some(anchor.clone()))
            .child(title)
            .when_some(step.reason.clone(), |row, reason| {
                row.child(
                    div()
                        .pl_5()
                        .text_xs()
                        .text_color(color.color(cx))
                        .child(reason),
                )
            });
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
        for &id in &step.links {
            let Some(item) = self.items.get(&id) else {
                if !collapsed {
                    row = row.child(
                        div()
                            .pl_5()
                            .text_xs()
                            .text_color(colors.text_muted)
                            .child(format!("#{id} unavailable")),
                    );
                }
                continue;
            };
            let target = state
                .links
                .items
                .entry(id)
                .or_insert_with(|| ScrollAnchor::for_handle(state.scroll.clone()))
                .clone();
            state.links.steps.entry(id).or_default().push(Backlink {
                key: key.clone(),
                title: format!("{owner} · {}", step.title),
                status: step.status,
                anchor: anchor.clone(),
            });
            if collapsed && !item.needs_user {
                continue;
            }
            let overview = self.view.clone();
            let question = item.question;
            let answered = item.question && item.closed;
            row = row.child(
                h_flex()
                    .pl_5()
                    .min_w_0()
                    .gap_1()
                    .text_xs()
                    .id(SharedString::from(format!(
                        "plan-link-{}-{}-{id}",
                        plan.id, step.id
                    )))
                    .text_color(if item.needs_user {
                        cx.theme().status().warning
                    } else {
                        colors.text_accent
                    })
                    .cursor_pointer()
                    .hover(|row| row.bg(colors.element_hover))
                    .child(Icon::new(IconName::ArrowDownRight).size(IconSize::XSmall))
                    .child(format!("#{id}"))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(item.title.clone()),
                    )
                    .child(item.state.clone())
                    .tooltip(Tooltip::text(item.title.clone()))
                    .on_click(move |_, window, cx| {
                        if let Some(overview) = overview.upgrade() {
                            overview.update(cx, |overview, cx| {
                                if answered {
                                    overview.show_answered_questions = true;
                                }
                                if !question && let Some(todos) = &overview.todo_view {
                                    todos.update(cx, |todos, cx| todos.reveal(id, cx));
                                }
                                cx.notify();
                            });
                            let target = target.clone();
                            // Folded groups have no anchor position until their next layout.
                            window.on_next_frame(move |window, cx| {
                                target.scroll_to(window, cx);
                                window.on_next_frame(|window, _| window.refresh());
                            });
                        }
                    }),
            );
        }
        row.into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ItemLabel, OverviewPlans, Plan, PlanCard, QuestionTextStyles, Status, change_label,
    };
    use crate::InboxAsker;
    use gpui::{
        Context, IntoElement, Modifiers, Render, Styled, TestAppContext, WeakEntity, Window, px,
    };
    use uuid::Uuid;

    struct Example {
        plan: Plan,
        overview: OverviewPlans,
    }

    impl Render for Example {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            self.overview.links.steps.clear();
            let style = QuestionTextStyles::new(window, cx);
            PlanCard {
                name: "Claude",
                collapsed: self.plan.collapsed.unwrap_or_default(),
                plan: &self.plan,
                items: [(
                    10,
                    ItemLabel {
                        title: "Review the rollout".into(),
                        state: "Question".into(),
                        closed: false,
                        question: true,
                        needs_user: true,
                    },
                )]
                .into(),
                view: WeakEntity::new_invalid(),
                style: &style,
            }
            .render(
                &mut self.overview,
                cx.listener(|this, _, _, cx| {
                    this.plan.collapsed = Some(!this.plan.collapsed.unwrap_or_default());
                    cx.notify();
                }),
                cx,
            )
            .w(px(360.))
        }
    }

    #[gpui::test]
    async fn collapsing_keeps_parallel_work_blockers_and_links(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
        });
        let id = Uuid::nil();
        let plan = Plan {
            id, task: Uuid::new_v4(),
            owner: InboxAsker::ClaudeSession{session_id:"agent".into()},
            name:"Claude".into(), revision:1, proposals:Vec::new(),seen:None,collapsed:None,
            document:serde_json::from_value(serde_json::json!({
                "goal":"Trace sampling","approach":"Try dev first",
                "steps":[
                    {"id":"build","status":"done","title":"Build"},
                    {"id":"test","status":"in_progress","title":"Check dev","description":"**Start** here."},
                    {"id":"ci","status":"waiting","title":"Check CI"},
                    {"id":"prod","status":"blocked","title":"Update the shared version and remove the temporary override in dev","links":[10],"reason":"Review monitors"},
                    {"id":"later","status":"pending","title":"Enable rule"}
                ]
            })).expect("example"),
        };
        let (example, cx) = cx.add_window_view(|_, _| Example {
            plan,
            overview: OverviewPlans::default(),
        });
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
        for step in ["plan-step-test", "plan-step-ci", "plan-step-prod"] {
            assert!(cx.debug_bounds(step).is_some());
        }
        example.read_with(cx, |example, _| {
            let link = example
                .overview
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
