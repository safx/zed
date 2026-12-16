use std::{collections::HashSet, path::PathBuf};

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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Document {
    pub goal: String,
    pub approach: String,
    pub steps: Vec<Step>,
}

impl Document {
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
    pub seen: Option<Document>,
    #[serde(default)]
    pub collapsed: Option<bool>,
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum Command {
    #[serde(rename = "plan_list")]
    List,
    #[serde(rename = "plan_set")]
    Set {
        id: Option<Uuid>,
        revision: Option<u64>,
        document: Document,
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

    pub(crate) fn for_owner(&self, task: Uuid, owner: &InboxAsker) -> Option<&Plan> {
        self.entries
            .iter()
            .find(|plan| plan.task == task && &plan.owner == owner)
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
    ) -> Result<Plan> {
        if let Some(error) = &self.load_error {
            bail!("{error}");
        }
        let (id, revision) = match &command {
            Command::List => bail!("Use list without a change"),
            Command::Set { id, revision, .. } => (*id, *revision),
            Command::Propose { id, revision, .. } | Command::Take { id, revision } => {
                (Some(*id), Some(*revision))
            }
        };
        let already_owns = actor
            .session
            .as_ref()
            .is_some_and(|owner| self.for_owner(actor.task, owner).is_some());
        let plan = if let Some(id) = id {
            let plan = self
                .entries
                .iter_mut()
                .find(|plan| plan.task == actor.task && plan.id == id)
                .context("No such plan in this task")?;
            ensure!(
                Some(plan.revision) == revision,
                "Run agentium plan list and use the current --revision"
            );
            Some(plan)
        } else {
            ensure!(
                revision.is_none(),
                "Updating a plan requires both --id and --revision"
            );
            None
        };
        match command {
            Command::List => bail!("Not a plan change"),
            Command::Set {
                document, resolve, ..
            } => {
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
                    plan.proposals
                        .retain(|proposal| !resolve.contains(&proposal.id));
                    plan.document = document;
                    plan.revision += 1;
                    plan.name.clone_from(&actor.name);
                    Ok(plan.clone())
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
                        seen: None,
                        collapsed: None,
                    });
                    self.entries
                        .last()
                        .cloned()
                        .context("Could not create the plan")
                }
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
                Ok(plan.clone())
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
                Ok(plan.clone())
            }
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
        let mut open = HashSet::new();
        let mut names = std::collections::HashMap::new();
        for plan in self.plans.entries.iter().filter(|plan| plan.task == task) {
            if let Some((arena, _, item)) = self
                .tab_for_asker(&plan.owner, cx)
                .and_then(|tab| tab.live())
            {
                open.insert(plan.owner.clone());
                names.insert(plan.id, self.tab_info(item.as_ref(), &arena, cx).title);
            }
        }
        if matches!(command, Command::List) {
            let plans: Vec<_> = self.plans.entries.iter()
                .filter(|plan| plan.task == task)
                .map(|plan| {
                    json!({
                        "id": plan.id,
                        "owner": names.get(&plan.id).unwrap_or(&plan.name),
                        "yours": caller.coordinator_task.is_none() && caller.asker.as_ref() == Some(&plan.owner),
                        "closed": !open.contains(&plan.owner),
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
        let plan = self.plans.change(&actor, command, &open, &links)?;
        let result =
            json!({"ok":true,"id":plan.id,"revision":plan.revision,"proposals":plan.proposals});
        self.plans.save(cx);
        cx.notify();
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
        let plan = plans.change(&author, set(None, document()?), &open, &links)?;
        assert!(
            plans
                .change(&author, set(None, document()?), &open, &links)
                .is_err()
        );
        let second = plans.change(&peer, set(None, document()?), &open, &links)?;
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
            let proposed = plans.change(actor, suggest(), &open, &links)?;
            assert_eq!(proposed.document, plan.document);
            assert_eq!(proposed.revision, 1);
            assert_eq!(
                plans
                    .change(actor, suggest(), &open, &links)?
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
        let reviewed = plans.change(
            &author,
            Command::Set {
                id: Some(plan.id),
                revision: Some(1),
                document: update.clone(),
                resolve: vec![proposal],
            },
            &open,
            &links,
        )?;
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
    fn handoff_needs_a_closed_owner_in_the_same_task_and_current_revision() -> Result<()> {
        let mut plans = Plans::default();
        let task = Uuid::new_v4();
        let author = agent(task);
        let other = agent(task);
        let links = HashSet::from([10, 11, 12]);
        let open = HashSet::from([author.owner()?.clone()]);
        let plan = plans.change(&author, set(None, document()?), &open, &links)?;
        assert!(plans.for_owner(task, other.owner()?).is_none());
        assert!(plans.for_owner(Uuid::new_v4(), author.owner()?).is_none());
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
        let adopted = plans.change(&other, take(1), &closed, &links)?;
        assert!(plans.for_owner(task, author.owner()?).is_none());
        assert_eq!(
            plans.for_owner(task, other.owner()?).map(|plan| plan.id),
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
        let plan = plans.change(&actor, set(None, document()?), &open, &links)?;
        let updated = plans.change(
            &actor,
            set(Some(&plan), document()?),
            &open,
            &HashSet::new(),
        )?;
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
            .expect("create");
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
        cx.update(|cx| plans.save(cx));
        plans.writer.last().expect("pending").await.expect("write");
        let loaded = Plans::load(path.clone());
        let restored = loaded.entries.first().expect("plan");
        assert_eq!(restored.owner, plan.owner);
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
