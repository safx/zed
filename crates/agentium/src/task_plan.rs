use std::{
    collections::{BTreeMap, HashSet},
    path::PathBuf,
};

use anyhow::{Context as _, Result, bail, ensure};
use gpui::{App, Context, Task};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use util::ResultExt as _;
use uuid::Uuid;

use crate::{AgentiumApp, InboxAsker, SerialWriter};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Status {
    Pending,
    InProgress,
    Waiting,
    Blocked,
    Done,
}

impl Status {
    pub fn current(self) -> bool {
        matches!(self, Self::InProgress | Self::Waiting | Self::Blocked)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Step {
    pub id: String,
    pub title: String,
    pub status: Status,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<u64>,
}

impl Step {
    pub(crate) fn group_title(&self) -> Option<&str> {
        let mut title = self.group.as_deref()?.trim();
        // A version like 1.69.1 or a duration like 3日間 is part of the name.
        let digit = |character: char| matches!(character, '0'..='9' | '０'..='９');
        let rest = title.trim_start_matches(digit);
        if rest.len() < title.len() {
            if rest.is_empty() || rest.starts_with(char::is_whitespace) {
                title = rest.trim_start();
            } else if let Some(name) = rest.strip_prefix(['.', '．', '、', ')', '）', ':', '：'])
                && !name.starts_with(digit)
            {
                title = name.trim_start();
            }
        }
        (!title.is_empty()).then_some(title)
    }

    fn normalize_group(&mut self) {
        self.group = self.group_title().map(str::to_owned);
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Document {
    pub goal: String,
    pub approach: String,
    pub steps: Vec<Step>,
}

impl Document {
    pub(crate) fn groups(&self) -> impl Iterator<Item = &[Step]> {
        self.steps
            .chunk_by(|left, right| left.group_title() == right.group_title())
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            !self.goal.trim().is_empty() && !self.approach.trim().is_empty(),
            "A plan needs a goal and approach"
        );
        ensure!(!self.steps.is_empty(), "Provide at least one step");
        let mut keys = HashSet::new();
        for step in &self.steps {
            ensure!(
                !step.id.trim().is_empty() && keys.insert(step.id.trim()),
                "Each step needs a unique, stable id"
            );
            ensure!(
                !step.title.trim().is_empty(),
                "Step {} needs a title",
                step.id
            );
            ensure!(
                step.status != Status::Blocked
                    || step
                        .reason
                        .as_ref()
                        .is_some_and(|reason| !reason.trim().is_empty()),
                "Explain why step {} is blocked in reason",
                step.id
            );
            let mut links = HashSet::new();
            ensure!(
                step.links.iter().all(|id| links.insert(id)),
                "Duplicate link on step {}",
                step.id
            );
        }
        Ok(())
    }

    pub fn step(&self, id: &str) -> Option<&Step> {
        self.steps.iter().find(|step| step.id == id)
    }
}

// Serde normally treats an absent field and an explicit null alike. Only a
// present field should replace a value, including clearing an optional one.
fn provided<'de, T: Deserialize<'de>, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DocumentPatch {
    #[serde(default, deserialize_with = "provided")]
    goal: Option<String>,
    #[serde(default, deserialize_with = "provided")]
    approach: Option<String>,
    #[serde(default)]
    steps: Vec<StepPatch>,
    #[serde(default)]
    insert: Vec<StepInsertion>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StepInsertion {
    #[serde(default, deserialize_with = "provided")]
    after: Option<Option<String>>,
    step: serde_json::Map<String, Value>,
}

impl StepInsertion {
    fn id(&self) -> Option<&str> {
        self.step.get("id").and_then(Value::as_str)
    }

    fn apply(mut self, document: &mut Document, remaining: &[Self]) -> Result<()> {
        let index = match &self.after {
            None => document.steps.len(),
            Some(None) => 0,
            Some(Some(after)) => {
                ensure!(
                    self.id() != Some(after),
                    "Step {after} cannot be inserted after itself."
                );
                let Some((index, previous)) = document
                    .steps
                    .iter()
                    .enumerate()
                    .find(|(_, step)| step.id == *after)
                else {
                    if remaining
                        .iter()
                        .any(|insertion| insertion.id() == Some(after))
                    {
                        bail!(
                            "Step {after} is inserted later. Insertions run in array order. Move {after} before this insertion."
                        );
                    }
                    bail!("Unknown step in insert.after: {after}");
                };
                // Apply the default before decoding so an explicit null opts out of the group.
                if let Some(group) = &previous.group {
                    self.step.entry("group").or_insert_with(|| json!(group));
                }
                index + 1
            }
        };
        let mut step: Step =
            serde_json::from_value(Value::Object(self.step)).context("Invalid inserted step")?;
        step.normalize_group();
        ensure!(
            document.step(&step.id).is_none(),
            "Step {} already exists",
            step.id
        );
        document.steps.insert(index, step);
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StepPatch {
    id: String,
    #[serde(default, deserialize_with = "provided")]
    title: Option<String>,
    #[serde(default, deserialize_with = "provided")]
    status: Option<Status>,
    #[serde(default, deserialize_with = "provided")]
    group: Option<Option<String>>,
    #[serde(default, deserialize_with = "provided")]
    description: Option<Option<String>>,
    #[serde(default, deserialize_with = "provided")]
    reason: Option<Option<String>>,
    #[serde(default, deserialize_with = "provided")]
    links: Option<Option<Vec<u64>>>,
    #[serde(default, deserialize_with = "provided")]
    add_links: Option<Vec<u64>>,
    #[serde(default, deserialize_with = "provided")]
    remove_links: Option<Vec<u64>>,
}

impl StepPatch {
    fn apply(self, step: &mut Step) -> Result<()> {
        if let Some(title) = self.title {
            step.title = title;
        }
        if let Some(status) = self.status {
            step.status = status;
        }
        if let Some(group) = self.group {
            step.group = group;
            step.normalize_group();
        }
        if let Some(description) = self.description {
            step.description = description;
        }
        if let Some(reason) = self.reason {
            step.reason = reason;
        }
        if let Some(links) = self.links {
            ensure!(
                self.add_links.is_none() && self.remove_links.is_none(),
                "Step {} cannot combine links with add_links or remove_links",
                step.id
            );
            step.links = links.unwrap_or_default();
        } else {
            let remove = self.remove_links.unwrap_or_default();
            step.links.retain(|id| !remove.contains(id));
            for id in self.add_links.unwrap_or_default() {
                ensure!(
                    !remove.contains(&id),
                    "Step {} cannot add and remove link #{id}",
                    step.id
                );
                if !step.links.contains(&id) {
                    step.links.push(id);
                }
            }
        }
        Ok(())
    }
}

impl DocumentPatch {
    fn apply(self, original: &Document) -> Result<Document> {
        let mut document = original.clone();
        if let Some(goal) = self.goal {
            document.goal = goal;
        }
        if let Some(approach) = self.approach {
            document.approach = approach;
        }
        let mut ids = HashSet::new();
        for update in self.steps {
            let id = &update.id;
            ensure!(ids.insert(id.clone()), "Duplicate step id {id} in patch");
            let step = document
                .steps
                .iter_mut()
                .find(|step| &step.id == id)
                .with_context(|| {
                    format!("Step {id} must exist before the patch. Provide new steps in insert")
                })?;
            update.apply(step)?;
        }
        let mut insertions = self.insert.into_iter();
        while let Some(insertion) = insertions.next() {
            insertion.apply(&mut document, insertions.as_slice())?;
        }
        Ok(document)
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Suggestion {
    pub id: Uuid,
    pub author: String,
    pub revision: u64,
    pub message: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Plan {
    pub id: Uuid,
    pub task: Uuid,
    pub owner: InboxAsker,
    pub name: String,
    pub revision: u64,
    pub document: Document,
    pub proposals: Vec<Suggestion>,
    #[serde(default)]
    pub archived: bool,
    #[serde(default)]
    pub seen: Option<Document>,
    #[serde(default)]
    pub collapsed: Option<bool>,
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum Command {
    #[serde(rename = "plan_list")]
    List {
        #[serde(default)]
        all: bool,
    },
    #[serde(rename = "plan_archive")]
    Archive { id: Uuid, revision: u64 },
    #[serde(rename = "plan_unarchive")]
    Unarchive { id: Uuid, revision: u64 },
    #[serde(rename = "plan_set")]
    Set {
        id: Option<Uuid>,
        revision: Option<u64>,
        document: Document,
        #[serde(default)]
        resolve: Vec<Uuid>,
    },
    #[serde(rename = "plan_patch")]
    Patch {
        id: Uuid,
        revision: u64,
        patch: DocumentPatch,
        #[serde(default)]
        show_changed: bool,
        #[serde(default)]
        resolve: Vec<Uuid>,
    },
    #[serde(rename = "plan_propose")]
    Propose {
        id: Uuid,
        revision: u64,
        message: String,
    },
    #[serde(rename = "plan_take")]
    Take { id: Uuid, revision: u64 },
}

struct Actor {
    task: Uuid,
    session: Option<InboxAsker>,
    name: String,
}

impl Actor {
    fn owner(&self) -> Result<&InboxAsker> {
        self.session
            .as_ref()
            .context("Only a Claude Code, Codex or Codex ACP agent can own a plan")
    }
}

struct PatchChanges {
    fields: Vec<&'static str>,
    step_ids: Vec<String>,
    steps: Option<Vec<Step>>,
    inserted_after: BTreeMap<String, Option<String>>,
}

impl PatchChanges {
    fn between(previous: &Document, next: &Document, resolves: bool, show_changed: bool) -> Self {
        let mut fields = Vec::new();
        if previous.goal != next.goal {
            fields.push("goal");
        }
        if previous.approach != next.approach {
            fields.push("approach");
        }
        if resolves {
            fields.push("proposals");
        }
        let mut step_ids = Vec::new();
        let mut steps = show_changed.then(Vec::new);
        let mut inserted_after = BTreeMap::new();
        let mut preceding_id: Option<&String> = None;
        for step in &next.steps {
            let original = previous.step(&step.id);
            if original != Some(step) {
                step_ids.push(step.id.clone());
                if original.is_none() {
                    inserted_after.insert(step.id.clone(), preceding_id.cloned());
                }
                if let Some(steps) = &mut steps {
                    steps.push(step.clone());
                }
            }
            preceding_id = Some(&step.id);
        }
        Self {
            fields,
            step_ids,
            steps,
            inserted_after,
        }
    }

    fn is_empty(&self) -> bool {
        self.fields.is_empty() && self.step_ids.is_empty()
    }
}

struct PlanChange {
    plan: Plan,
    patch: Option<PatchChanges>,
}

impl PlanChange {
    fn should_save(&self) -> bool {
        self.patch.as_ref().is_none_or(|patch| !patch.is_empty())
    }

    fn response(&self) -> Value {
        let plan = &self.plan;
        let mut result =
            json!({"ok":true,"id":plan.id,"revision":plan.revision,"proposals":plan.proposals});
        if let Some(changes) = &self.patch {
            result["changed_fields"] = json!(changes.fields);
            result["changed_steps"] = json!(changes.step_ids);
            if !changes.inserted_after.is_empty() {
                result["inserted_after"] = json!(changes.inserted_after);
            }
            if let Some(steps) = &changes.steps {
                result["steps"] = json!(steps);
            }
        }
        result
    }
}

#[derive(Default)]
pub(crate) struct Plans {
    pub entries: Vec<Plan>,
    path: PathBuf,
    pub writer: SerialWriter,
    pub load_error: Option<String>,
}

impl Plans {
    pub fn load(path: PathBuf) -> Self {
        let result = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice::<Vec<Plan>>(&bytes).map_err(anyhow::Error::from),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(error.into()),
        };
        match result {
            Ok(entries) => Self {
                path,
                entries,
                ..Self::default()
            },
            Err(error) => {
                let message = format!(
                    "Cannot load {}: {error:#}. Plans are read-only.",
                    path.display()
                );
                log::error!("{message}");
                Self {
                    path,
                    load_error: Some(message),
                    ..Self::default()
                }
            }
        }
    }

    pub(crate) fn for_task(
        &self,
        task: Uuid,
        include_archived: bool,
    ) -> impl Iterator<Item = &Plan> {
        self.entries
            .iter()
            .filter(move |plan| plan.task == task && (include_archived || !plan.archived))
    }

    pub(crate) fn active_for_owner(&self, task: Uuid, owner: &InboxAsker) -> Option<&Plan> {
        self.for_task(task, false).find(|plan| &plan.owner == owner)
    }

    fn for_update(&mut self, task: Uuid, id: Uuid, revision: u64) -> Result<&mut Plan> {
        let plan = self
            .entries
            .iter_mut()
            .find(|plan| plan.task == task && plan.id == id)
            .context("No such plan in this task")?;
        ensure!(
            plan.revision == revision,
            "Run agentium plan list{} and use the current --revision",
            if plan.archived { " --all" } else { "" }
        );
        Ok(plan)
    }

    pub(crate) fn set_archived(
        &mut self,
        task: Uuid,
        id: Uuid,
        revision: u64,
        owner: &InboxAsker,
        archived: bool,
    ) -> Result<&Plan> {
        if let Some(error) = &self.load_error {
            bail!("{error}");
        }
        let active = self.active_for_owner(task, owner).map(|plan| plan.id);
        let plan = self.for_update(task, id, revision)?;
        ensure!(
            &plan.owner == owner,
            "Only the owner can archive or unarchive this plan from the CLI"
        );
        ensure!(
            plan.archived != archived,
            "This plan is already {}",
            if archived { "archived" } else { "active" }
        );
        if !archived && let Some(active) = active {
            bail!(
                "This agent already has an active plan in this task. Archive plan {active} before restoring this one."
            );
        }
        plan.archived = archived;
        plan.revision += 1;
        Ok(plan)
    }

    pub fn max_link_id(&self) -> u64 {
        self.entries
            .iter()
            .flat_map(|plan| &plan.document.steps)
            .flat_map(|step| &step.links)
            .copied()
            .max()
            .unwrap_or_default()
    }

    pub fn save(&mut self, cx: &App) {
        if self.load_error.is_none() {
            self.writer.write(
                self.path.clone(),
                serde_json::to_vec_pretty(&self.entries).map_err(Into::into),
                cx,
            );
        }
    }

    fn change(
        &mut self,
        actor: &Actor,
        command: Command,
        open: &HashSet<InboxAsker>,
        links: &HashSet<u64>,
    ) -> Result<PlanChange> {
        if let Some(error) = &self.load_error {
            bail!("{error}");
        }
        let (id, revision) = match &command {
            Command::List { .. } => bail!("Use list without a change"),
            Command::Archive { id, revision } | Command::Unarchive { id, revision } => {
                let archived = matches!(command, Command::Archive { .. });
                let plan =
                    self.set_archived(actor.task, *id, *revision, actor.owner()?, archived)?;
                return Ok(PlanChange {
                    plan: plan.clone(),
                    patch: None,
                });
            }
            Command::Set { id, revision, .. } => (*id, *revision),
            Command::Patch { id, revision, .. }
            | Command::Propose { id, revision, .. }
            | Command::Take { id, revision } => (Some(*id), Some(*revision)),
        };
        let already_owns = actor
            .session
            .as_ref()
            .is_some_and(|owner| self.active_for_owner(actor.task, owner).is_some());
        let plan = if let Some(id) = id {
            let revision = revision.context("Updating a plan requires both --id and --revision")?;
            let plan = self.for_update(actor.task, id, revision)?;
            ensure!(
                !plan.archived,
                "This plan is archived. Unarchive it before making changes."
            );
            Some(plan)
        } else {
            ensure!(
                revision.is_none(),
                "Updating a plan requires both --id and --revision"
            );
            None
        };
        let (document, resolve, show_changed) = match command {
            Command::List { .. } | Command::Archive { .. } | Command::Unarchive { .. } => {
                bail!("Not a document change")
            }
            Command::Set {
                mut document,
                resolve,
                ..
            } => {
                for step in &mut document.steps {
                    step.normalize_group();
                }
                (document, resolve, None)
            }
            Command::Patch {
                patch,
                resolve,
                show_changed,
                ..
            } => {
                let current = plan.as_deref().context("Plan id required")?;
                (patch.apply(&current.document)?, resolve, Some(show_changed))
            }
            Command::Propose { message, .. } => {
                let plan = plan.context("Plan id required")?;
                ensure!(
                    Some(&plan.owner) != actor.session.as_ref(),
                    "You already own this plan"
                );
                ensure!(!message.trim().is_empty(), "Explain the proposed change");
                if !plan.proposals.iter().any(|proposal| {
                    proposal.message == message
                        && proposal.author == actor.name
                        && proposal.revision == plan.revision
                }) {
                    plan.proposals.push(Suggestion {
                        id: Uuid::new_v4(),
                        author: actor.name.clone(),
                        message,
                        revision: plan.revision,
                    });
                }
                return Ok(PlanChange {
                    plan: plan.clone(),
                    patch: None,
                });
            }
            Command::Take { .. } => {
                let owner = actor.owner()?;
                let plan = plan.context("Plan id required")?;
                ensure!(!already_owns, "You already have a plan in this task");
                ensure!(
                    !open.contains(&plan.owner),
                    "This plan still has an open owner"
                );
                plan.owner = owner.clone();
                plan.name.clone_from(&actor.name);
                plan.revision += 1;
                plan.collapsed = None;
                return Ok(PlanChange {
                    plan: plan.clone(),
                    patch: None,
                });
            }
        };
        let owner = actor.owner()?;
        document.validate()?;
        for step in &document.steps {
            for link in &step.links {
                // An aged-out To do should not prevent the next plan update.
                ensure!(
                    links.contains(link)
                        || plan.as_ref().is_some_and(|plan| plan
                            .document
                            .step(&step.id)
                            .is_some_and(|old| old.links.contains(link))),
                    "No To do or Question #{link} in this task"
                );
            }
        }
        if let Some(plan) = plan {
            ensure!(
                &plan.owner == owner,
                "Only the owner can edit this plan. Use plan propose instead"
            );
            ensure!(
                resolve
                    .iter()
                    .all(|id| plan.proposals.iter().any(|proposal| proposal.id == *id)),
                "Unknown proposal id"
            );
            let patch = show_changed.map(|show_changed| {
                PatchChanges::between(&plan.document, &document, !resolve.is_empty(), show_changed)
            });
            if patch.as_ref().is_none_or(|patch| !patch.is_empty()) {
                plan.proposals
                    .retain(|proposal| !resolve.contains(&proposal.id));
                plan.document = document;
                plan.revision += 1;
                plan.name.clone_from(&actor.name);
            }
            Ok(PlanChange {
                plan: plan.clone(),
                patch,
            })
        } else {
            ensure!(
                !already_owns,
                "You already own a plan. Run agentium plan list and supply --id and --revision"
            );
            ensure!(resolve.is_empty(), "A new plan cannot resolve proposals");
            self.entries.push(Plan {
                id: Uuid::new_v4(),
                task: actor.task,
                owner: owner.clone(),
                name: actor.name.clone(),
                revision: 1,
                document,
                proposals: Vec::new(),
                archived: false,
                seen: None,
                collapsed: None,
            });
            let plan = self.entries.last().context("Could not create the plan")?;
            Ok(PlanChange {
                plan: plan.clone(),
                patch: None,
            })
        }
    }
}

impl AgentiumApp {
    pub fn plan_request(
        &mut self,
        peer: &[u32],
        request: &Value,
        cx: &mut Context<Self>,
    ) -> Task<Value> {
        let result = self.apply_plan_command(peer, request, cx);
        match result {
            Err(error) => Task::ready(json!({"ok":false,"error": format!("{error:#}")})),
            Ok(response) if request["type"] == "plan_list" => Task::ready(response),
            Ok(response) => {
                let pending = self.plans.writer.last();
                cx.spawn(async move |this, cx| {
                    if let Some(pending) = pending
                        && let Err(error) = pending.await
                    {
                        this.update(cx, |_, cx| cx.notify()).log_err();
                        return json!({
                            "ok": false,
                            "error": format!("Plan is in memory but could not be saved: {error}")
                        });
                    }
                    response
                })
            }
        }
    }

    fn apply_plan_command(
        &mut self,
        peer: &[u32],
        request: &Value,
        cx: &mut Context<Self>,
    ) -> Result<Value> {
        let command: Command = serde_json::from_value(request.clone())?;
        let caller = self.todo_caller(peer, cx)?;
        let task = self
            .todo_caller_task(&caller)
            .context("Plans require a task. Link this arena to a task first")?;
        if let Some(error) = &self.plans.load_error {
            bail!("{error}");
        }
        let include_archived =
            matches!(command, Command::List { all: true }) && caller.coordinator_task.is_none();
        let mut open = HashSet::new();
        let mut names = std::collections::HashMap::new();
        for plan in self.plans.for_task(task, include_archived) {
            if let Some((arena, _, item)) = self
                .tab_for_asker(&plan.owner, cx)
                .and_then(|tab| tab.live())
            {
                open.insert(plan.owner.clone());
                names.insert(plan.id, self.tab_info(item.as_ref(), &arena, cx).title);
            }
        }
        if matches!(command, Command::List { .. }) {
            let plans: Vec<_> = self.plans.for_task(task, include_archived)
                .map(|plan| {
                    json!({
                        "id": plan.id,
                        "owner": names.get(&plan.id).unwrap_or(&plan.name),
                        "yours": caller.coordinator_task.is_none() && caller.asker.as_ref() == Some(&plan.owner),
                        "closed": !open.contains(&plan.owner),
                        "archived": plan.archived,
                        "revision": plan.revision,
                        "document": plan.document,
                        "proposals": plan.proposals,
                    })
                }).collect();
            return Ok(json!({"ok": true, "task": task, "plans": plans}));
        }
        let actor = if caller.coordinator_task.is_some() {
            ensure!(
                matches!(command, Command::Propose { .. }),
                "A Coordinator may only read and propose changes"
            );
            Actor {
                task,
                session: None,
                name: crate::task_coordinator::TITLE.into(),
            }
        } else {
            let arena = caller.arena.context("Agent arena required")?;
            Actor {
                task,
                session: Some(
                    caller
                        .asker
                        .context("Run this command from Claude Code, Codex or Codex ACP")?,
                ),
                name: self.tab_info(caller.item.as_ref(), &arena, cx).title,
            }
        };
        let links = self
            .inbox_todos
            .read(cx)
            .items()
            .iter()
            .filter(|item| item.task_id == Some(task))
            .map(|item| item.id)
            .chain(
                self.inbox_questions
                    .iter()
                    .filter(|question| question.hub_task == Some(task))
                    .map(|question| question.id),
            )
            .collect();
        let archive_change = matches!(command, Command::Archive { .. } | Command::Unarchive { .. });
        let change = self.plans.change(&actor, command, &open, &links)?;
        let mut result = change.response();
        if archive_change {
            result["archived"] = json!(change.plan.archived);
        }
        if change.should_save() {
            self.plans.save(cx);
            cx.notify();
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(task: Uuid) -> Actor {
        Actor {
            task,
            session: Some(InboxAsker::CodexAcp {
                saved_id: Uuid::new_v4(),
            }),
            name: "Codex".into(),
        }
    }

    fn document() -> Result<Document> {
        Ok(serde_json::from_value(json!({
            "goal":"Keep sampling stable",
            "approach":"Start in dev",
            "steps":[
                {"id":"dev","status":"waiting","title":"Check dev","links":[10],"group":"Tracer"},
                {"id":"monitor","status":"in_progress","title":"Inspect monitors","links":[10]},
                {"id":"base","status":"blocked","title":"Roll out to prod","reason":"Decide how to handle renamed monitors","links":[11,12],"description":"Check **all** monitors."},
                {"id":"sample","status":"pending","title":"Enable the rule"}
            ]
        }))?)
    }

    fn set(plan: Option<&Plan>, document: Document) -> Command {
        Command::Set {
            id: plan.map(|plan| plan.id),
            revision: plan.map(|plan| plan.revision),
            document,
            resolve: Vec::new(),
        }
    }

    fn patch(plan: &Plan, changes: Value, resolve: &[Uuid]) -> Result<Command> {
        Ok(serde_json::from_value(json!({
            "type": "plan_patch", "id": plan.id, "revision": plan.revision,
            "patch": changes, "resolve": resolve
        }))?)
    }

    #[test]
    fn numbered_groups_are_cleaned_on_write_and_displayed_without_editing_old_plans() -> Result<()>
    {
        let mut document = document()?;
        let dev = document.steps.first_mut().context("dev")?;
        for (group, title) in [
            ("1　次に進めること", Some("次に進めること")),
            ("２．マージまで", Some("マージまで")),
            ("10) Release", Some("Release")),
            ("1.69.1 の確認", Some("1.69.1 の確認")),
            ("3日間の観測", Some("3日間の観測")),
            ("123", None),
        ] {
            dev.group = Some(group.into());
            assert_eq!(dev.group_title(), title);
            assert_eq!(dev.group.as_deref(), Some(group));
        }

        dev.group = Some("1　Upgrade".into());
        let mut plans = Plans::default();
        let owner = agent(Uuid::new_v4());
        let open = HashSet::new();
        let links = HashSet::from([10, 11, 12]);
        let plan = plans
            .change(&owner, set(None, document), &open, &links)?
            .plan;
        assert_eq!(
            plan.document.step("dev").context("dev")?.group.as_deref(),
            Some("Upgrade")
        );
        let edit = patch(
            &plan,
            json!({
                "steps":[{"id":"monitor","group":"2. Monitor"}],
                "insert":[{"after":"monitor","step":{"id":"verify","title":"Verify","status":"pending","group":"２　Monitor"}}]
            }),
            &[],
        )?;
        let updated = plans.change(&owner, edit, &open, &links)?.plan;
        for id in ["monitor", "verify"] {
            assert_eq!(
                updated
                    .document
                    .step(id)
                    .context("new group")?
                    .group
                    .as_deref(),
                Some("Monitor")
            );
        }
        assert_eq!(
            updated
                .document
                .groups()
                .nth(1)
                .context("joined group")?
                .len(),
            2
        );
        Ok(())
    }

    #[test]
    fn patch_updates_existing_steps_by_id_in_one_revision() -> Result<()> {
        let mut plans = Plans::default();
        let owner = agent(Uuid::new_v4());
        let open = HashSet::new();
        let links = HashSet::from([10, 11, 12]);
        let plan = plans
            .change(&owner, set(None, document()?), &open, &links)?
            .plan;
        let updated = plans.change(
            &owner,
            patch(&plan, json!({
                "approach":"Wait for review, then roll out",
                "steps":[
                    {"id":"base","status":"in_progress","reason":null,"description":null},
                    {"id":"dev","status":"done","group":null},
                    {"id":"monitor","title":"Review monitors","status":"blocked","reason":"Choose monitors","links":[10,13]}
                ]
            }), &[])?,
            &open,
            &HashSet::from([13]),
        )?;
        let result = updated.response();
        assert_eq!(result["changed_fields"], json!(["approach"]));
        assert_eq!(result["changed_steps"], json!(["dev", "monitor", "base"]));
        assert!(result.get("inserted_after").is_none());
        assert!(result.get("steps").is_none());
        let updated = updated.plan;
        let mut expected = document()?;
        expected.approach = "Wait for review, then roll out".into();
        let [dev, monitor, base, _] = expected.steps.as_mut_slice() else {
            bail!("expected four steps");
        };
        dev.status = Status::Done;
        dev.group = None;
        monitor.title = "Review monitors".into();
        monitor.status = Status::Blocked;
        monitor.reason = Some("Choose monitors".into());
        monitor.links.push(13);
        base.status = Status::InProgress;
        base.reason = None;
        base.description = None;
        assert_eq!(updated.document, expected);
        assert_eq!(updated.revision, 2);

        let next = plans
            .change(
                &owner,
                patch(
                    &updated,
                    json!({
                        "goal":"Verify sampling",
                        "steps":[{"id":"dev","links":null},{"id":"monitor","links":[11]}]
                    }),
                    &[],
                )?,
                &open,
                &links,
            )?
            .plan;
        assert_eq!(next.document.goal, "Verify sampling");
        assert!(next.document.step("dev").context("dev")?.links.is_empty());
        assert_eq!(
            next.document.step("monitor").context("monitor")?.links,
            [11]
        );
        assert_eq!(next.revision, 3);
        Ok(())
    }

    #[test]
    fn link_deltas_preserve_order_and_only_real_changes_advance_the_revision() -> Result<()> {
        let mut plans = Plans::default();
        let mut owner = agent(Uuid::new_v4());
        let open = HashSet::new();
        let links = HashSet::from([10, 11, 12, 13]);
        let plan = plans
            .change(&owner, set(None, document()?), &open, &links)?
            .plan;
        let edits = json!({"steps":[
            {"id":"dev","add_links":[10],"remove_links":[99]},
            {"id":"base","add_links":[12,13,10,13],"remove_links":[11,99]}
        ]});
        let change = plans.change(&owner, patch(&plan, edits.clone(), &[])?, &open, &links)?;
        assert!(change.should_save());
        assert_eq!(change.response()["changed_steps"], json!(["base"]));
        assert_eq!(
            change.plan.document.step("base").context("base")?.links,
            [12, 13, 10]
        );
        let updated = change.plan;
        assert_eq!(updated.revision, 2);

        let retry = || patch(&updated, edits.clone(), &[]);
        assert!(
            plans
                .change(&owner, patch(&plan, edits.clone(), &[])?, &open, &links)
                .is_err()
        );
        assert!(
            plans
                .change(&agent(owner.task), retry()?, &open, &links)
                .is_err()
        );
        owner.name = "Renamed agent".into();
        let repeated = plans.change(&owner, retry()?, &open, &HashSet::new())?;
        assert!(!repeated.should_save());
        assert_eq!(repeated.plan.name, updated.name);
        assert_eq!(repeated.plan.document, updated.document);
        assert_eq!(
            repeated.response(),
            json!({
                "ok":true,"id":plan.id,"revision":2,"proposals":[],"changed_fields":[],"changed_steps":[]
            })
        );

        let goal = json!({"goal":"Verify sampling", "approach":updated.document.approach});
        let result = plans
            .change(&owner, patch(&updated, goal, &[])?, &open, &links)?
            .response();
        assert_eq!(result["revision"], 3);
        assert_eq!(result["changed_fields"], json!(["goal"]));
        assert_eq!(result["changed_steps"], json!([]));
        Ok(())
    }

    #[test]
    fn insertions_chain_and_report_complete_changed_steps_in_plan_order() -> Result<()> {
        let mut plans = Plans::default();
        let owner = agent(Uuid::new_v4());
        let open = HashSet::new();
        let links = HashSet::from([10, 11, 12]);
        let plan = plans
            .change(&owner, set(None, document()?), &open, &links)?
            .plan;
        let command = serde_json::from_value(json!({
            "type":"plan_patch","id":plan.id,"revision":1,"show_changed":true,
            "patch":{
                "steps":[{"id":"dev","status":"done"}],
                "insert":[
                    {"after":"dev","step":{"id":"verify","title":"Verify","status":"waiting","links":[11]}},
                    {"after":"verify","step":{"id":"report","title":"Report","status":"pending"}},
                    {"after":"verify","step":{"id":"notes","title":"Notes","status":"pending","group":null}},
                    {"after":"monitor","step":{"id":"review","title":"Review","status":"pending","group":"Review"}},
                    {"step":{"id":"close","title":"Close","status":"pending"}},
                    {"after":null,"step":{"id":"start","title":"Start","status":"done"}}
                ]
            }
        }))?;
        let change = plans.change(&owner, command, &open, &links)?;
        let document = &change.plan.document;
        assert_eq!(
            document
                .steps
                .iter()
                .map(|step| step.id.as_str())
                .collect::<Vec<_>>(),
            [
                "start", "dev", "verify", "notes", "report", "monitor", "review", "base", "sample",
                "close"
            ]
        );
        for id in ["verify", "report"] {
            assert_eq!(
                document
                    .step(id)
                    .context("inherited group")?
                    .group
                    .as_deref(),
                Some("Tracer")
            );
        }
        assert_eq!(document.step("notes").context("notes")?.group, None);
        assert_eq!(
            document.step("review").context("review")?.group.as_deref(),
            Some("Review")
        );
        let result = change.response();
        assert_eq!(result["revision"], 2);
        assert_eq!(result["changed_fields"], json!([]));
        let changed = [
            "start", "dev", "verify", "notes", "report", "review", "close",
        ];
        assert_eq!(result["changed_steps"], json!(changed));
        assert_eq!(
            result["inserted_after"],
            json!({
                "start": null,
                "verify": "dev",
                "notes": "verify",
                "report": "notes",
                "review": "monitor",
                "close": "sample"
            })
        );
        assert_eq!(result["steps"], json!(changed.map(|id| document.step(id))));
        assert_eq!(
            result["steps"][2],
            json!({
                "id":"verify","title":"Verify","status":"waiting","links":[11],"group":"Tracer"
            })
        );
        Ok(())
    }

    #[test]
    fn insertions_report_positions_without_requiring_full_steps() -> Result<()> {
        let mut plans = Plans::default();
        let owner = agent(Uuid::new_v4());
        let open = HashSet::new();
        let links = HashSet::from([10, 11, 12]);
        let plan = plans
            .change(&owner, set(None, document()?), &open, &links)?
            .plan;
        let insert = json!({"insert":[
            {"step":{"id":"report","title":"Report","status":"pending"}},
            {"after":null,"step":{"id":"start","title":"Start","status":"done"}}
        ]});
        let change = plans.change(&owner, patch(&plan, insert, &[])?, &open, &links)?;
        let result = change.response();
        assert_eq!(result["changed_steps"], json!(["start", "report"]));
        assert_eq!(
            result["inserted_after"],
            json!({"start":null, "report":"sample"})
        );
        assert!(result.get("steps").is_none());

        let update = serde_json::from_value(json!({
            "type":"plan_patch","id":plan.id,"revision":change.plan.revision,"show_changed":true,
            "patch":{"steps":[{"id":"report","status":"done"}]}
        }))?;
        let result = plans.change(&owner, update, &open, &links)?.response();
        assert_eq!(result["changed_steps"], json!(["report"]));
        assert!(result.get("inserted_after").is_none());
        assert_eq!(
            result["steps"],
            json!([{"id":"report","title":"Report","status":"done"}])
        );
        Ok(())
    }

    #[test]
    fn insert_after_distinguishes_forward_self_and_missing_references() -> Result<()> {
        let original = document()?;
        for (after, message) in [
            (
                "t9",
                "Step t9 is inserted later. Insertions run in array order. Move t9 before this insertion.",
            ),
            ("t7", "Step t7 cannot be inserted after itself."),
            ("missing", "Unknown step in insert.after: missing"),
        ] {
            let patch: DocumentPatch = serde_json::from_value(json!({"insert":[
                {"after":after,"step":{"id":"t7","title":"Report","status":"pending"}},
                {"step":{"id":"t8","title":"Review","status":"pending"}},
                {"step":{"id":"t9","title":"Verify","status":"pending"}}
            ]}))?;
            let error = patch
                .apply(&original)
                .err()
                .context("expected invalid insert.after")?;
            assert_eq!(error.to_string(), message);
        }
        Ok(())
    }

    #[test]
    fn invalid_patches_leave_the_whole_plan_and_proposals_intact() -> Result<()> {
        let mut plans = Plans::default();
        let owner = agent(Uuid::new_v4());
        let peer = agent(owner.task);
        let open = HashSet::new();
        let links = HashSet::from([10, 11, 12]);
        let plan = plans
            .change(&owner, set(None, document()?), &open, &links)?
            .plan;
        let proposed = plans
            .change(
                &peer,
                Command::Propose {
                    id: plan.id,
                    revision: 1,
                    message: "Verify dev".into(),
                },
                &open,
                &links,
            )?
            .plan;
        let proposal = proposed.proposals.first().context("proposal")?.id;
        let update = json!({"steps":[{"id":"dev","status":"done"}]});
        for other in [&peer, &agent(Uuid::new_v4())] {
            assert!(
                plans
                    .change(
                        other,
                        patch(&plan, update.clone(), &[proposal])?,
                        &open,
                        &links
                    )
                    .is_err()
            );
        }
        for invalid in [
            json!({"steps":[{"id":"dev","status":"done"},{"id":"missing","status":"done"}]}),
            json!({"steps":[{"id":"dev","status":"done"},{"id":"dev","title":"Again"}]}),
            json!({"steps":[{"id":"base","reason":null}]}),
            json!({"steps":[{"id":"dev","links":[13]}]}),
            json!({"steps":[{"id":"dev","links":[10,10]}]}),
            json!({"steps":[{"id":"dev","links":null,"add_links":[]}]}),
            json!({"steps":[{"id":"dev","links":[10],"remove_links":[]}]}),
            json!({"steps":[{"id":"dev","add_links":[11,10],"remove_links":[11]}]}),
            json!({"steps":[{"id":"dev","add_links":[13]}]}),
            json!({"insert":[{"step":{"id":"dev","title":"Again","status":"pending"}}]}),
            json!({"insert":[{"step":{"id":"new","title":"New","status":"pending","links":[13]}}]}),
            json!({"insert":[{"step":{"id":"new","title":"New","status":"blocked"}}]}),
            json!({"insert":[{"step":{"id":"new","title":"New"}}]}),
            json!({"steps":[{"id":"new","status":"done"}],
                   "insert":[{"step":{"id":"new","title":"New","status":"pending"}}]}),
            json!({"insert":[
                {"after":"later","step":{"id":"new","title":"New","status":"pending"}},
                {"step":{"id":"later","title":"Later","status":"pending"}}
            ]}),
            json!({"steps":[{"id":"dev","status":"done"}],"insert":[
                {"step":{"id":"new","title":"New","status":"pending"}},
                {"step":{"id":"new","title":"Duplicate","status":"pending"}}
            ]}),
            json!({"steps":[{"id":"dev","title":" "}]}),
            json!({"goal":""}),
        ] {
            assert!(
                plans
                    .change(&owner, patch(&plan, invalid, &[proposal])?, &open, &links)
                    .is_err()
            );
        }
        for malformed in [
            json!({"steps":[{"status":"done"}]}),
            json!({"steps":[{"id":"dev","status":null}]}),
            json!({"steps":[{"id":"dev","title":null}]}),
            json!({"steps":[{"id":"dev","link":[12]}]}),
            json!({"steps":[{"id":"dev","add_links":null}]}),
            json!({"insert":[{"after":42,"step":{}}]}),
            json!({"approach":null}),
            json!({"other":true}),
        ] {
            assert!(patch(&plan, malformed, &[]).is_err());
        }
        assert!(
            plans
                .change(
                    &owner,
                    patch(&plan, update.clone(), &[Uuid::new_v4()])?,
                    &open,
                    &links
                )
                .is_err()
        );
        let current = plans.entries.first().context("plan")?;
        assert_eq!(current.document, plan.document);
        assert_eq!(current.revision, plan.revision);
        assert_eq!(
            current.proposals.first().context("still pending")?.id,
            proposal
        );

        let updated = plans
            .change(&owner, patch(&plan, update.clone(), &[])?, &open, &links)?
            .plan;
        assert_eq!(updated.proposals.len(), 1);
        assert!(
            plans
                .change(&owner, patch(&plan, update, &[proposal])?, &open, &links)
                .is_err()
        );
        let resolved = plans.change(
            &owner,
            patch(&updated, json!({}), &[proposal])?,
            &open,
            &links,
        )?;
        assert!(resolved.should_save());
        assert_eq!(resolved.response()["changed_fields"], json!(["proposals"]));
        assert_eq!(resolved.response()["changed_steps"], json!([]));
        let resolved = resolved.plan;
        assert_eq!(resolved.document, updated.document);
        assert!(resolved.proposals.is_empty());
        assert_eq!(resolved.revision, 3);
        Ok(())
    }

    #[test]
    fn only_the_owner_can_accept_or_dismiss_proposals() -> Result<()> {
        let mut plans = Plans::default();
        let task = Uuid::new_v4();
        let mut author = agent(task);
        author.session = Some(InboxAsker::ClaudeSession {
            session_id: "original".into(),
        });
        let peer = agent(task);
        let coordinator = Actor {
            task,
            session: None,
            name: "Coordinator".into(),
        };
        let links = HashSet::from([10, 11, 12]);
        let open = HashSet::from([author.owner()?.clone()]);
        let plan = plans
            .change(&author, set(None, document()?), &open, &links)?
            .plan;
        assert!(
            plans
                .change(&author, set(None, document()?), &open, &links)
                .is_err()
        );
        let second = plans
            .change(&peer, set(None, document()?), &open, &links)?
            .plan;
        assert_ne!(plan.id, second.id);
        for actor in [&coordinator, &peer] {
            assert!(
                plans
                    .change(actor, set(Some(&plan), document()?), &open, &links)
                    .is_err()
            );
            let suggest = || Command::Propose {
                id: plan.id,
                revision: 1,
                message: "Verify SLOs".into(),
            };
            let proposed = plans.change(actor, suggest(), &open, &links)?.plan;
            assert_eq!(proposed.document, plan.document);
            assert_eq!(proposed.revision, 1);
            assert_eq!(
                plans
                    .change(actor, suggest(), &open, &links)?
                    .plan
                    .proposals
                    .len(),
                proposed.proposals.len()
            );
        }
        let original = plans.entries.first().context("first plan")?;
        assert_eq!(original.proposals.len(), 2);
        let proposal = original.proposals.first().context("proposal")?.id;
        let mut update = document()?;
        update.approach = "Start in dev and verify SLOs".into();
        let reviewed = plans
            .change(
                &author,
                Command::Set {
                    id: Some(plan.id),
                    revision: Some(1),
                    document: update.clone(),
                    resolve: vec![proposal],
                },
                &open,
                &links,
            )?
            .plan;
        assert_eq!(reviewed.document, update);
        assert_eq!(reviewed.proposals.len(), 1);
        assert!(
            plans
                .change(&author, set(Some(&plan), document()?), &open, &links)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn archiving_frees_the_owner_and_restoring_never_replaces_an_active_plan() -> Result<()> {
        let mut plans = Plans::default();
        let owner = agent(Uuid::new_v4());
        let peer = agent(owner.task);
        let links = HashSet::from([10, 11, 12]);
        let open = HashSet::new();
        let plan = plans
            .change(&owner, set(None, document()?), &open, &links)?
            .plan;
        let archive = |revision| Command::Archive {
            id: plan.id,
            revision,
        };
        let restore = |revision| Command::Unarchive {
            id: plan.id,
            revision,
        };
        assert!(plans.change(&peer, archive(1), &open, &links).is_err());
        assert!(plans.change(&owner, archive(0), &open, &links).is_err());
        assert!(plans.change(&owner, restore(1), &open, &links).is_err());
        assert!(
            plans
                .change(&agent(Uuid::new_v4()), archive(1), &open, &links)
                .is_err()
        );
        let archived = plans.change(&owner, archive(1), &open, &links)?.plan;
        assert!(archived.archived);
        assert_eq!(archived.revision, 2);
        assert_eq!(plans.for_task(owner.task, false).count(), 0);
        assert_eq!(plans.for_task(owner.task, true).count(), 1);
        assert!(plans.active_for_owner(owner.task, owner.owner()?).is_none());
        assert!(plans.change(&owner, archive(2), &open, &links).is_err());
        assert!(plans.change(&peer, restore(2), &open, &links).is_err());
        assert!(plans.change(&owner, restore(1), &open, &links).is_err());
        assert!(
            plans
                .change(&owner, set(Some(&archived), document()?), &open, &links)
                .is_err()
        );
        assert!(
            plans
                .change(
                    &owner,
                    patch(&archived, json!({"goal":"Change"}), &[])?,
                    &open,
                    &links
                )
                .is_err()
        );
        assert!(
            plans
                .change(
                    &peer,
                    Command::Take {
                        id: plan.id,
                        revision: 2
                    },
                    &open,
                    &links
                )
                .is_err()
        );
        let coordinator = Actor {
            task: owner.task,
            session: None,
            name: "Coordinator".into(),
        };
        assert!(
            plans
                .change(&coordinator, restore(2), &open, &links)
                .is_err()
        );
        assert!(
            plans
                .change(
                    &coordinator,
                    Command::Propose {
                        id: plan.id,
                        revision: 2,
                        message: "Check".into(),
                    },
                    &open,
                    &links
                )
                .is_err()
        );

        let next = plans
            .change(&owner, set(None, document()?), &open, &links)?
            .plan;
        assert_ne!(next.id, plan.id);
        assert_eq!(plans.for_task(owner.task, true).count(), 2);
        assert_eq!(
            plans
                .for_task(owner.task, false)
                .map(|plan| plan.id)
                .collect::<Vec<_>>(),
            [next.id]
        );
        assert!(plans.change(&owner, restore(2), &open, &links).is_err());
        assert_eq!(
            plans
                .active_for_owner(owner.task, owner.owner()?)
                .map(|plan| plan.id),
            Some(next.id)
        );
        plans.set_archived(next.task, next.id, next.revision, &next.owner, true)?;
        let restored = plans.change(&owner, restore(2), &open, &links)?.plan;
        assert!(!restored.archived);
        assert_eq!(restored.id, plan.id);
        assert_eq!(restored.revision, 3);
        assert_eq!(restored.owner, plan.owner);
        assert_eq!(restored.document, plan.document);
        assert_eq!(
            plans
                .active_for_owner(owner.task, owner.owner()?)
                .map(|plan| plan.id),
            Some(plan.id)
        );
        Ok(())
    }

    #[test]
    fn plans_saved_before_archiving_remain_active() -> Result<()> {
        let mut plans = Plans::default();
        let owner = agent(Uuid::new_v4());
        let plan = plans
            .change(
                &owner,
                set(None, document()?),
                &HashSet::new(),
                &HashSet::from([10, 11, 12]),
            )?
            .plan;
        let mut saved = serde_json::to_value(&plan)?;
        saved.as_object_mut().context("plan")?.remove("archived");
        let restored: Plan = serde_json::from_value(saved)?;
        assert!(!restored.archived);
        assert_eq!(restored.document, plan.document);
        Ok(())
    }

    #[test]
    fn handoff_needs_a_closed_owner_in_the_same_task_and_current_revision() -> Result<()> {
        let mut plans = Plans::default();
        let task = Uuid::new_v4();
        let author = agent(task);
        let other = agent(task);
        let links = HashSet::from([10, 11, 12]);
        let open = HashSet::from([author.owner()?.clone()]);
        let plan = plans
            .change(&author, set(None, document()?), &open, &links)?
            .plan;
        assert!(plans.active_for_owner(task, other.owner()?).is_none());
        assert!(
            plans
                .active_for_owner(Uuid::new_v4(), author.owner()?)
                .is_none()
        );
        let take = |revision| Command::Take {
            id: plan.id,
            revision,
        };
        assert!(plans.change(&other, take(1), &open, &links).is_err());
        let closed = HashSet::new();
        assert!(
            plans
                .change(&agent(Uuid::new_v4()), take(1), &closed, &links)
                .is_err()
        );
        assert!(plans.change(&other, take(0), &closed, &links).is_err());
        let adopted = plans.change(&other, take(1), &closed, &links)?.plan;
        assert!(plans.active_for_owner(task, author.owner()?).is_none());
        assert_eq!(
            plans
                .active_for_owner(task, other.owner()?)
                .map(|plan| plan.id),
            Some(plan.id)
        );
        assert_eq!(&adopted.owner, other.owner()?);
        assert_eq!(adopted.document, plan.document);
        assert_eq!(adopted.revision, 2);
        assert!(
            plans
                .change(&author, set(Some(&adopted), document()?), &open, &links)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn links_are_optional_scoped_and_independent_of_step_status() -> Result<()> {
        let mut plans = Plans::default();
        let actor = agent(Uuid::new_v4());
        let open = HashSet::new();
        let links = HashSet::from([10, 11]);
        assert!(
            plans
                .change(&actor, set(None, document()?), &open, &links)
                .is_err()
        );
        let links = HashSet::from([10, 11, 12]);
        let mut invalid = document()?;
        invalid
            .steps
            .push(invalid.steps.first().context("step")?.clone());
        assert!(
            plans
                .change(&actor, set(None, invalid), &open, &links)
                .is_err()
        );
        let plan = plans
            .change(&actor, set(None, document()?), &open, &links)?
            .plan;
        let updated = plans
            .change(
                &actor,
                set(Some(&plan), document()?),
                &open,
                &HashSet::new(),
            )?
            .plan;
        assert_eq!(
            updated
                .document
                .steps
                .iter()
                .filter(|step| step.status.current())
                .count(),
            3
        );
        assert_eq!(updated.document, plan.document);
        Ok(())
    }

    #[gpui::test]
    async fn plans_survive_restart_with_owner_view_state_and_pending_changes(
        cx: &mut gpui::TestAppContext,
    ) {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("plans.json");
        let mut plans = Plans::load(path.clone());
        let owner = agent(Uuid::new_v4());
        let open = HashSet::new();
        let links = HashSet::from([10, 11, 12]);
        let plan = plans
            .change(
                &owner,
                set(None, document().expect("document")),
                &open,
                &links,
            )
            .expect("create")
            .plan;
        plans
            .change(
                &agent(owner.task),
                Command::Propose {
                    id: plan.id,
                    revision: 1,
                    message: "Check thresholds".into(),
                },
                &open,
                &links,
            )
            .expect("propose");
        let entry = plans.entries.first_mut().expect("plan");
        entry.collapsed = Some(true);
        entry.seen = Some(entry.document.clone());
        plans
            .set_archived(plan.task, plan.id, plan.revision, &plan.owner, true)
            .expect("archive");
        cx.update(|cx| plans.save(cx));
        plans.writer.last().expect("pending").await.expect("write");
        let loaded = Plans::load(path.clone());
        let restored = loaded.entries.first().expect("plan");
        assert_eq!(restored.owner, plan.owner);
        assert!(restored.archived);
        assert_eq!(restored.revision, 2);
        assert!(loaded.active_for_owner(plan.task, &plan.owner).is_none());
        assert_eq!(restored.seen, Some(plan.document));
        assert_eq!(restored.collapsed, Some(true));
        assert_eq!(restored.proposals.len(), 1);
        assert_eq!(loaded.max_link_id(), 12);
        std::fs::write(&path, b"invalid").expect("fixture");
        let mut invalid = Plans::load(path.clone());
        assert!(invalid.load_error.is_some());
        cx.update(|cx| invalid.save(cx));
        assert!(invalid.writer.last().is_none());
        assert_eq!(std::fs::read(&path).expect("read"), b"invalid");
    }
}
