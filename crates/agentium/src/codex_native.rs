use std::{
    collections::BTreeSet,
    os::unix::fs::PermissionsExt as _,
    path::Path,
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, bail, ensure};
use async_tungstenite::{WebSocketStream, accept_async, client_async, tungstenite::Message};
use collections::HashMap;
use futures::{FutureExt as _, StreamExt as _};
use gpui::{App, AppContext as _, Global, Task};
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::{Value, json};
use smol::{
    channel::{Receiver, Sender},
    net::unix::{UnixListener, UnixStream},
};
use tempfile::TempDir;
use util::{ResultExt as _, process::Child};
use uuid::Uuid;

use crate::arena::TitleState;

#[derive(Default, Deserialize)]
#[serde(default)]
struct UserSettings {
    agentium: CodexSettings,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct CodexSettings {
    codex_permission_profile: Option<String>,
}

impl Global for CodexSettings {}

pub fn load_settings(content: &str, cx: &mut App) {
    if content.trim().is_empty() {
        cx.set_global(CodexSettings::default());
    } else if let Some(settings) =
        settings::parse_json_with_comments::<UserSettings>(content).log_err()
    {
        cx.set_global(settings.agentium);
    }
}

pub(crate) fn permission_profile(cx: &App) -> Option<String> {
    cx.try_global::<CodexSettings>()?
        .codex_permission_profile
        .clone()
}

type Socket = WebSocketStream<UnixStream>;

pub(crate) struct Launch {
    pub endpoint: String,
    server: Server,
    listener: UnixListener,
    upstream: Socket,
}

struct Server {
    child: Child,
    _directory: TempDir,
}

impl Drop for Server {
    fn drop(&mut self) {
        if !matches!(self.child.try_status().log_err(), Some(Some(_))) {
            self.child.kill().log_err();
        }
    }
}

impl Launch {
    pub async fn start(directory: &Path, environment: HashMap<String, String>) -> Result<Self> {
        // sockaddr_un.sun_path is only 104 bytes on macOS. The default per-user
        // temporary path can consume nearly all of that before the socket name.
        let sockets = tempfile::Builder::new()
            .prefix("agentium-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in("/tmp")?;
        let address = sockets.path().join("server");
        let terminal = sockets.path().join("tui");
        let listener = UnixListener::bind(&terminal)?;
        let mut command = util::command::new_std_command("codex");
        command
            .args([
                "app-server",
                "--listen",
                &format!("unix://{}", address.display()),
            ])
            .envs(environment)
            .env("TERM_PROGRAM", "agentium")
            .current_dir(directory);
        let child = Child::spawn(command, Stdio::null(), Stdio::null(), Stdio::inherit()).context(
            "Could not start codex app-server. Check that codex is on the terminal PATH",
        )?;
        let mut server = Server {
            child,
            _directory: sockets,
        };
        let deadline = Instant::now() + Duration::from_secs(15);
        let stream = loop {
            if let Some(status) = server.child.try_status()? {
                bail!("codex app-server exited during startup ({status})");
            }
            match UnixStream::connect(&address).await {
                Ok(stream) => break stream,
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                    ) && Instant::now() < deadline =>
                {
                    io_timer(Duration::from_millis(25)).await
                }
                Err(error) => return Err(error).context("Could not connect to codex app-server"),
            };
        };
        let (upstream, _) =
            with_timeout(async { Ok(client_async("ws://localhost/rpc", stream).await?) }).await?;
        Ok(Self {
            endpoint: format!("unix://{}", terminal.display()),
            server,
            listener,
            upstream,
        })
    }

    pub fn attach(self, profile: Option<String>, cx: &mut App) -> (Tab, Receiver<Event>) {
        let (events, receiver) = smol::channel::unbounded();
        let (submissions, mailbox) = smol::channel::bounded(32);
        let state = Arc::new(Mutex::new(State::default()));
        let relay = cx.background_spawn({
            let state = state.clone();
            async move {
                let result = relay(
                    self.listener,
                    self.upstream,
                    profile,
                    &state,
                    &events,
                    mailbox,
                )
                .await;
                events.try_send(Event::State(State::default())).log_err();
                if let Err(error) = result {
                    let detail = format!("Codex connection ended: {error:#}");
                    if events.send(Event::Error(detail.clone())).await.is_err() {
                        log::error!("{detail}");
                    }
                }
            }
        });
        (
            Tab {
                server: self.server,
                state,
                submissions,
                _relay: relay,
            },
            receiver,
        )
    }
}

pub(crate) struct Tab {
    server: Server,
    state: Arc<Mutex<State>>,
    submissions: Sender<Submission>,
    _relay: Task<()>,
}

impl Tab {
    pub fn server_pid(&mut self) -> Option<u32> {
        match self.server.child.try_status().log_err()? {
            None => Some(self.server.child.id()),
            Some(_) => None,
        }
    }

    pub fn state(&self) -> State {
        if self.submissions.is_closed() {
            State::default()
        } else {
            self.state.lock().clone()
        }
    }

    pub fn provisional_thread(&self) -> Option<Uuid> {
        let state = self.state.lock();
        state.loaded_thread().filter(|_| !state.persisted)
    }

    pub fn saved_thread(&self) -> Option<Uuid> {
        let state = self.state.lock();
        state.selected_thread.filter(|_| state.persisted)
    }

    pub fn submit(&self, text: &str, thread: Uuid) -> Result<()> {
        let state = self.state();
        state.check_go(text)?;
        let request = state.submission(text, false)?;
        ensure!(
            request.thread == thread,
            "The assigned Codex conversation changed"
        );
        self.enqueue(request)
    }

    pub fn submit_confirmed(&self, text: &str, steer: bool, cx: &App) -> Result<Task<Result<()>>> {
        let mut request = self.state().submission(text, steer)?;
        let (sender, receipt) = futures::channel::oneshot::channel();
        request.receipt = Some(sender);
        self.enqueue(request)?;
        Ok(cx.background_spawn(async move {
            with_timeout(async {
                receipt
                    .await
                    .context("Codex disconnected before confirming delivery")?
            })
            .await
        }))
    }

    fn enqueue(&self, request: Submission) -> Result<()> {
        self.submissions
            .try_send(request)
            .map_err(|_| anyhow::anyhow!("Codex connection is busy or closed"))
    }
}

pub(crate) enum Event {
    State(State),
    Limits(Limits),
    Error(String),
}

#[derive(Default, Clone, Debug, PartialEq)]
pub(crate) struct State {
    selected_thread: Option<Uuid>,
    pub model: Option<String>,
    pub persisted: bool,
    pub status: Option<TitleState>,
    turn_id: Option<String>,
    pub source: Option<Arc<crate::task_coordinator::Source>>,
    pub todos: TodoActivity,
    queue_synced: bool,
    pub answered_at: Option<Instant>,
}

pub(crate) const TURN_END_WARNING: Duration = Duration::from_secs(30);

#[derive(Default, Clone, Debug, PartialEq)]
pub(crate) struct TodoActivity {
    pub queued: BTreeSet<u64>,
    pub working: BTreeSet<u64>,
}

fn go_ids(text: &str) -> impl Iterator<Item = u64> + '_ {
    let mut lines = text.lines();
    let overview = lines.next() == Some("[from: Task Overview]")
        && lines.next() == Some(crate::inbox_todo_view::TODO_REQUEST_HEADER);
    lines.filter_map(move |line| {
        if !overview {
            return None;
        }
        line.strip_prefix("Go: #")?.split_once(' ')?.0.parse().ok()
    })
}

struct QueueRead {
    thread: Uuid,
    id: String,
    todos: BTreeSet<u64>,
    cursors: BTreeSet<String>,
    refresh: bool,
}

impl QueueRead {
    fn new(thread: Uuid) -> Self {
        Self {
            thread,
            id: format!("agentium-{}", Uuid::new_v4()),
            todos: BTreeSet::new(),
            cursors: BTreeSet::new(),
            refresh: false,
        }
    }

    // A change during pagination invalidates the entire snapshot. Coalesce
    // notifications without ever replacing a newer queue with stale pages.
    fn refresh(pending: &mut Option<Self>, thread: Uuid) -> Option<Message> {
        if let Some(read) = pending {
            read.refresh = true;
            return None;
        }
        let read = Self::new(thread);
        let frame = read.request(None);
        *pending = Some(read);
        Some(frame)
    }

    fn receive(
        mut self,
        message: &Value,
        state: &mut State,
        pending: &mut Option<Self>,
    ) -> Result<Option<Message>> {
        let Some(thread) = state.loaded_thread() else {
            return Ok(None);
        };
        if self.refresh || self.thread != thread {
            return Ok(Self::refresh(pending, thread));
        }
        if let Some(cursor) = self.page(rpc_result(message)?)? {
            self.id = format!("agentium-{}", Uuid::new_v4());
            let frame = self.request(Some(&cursor));
            *pending = Some(self);
            return Ok(Some(frame));
        }
        state.todos.queued = self.todos;
        state.queue_synced = true;
        Ok(None)
    }

    fn request(&self, cursor: Option<&str>) -> Message {
        Message::text(
            json!({
                "id": self.id, "method":"thread/queue/list",
                "params":{"threadId":self.thread,"cursor":cursor,"limit":100}
            })
            .to_string(),
        )
    }

    fn page(&mut self, result: &Value) -> Result<Option<String>> {
        for entry in result["data"].as_array().context("Missing Codex queue")? {
            for part in entry["input"].as_array().into_iter().flatten() {
                if part["type"] == "text"
                    && let Some(text) = part["text"].as_str()
                {
                    self.todos.extend(go_ids(text));
                }
            }
        }
        let Some(cursor) = result["nextCursor"].as_str() else {
            return Ok(None);
        };
        ensure!(
            self.cursors.insert(cursor.to_owned()),
            "Repeated Codex queue cursor"
        );
        Ok(Some(cursor.to_owned()))
    }
}

struct Submission {
    receipt: Option<futures::channel::oneshot::Sender<Result<()>>>,
    thread: Uuid,
    turn: Option<String>,
    text: String,
}

impl State {
    pub(crate) fn loaded_thread(&self) -> Option<Uuid> {
        self.status.and(self.selected_thread)
    }

    pub fn finishing(&self, now: Instant) -> bool {
        self.status == Some(TitleState::Busy)
            && self
                .answered_at
                .is_some_and(|at| now.saturating_duration_since(at) >= TURN_END_WARNING)
    }

    fn check_go(&self, text: &str) -> Result<()> {
        for id in go_ids(text) {
            ensure!(
                self.queue_synced,
                "Still checking the Codex queue. Retry Go once it loads."
            );
            ensure!(
                !self.todos.queued.contains(&id),
                "#{id} is already queued in Codex"
            );
        }
        Ok(())
    }

    pub fn ready(&self) -> Result<Uuid> {
        let thread = self
            .loaded_thread()
            .context("Codex has no writable conversation")?;
        ensure!(
            self.status != Some(TitleState::ActionRequired),
            "Codex is waiting for user input"
        );
        Ok(thread)
    }

    fn submission(&self, text: &str, steer: bool) -> Result<Submission> {
        let thread = self.ready()?;
        let turn = if steer {
            Some(
                self.turn_id
                    .clone()
                    .context("Codex has no active turn to steer")?,
            )
        } else {
            None
        };
        Ok(Submission {
            receipt: None,
            thread,
            turn,
            text: text.to_owned(),
        })
    }
}

impl Submission {
    fn check_pending(&self, pending: &HashMap<String, Submission>) -> Result<()> {
        for todo in go_ids(&self.text) {
            ensure!(
                !pending
                    .values()
                    .any(|other| other.thread == self.thread
                        && go_ids(&other.text).any(|id| id == todo)),
                "#{todo} is already being sent to Codex"
            );
        }
        Ok(())
    }

    fn request(&self, state: &State, id: &str) -> Result<Value> {
        state.check_go(&self.text)?;
        ensure!(
            self.thread == state.ready()?,
            "The Codex conversation switched before delivery"
        );
        let mut params = json!({
            "threadId": self.thread,
            "clientUserMessageId": Uuid::new_v4(),
            "input": [{"type": "text", "text": self.text}],
        });
        let method = if let Some(turn) = &self.turn {
            ensure!(
                state.turn_id.as_ref() == Some(turn),
                "The Codex turn changed before delivery"
            );
            params["expectedTurnId"] = json!(turn);
            "turn/steer"
        } else {
            // turn/start on a busy Codex thread implicitly steers the current turn.
            "thread/queue/add"
        };
        Ok(json!({"id":id,"method":method,"params":params}))
    }
}

#[derive(Default)]
struct Tracker {
    state: State,
    pending: Option<Value>,
    resuming: bool,
    previous: Option<State>,
    expected_profile: Option<String>,
    profile: Option<String>,
}

fn parent_thread_id(thread: &Value) -> Option<&str> {
    thread["parentThreadId"]
        .as_str()
        .or_else(|| thread["source"]["subAgent"]["thread_spawn"]["parent_thread_id"].as_str())
}

impl Tracker {
    fn outgoing(&mut self, message: &mut Value) -> Result<bool> {
        let method = message["method"].as_str().unwrap_or_default();
        if !matches!(method, "thread/start" | "thread/resume" | "thread/fork") {
            return Ok(false);
        }
        let is_start = method == "thread/start";
        let params = &message["params"];
        if params["ephemeral"] == true
            || params["threadSource"]
                .as_str()
                .is_some_and(|source| source != "user")
            || (is_start && params["threadSource"] != "user")
        {
            return Ok(false);
        }
        self.pending = Some(message["id"].clone());
        self.resuming = !is_start;
        if self.previous.is_none() {
            self.previous = Some(std::mem::take(&mut self.state));
        }
        self.expected_profile = None;
        if is_start && let Some(profile) = &self.profile {
            let params = message["params"]
                .as_object_mut()
                .context("Missing thread/start parameters")?;
            params.remove("sandbox");
            params.insert("permissions".into(), json!(profile));
            self.expected_profile = Some(profile.clone());
            return Ok(true);
        }
        Ok(false)
    }

    fn track_queue(
        &mut self,
        message: &Value,
        pending: &mut Option<QueueRead>,
    ) -> Result<Option<Message>> {
        let before = self.state.loaded_thread();
        self.incoming(message)?;
        let visible = self.previous.as_ref().unwrap_or(&self.state);
        let Some(thread) = visible.loaded_thread() else {
            return Ok(None);
        };
        let loaded = self.previous.is_none() && before != Some(thread) && !visible.queue_synced;
        let changed = message["method"] == "thread/queue/changed"
            && message["params"]["threadId"]
                .as_str()
                .and_then(|id| id.parse().ok())
                == Some(thread);
        Ok(if loaded || changed {
            QueueRead::refresh(pending, thread)
        } else {
            None
        })
    }

    fn incoming(&mut self, message: &Value) -> Result<()> {
        if message.get("method").is_none()
            && self.pending.is_some()
            && self.pending.as_ref() == message.get("id")
        {
            self.pending = None;
            let previous = self.previous.take().unwrap_or_default();
            if message.get("error").is_some() {
                self.state = previous;
                return Ok(());
            }
            let result = &message["result"];
            if let Some(profile) = self.expected_profile.take() {
                ensure!(
                    result["activePermissionProfile"]["id"] == profile,
                    "Codex did not apply the requested permissions profile"
                );
            }
            let thread = &result["thread"];
            // The TUI also resumes subagents to read their history. Only the
            // reply identifies the parent, which still owns this tab's CLI calls.
            if let Some(parent) = parent_thread_id(thread) {
                if let Ok(parent) = parent.parse::<Uuid>()
                    && previous.selected_thread == Some(parent)
                {
                    self.state = previous;
                }
                return Ok(());
            }
            if thread["ephemeral"] == true || thread["canAcceptDirectInput"] == false {
                return Ok(());
            }
            self.state.selected_thread = thread["id"].as_str().and_then(|id| id.parse().ok());
            self.state.persisted = self.resuming;
            self.state.queue_synced = !self.resuming;
            self.state.model = result["model"].as_str().map(str::to_owned);
            self.state.update_status(&thread["status"]);
            return Ok(());
        }
        // The parent can finish a turn or close while a resume is in flight.
        self.previous
            .as_mut()
            .unwrap_or(&mut self.state)
            .observe_notification(message);
        Ok(())
    }
}

impl State {
    fn observe_notification(&mut self, message: &Value) {
        let params = &message["params"];
        let Some(thread) = self.selected_thread else {
            return;
        };
        if params["threadId"]
            .as_str()
            .and_then(|id| id.parse::<Uuid>().ok())
            != Some(thread)
        {
            return;
        }
        match message["method"].as_str() {
            Some("thread/status/changed") => self.update_status(&params["status"]),
            Some("thread/closed") => *self = State::default(),
            Some("thread/settings/updated") => {
                self.model = params["threadSettings"]["model"]
                    .as_str()
                    .map(str::to_owned);
            }
            Some("turn/started") if self.status.is_some() => {
                let Some(id) = params["turn"]["id"].as_str() else {
                    return;
                };
                if self.turn_id.as_deref() == Some(id) {
                    return;
                }
                if self.status != Some(TitleState::ActionRequired) {
                    self.status = Some(TitleState::Busy);
                }
                self.persisted = true;
                self.turn_id = Some(id.to_owned());
                self.answered_at = None;
                self.todos.working.clear();
                self.source = Some(Arc::new(crate::task_coordinator::Source {
                    turn: id.to_owned(),
                    request: String::new(),
                    response: String::new(),
                }));
            }
            Some("item/completed") if self.turn_id.as_deref() == params["turnId"].as_str() => {
                if let Some(source) = self.source.as_mut()
                    && let Some((role, text)) = message_text(&params["item"])
                {
                    let source = Arc::make_mut(source);
                    if role == "user" {
                        self.answered_at = None;
                        self.todos.working.extend(go_ids(&text));
                        source.request = text;
                    } else {
                        self.answered_at =
                            (params["item"]["phase"] == "final_answer").then(Instant::now);
                        source.response = text;
                    }
                }
            }
            Some("turn/completed")
                if self.turn_id.is_some()
                    && self.turn_id.as_deref() == params["turn"]["id"].as_str() =>
            {
                self.turn_id = None;
                self.answered_at = None;
                self.todos.working.clear();
                self.status = Some(TitleState::Idle);
            }
            _ => {}
        }
    }

    fn update_status(&mut self, status: &Value) {
        self.status = match status["type"].as_str() {
            Some("active")
                if status["activeFlags"].as_array().is_some_and(|flags| {
                    flags
                        .iter()
                        .any(|flag| flag == "waitingOnApproval" || flag == "waitingOnUserInput")
                }) =>
            {
                Some(TitleState::ActionRequired)
            }
            Some("active") => Some(TitleState::Busy),
            Some("idle") => {
                self.answered_at = None;
                self.todos.working.clear();
                Some(TitleState::Idle)
            }
            // A revert unloads and reloads the same thread without a new resume.
            // Keep matching its notifications, but do not allow delivery until it reloads.
            Some("notLoaded" | "systemError") => {
                self.turn_id = None;
                self.answered_at = None;
                self.todos = TodoActivity::default();
                self.queue_synced = false;
                self.source = None;
                None
            }
            _ => {
                *self = State::default();
                None
            }
        };
    }
}

async fn relay(
    listener: UnixListener,
    mut upstream: Socket,
    profile: Option<String>,
    state: &Mutex<State>,
    events: &Sender<Event>,
    mailbox: Receiver<Submission>,
) -> Result<()> {
    let (stream, _) = listener.accept().await?;
    let mut tui = accept_async(stream).await?;
    let mut tracker = Tracker {
        profile,
        ..Tracker::default()
    };
    let mut pending: HashMap<String, Submission> = HashMap::default();
    let mut queue_read = None;
    let mut profile_checks: HashMap<String, Value> = HashMap::default();
    loop {
        futures::select_biased! {
            frame = tui.next().fuse() => {
                let Some(mut frame) = frame.transpose()? else { break };
                if frame.is_close() { break }
                if let Message::Text(text) = &frame {
                    let mut message: Value = serde_json::from_str(text)?;
                    let check_profile = tracker.outgoing(&mut message)?;
                    publish(state, &tracker.state, events)?;
                    if check_profile {
                        let id = format!("agentium-{}", Uuid::new_v4());
                        let check = json!({"id":id, "method":"permissionProfile/list","params":{"cwd":message["params"]["cwd"]}});
                        profile_checks.insert(id, message);
                        frame = Message::text(check.to_string());
                    }
                }
                upstream.send(frame).await?;
            }
            frame = upstream.next().fuse() => {
                let Some(frame) = frame.transpose()? else { break };
                if frame.is_close() { break }
                if let Message::Text(text) = &frame {
                    let message: Value = serde_json::from_str(text)?;
                    if message.get("method").is_none() && let Some(id) = message["id"].as_str()
                        && let Some(start) = profile_checks.remove(id)
                    {
                        let profile = &start["params"]["permissions"];
                        if message["result"]["data"].as_array().is_some_and(|entries|entries.iter().any(|entry|entry["id"] == *profile && entry["allowed"] == true)) {
                            upstream.send(Message::text(start.to_string())).await?;
                        } else {
                            let error = json!({"id":start["id"],"error":{"code":-32600,"message":format!("Cannot apply Codex permission profile {profile}. Verify agentium.codex_permission_profile and Codex permissions.")}});
                            tracker.incoming(&error)?;
                            publish(state,&tracker.state,events)?;
                            tui.send(Message::text(error.to_string())).await?;
                        }
                        continue;
                    }
                    if message.get("method").is_none()
                        && let Some(id) = message["id"].as_str()
                        && let Some(request) = pending.remove(id)
                    {
                        let result = rpc_result(&message).map(|_| ());
                        let visible = tracker.previous.as_mut().unwrap_or(&mut tracker.state);
                        if result.is_ok() && visible.loaded_thread() == Some(request.thread)
                            && go_ids(&request.text).next().is_some()
                        {
                            visible.todos.queued.extend(go_ids(&request.text));
                            if let Some(frame) = QueueRead::refresh(&mut queue_read, request.thread) {
                                upstream.send(frame).await?;
                            }
                            publish(state, &tracker.state, events)?;
                        }
                        acknowledge(request.receipt, result, events)?;
                        continue;
                    }
                    if message.get("method").is_none()
                        && queue_read.as_ref().is_some_and(|read| Some(read.id.as_str()) == message["id"].as_str())
                        && let Some(read) = queue_read.take()
                    {
                        let visible = tracker.previous.as_mut().unwrap_or(&mut tracker.state);
                        match read.receive(&message, visible, &mut queue_read) {
                            Ok(Some(frame)) => upstream.send(frame).await?,
                            Ok(None) => publish(state, &tracker.state, events)?,
                            Err(error) => events.try_send(Event::Error(format!("Could not check the Codex queue: {error:#}")))?,
                        }
                        continue;
                    }
                    if message["method"] == "account/rateLimits/updated" && let Some(limits) = Limits::parse(&message["params"]) {
                        events.try_send(Event::Limits(limits))?;
                    }
                    if let Some(frame) = tracker.track_queue(&message, &mut queue_read)? {
                        upstream.send(frame).await?;
                    }
                    publish(state, &tracker.state, events)?;
                }
                tui.send(frame).await?;
            }
            request = mailbox.recv().fuse() => {
                let Ok(request) = request else { break };
                let id = format!("agentium-{}", Uuid::new_v4());
                let message = request.check_pending(&pending)
                    .and_then(|()| request.request(&tracker.state, &id));
                match message {
                    Ok(message) => {
                        pending.insert(id, request);
                        upstream.send(Message::text(message.to_string())).await?;
                    }
                    Err(error) => acknowledge(request.receipt, Err(error), events)?,
                }
            }
        }
    }
    if !pending.is_empty() {
        bail!("Delivery of a Codex message could not be confirmed");
    }
    Ok(())
}

fn publish(state: &Mutex<State>, next: &State, events: &Sender<Event>) -> Result<()> {
    let mut current = state.lock();
    if *current != *next {
        *current = next.clone();
        events.try_send(Event::State(next.clone()))?;
    }
    Ok(())
}

fn acknowledge(
    receipt: Option<futures::channel::oneshot::Sender<Result<()>>>,
    result: Result<()>,
    events: &Sender<Event>,
) -> Result<()> {
    if let Some(receipt) = receipt {
        if let Err(result) = receipt.send(result) {
            result.log_err();
        }
    } else if let Err(error) = result {
        events.try_send(Event::Error(error.to_string()))?;
    }
    Ok(())
}

// The history CLI also runs this transport outside GPUI, before there is an App.
#[allow(clippy::disallowed_methods)]
fn io_timer(duration: Duration) -> smol::Timer {
    smol::Timer::after(duration)
}

async fn with_timeout<T>(operation: impl Future<Output = Result<T>>) -> Result<T> {
    smol::future::or(operation, async {
        io_timer(Duration::from_secs(30)).await;
        bail!("Timed out waiting for Codex. Check the conversation before retrying")
    })
    .await
}

fn rpc_result(message: &Value) -> Result<&Value> {
    if let Some(error) = message.get("error") {
        bail!(
            "Codex: {}",
            error["message"].as_str().unwrap_or("Request failed")
        );
    }
    message.get("result").context("Missing Codex response")
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct WindowLimit {
    pub remaining: f32,
    pub resets_at: i64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Limits {
    pub session: Option<WindowLimit>,
    pub week: Option<WindowLimit>,
}

impl Limits {
    fn parse(response: &Value) -> Option<Self> {
        let snapshot = response["rateLimitsByLimitId"]
            .get("codex")
            .unwrap_or(&response["rateLimits"]);
        if snapshot["limitId"].as_str().is_some_and(|id| id != "codex") {
            return None;
        }
        let mut limits = Self::default();
        for window in [&snapshot["primary"], &snapshot["secondary"]] {
            let Some(used) = window["usedPercent"].as_f64() else {
                continue;
            };
            let value = Some(WindowLimit {
                remaining: (100.0 - used).clamp(0.0, 100.0) as f32,
                resets_at: window["resetsAt"].as_i64().unwrap_or_default(),
            });
            match window["windowDurationMins"].as_i64() {
                Some(300) => limits.session = value,
                Some(10080) => limits.week = value,
                _ => {}
            }
        }
        (limits.session.is_some() || limits.week.is_some()).then_some(limits)
    }

    pub async fn read(environment: HashMap<String, String>) -> Result<Option<Self>> {
        let mut client = Client::connect(util::paths::home_dir(), environment).await?;
        let result = client.call("account/rateLimits/read", json!({})).await?;
        Ok(Self::parse(&result))
    }
}

pub struct Client {
    launch: Launch,
    sequence: u64,
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Session {
    pub id: Uuid,
    pub cwd: std::path::PathBuf,
    pub name: Option<String>,
    pub preview: String,
    pub updated_at: i64,
}

impl Client {
    pub async fn connect(directory: &Path, environment: HashMap<String, String>) -> Result<Self> {
        let launch = Launch::start(directory, environment).await?;
        let mut client = Self {
            launch,
            sequence: 0,
        };
        client
            .call(
                "initialize",
                json!({
                    "clientInfo":{"name":"agentium","version":env!("CARGO_PKG_VERSION")},
                    "capabilities":{"experimentalApi":true}
                }),
            )
            .await?;
        client
            .launch
            .upstream
            .send(Message::text(json!({"method":"initialized"}).to_string()))
            .await?;
        Ok(client)
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.sequence += 1;
        let id = self.sequence;
        let socket = &mut self.launch.upstream;
        with_timeout(async {
            socket
                .send(Message::text(
                    json!({"id":id,"method":method,"params":params}).to_string(),
                ))
                .await?;
            while let Some(frame) = socket.next().await {
                let frame = frame?;
                if frame.is_close() {
                    break;
                }
                if let Message::Text(text) = frame {
                    let mut response: Value = serde_json::from_str(&text)?;
                    if response.get("method").is_none() && response["id"] == id {
                        rpc_result(&response)?;
                        return Ok(response["result"].take());
                    }
                }
            }
            bail!("Codex disconnected during {method}")
        })
        .await
    }

    async fn pages(
        &mut self,
        method: &str,
        mut params: Value,
        mut visit: impl FnMut(&Value) -> Result<()>,
    ) -> Result<()> {
        let mut cursors = std::collections::HashSet::new();
        loop {
            let page = self.call(method, params.clone()).await?;
            for entry in page["data"].as_array().context("Missing Codex history")? {
                visit(entry)?;
            }
            let Some(cursor) = page["nextCursor"].as_str() else {
                return Ok(());
            };
            ensure!(
                cursors.insert(cursor.to_string()),
                "Repeated Codex history cursor"
            );
            params["cursor"] = json!(cursor);
        }
    }

    pub async fn sessions(&mut self) -> Result<Vec<Session>> {
        let mut sessions = Vec::new();
        self.pages(
            "thread/list",
            json!({"modelProviders":[],"limit":100}),
            |entry| {
                if parent_thread_id(entry).is_none() && entry["ephemeral"] != true {
                    sessions.push(serde_json::from_value(entry.clone())?);
                }
                Ok(())
            },
        )
        .await?;
        Ok(sessions)
    }

    pub async fn messages(&mut self, thread_id: Uuid) -> Result<Vec<HistoryMessage>> {
        let mut messages = Vec::new();
        let mut index = 0;
        self.pages(
            "thread/turns/list",
            json!({"threadId":thread_id,"sortDirection":"asc","itemsView":"full","limit":20}),
            |turn| {
                index += 1;
                for item in turn["items"].as_array().into_iter().flatten() {
                    if let Some((role, text)) = message_text(item) {
                        messages.push(HistoryMessage {
                            turn: index,
                            role,
                            timestamp: turn["startedAt"].as_i64(),
                            text,
                        });
                    }
                }
                Ok(())
            },
        )
        .await?;
        Ok(messages)
    }
}

pub struct HistoryMessage {
    pub turn: usize,
    pub role: &'static str,
    pub timestamp: Option<i64>,
    pub text: String,
}

pub(crate) fn message_text(item: &Value) -> Option<(&'static str, String)> {
    match item["type"].as_str()? {
        "userMessage" => Some((
            "user",
            item["content"]
                .as_array()?
                .iter()
                .filter(|part| part["type"] == "text")
                .filter_map(|part| part["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n"),
        )),
        "agentMessage" => Some(("assistant", item["text"].as_str()?.to_owned())),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(tracker: &mut Tracker, method: &str, thread: Uuid) -> Result<()> {
        tracker.outgoing(&mut json!({"method":method,"id":7,"params":{"threadSource":"user"}}))?;
        tracker.incoming(&json!({"id":7,"result":{"thread":{"id":thread,"status":{"type":"idle"}},"model":"test"}}))
    }

    #[test]
    fn new_resume_and_fork_follow_only_the_visible_thread() -> Result<()> {
        let mut tracker = Tracker::default();
        let first = Uuid::new_v4();
        open(&mut tracker, "thread/start", first)?;
        assert!(!tracker.state.persisted);
        let queued = tracker.state.submission("hello", false)?;
        tracker.outgoing(&mut json!({"method":"thread/start","id":12,"params":{"threadSource":"thread_title","ephemeral":true}}))?;
        tracker.incoming(&json!({"id":12,"result":{"thread":{"id":Uuid::new_v4()}}}))?;
        assert_eq!(tracker.state.ready()?, first);
        tracker.outgoing(&mut json!({"method":"thread/resume","id":13,"params":{}}))?;
        assert!(tracker.state.ready().is_err());
        tracker.incoming(&json!({"id":13,"error":{"message":"missing"}}))?;
        assert_eq!(tracker.state.ready()?, first);
        let next = Uuid::new_v4();
        open(&mut tracker, "thread/resume", next)?;
        assert!(tracker.state.persisted);
        assert!(queued.request(&tracker.state, "test").is_err());
        open(&mut tracker, "thread/fork", first)?;
        tracker.incoming(&json!({"method":"thread/closed","params":{"threadId":next}}))?;
        assert_eq!(tracker.state.ready()?, first);
        Ok(())
    }

    fn resume_child(tracker: &mut Tracker, child: Uuid) -> Result<()> {
        tracker.outgoing(&mut json!({
            "method":"thread/resume","id":17,"params":{"threadId":child}
        }))?;
        assert!(tracker.state.ready().is_err());
        Ok(())
    }

    fn child_response(parent: Uuid, child: Uuid) -> Value {
        json!({"id":17,"result":{"thread":{
            "id":child,"parentThreadId":parent,"canAcceptDirectInput":false,
            "status":{"type":"idle"}
        }}})
    }

    #[test]
    fn resuming_a_subagent_keeps_the_restored_parent_conversation() -> Result<()> {
        let mut tracker = Tracker::default();
        let parent = Uuid::new_v4();
        let child = Uuid::new_v4();
        open(&mut tracker, "thread/resume", parent)?;
        tracker.incoming(&json!({
            "method":"turn/started",
            "params":{"threadId":parent,"turn":{"id":"active"}}
        }))?;
        let before = tracker.state.clone();
        resume_child(&mut tracker, child)?;
        tracker.incoming(&child_response(parent, child))?;
        assert_eq!(tracker.state.loaded_thread(), Some(parent));
        assert_eq!(tracker.state, before);

        resume_child(&mut tracker, child)?;
        tracker.incoming(&json!({
            "id": 17,
            "result": {"thread": {
                "id": child,
                "parentThreadId": null,
                "source": {"subAgent": {"thread_spawn": {"parent_thread_id": parent}}},
                "canAcceptDirectInput": true,
                "status": {"type": "idle"}
            }}
        }))?;
        assert_eq!(tracker.state.loaded_thread(), Some(parent));
        assert_eq!(tracker.state.status, Some(TitleState::Busy));

        resume_child(&mut tracker, child)?;
        tracker.incoming(&json!({
            "method":"turn/completed",
            "params":{"threadId":parent,"turn":{"id":"active"}}
        }))?;
        tracker.incoming(&child_response(parent, child))?;
        assert_eq!(tracker.state.ready()?, parent);
        assert!(tracker.state.turn_id.is_none());
        Ok(())
    }

    #[test]
    fn resuming_a_subagent_cannot_reopen_a_closed_or_unrelated_parent() -> Result<()> {
        let mut tracker = Tracker::default();
        let parent = Uuid::new_v4();
        let child = Uuid::new_v4();
        open(&mut tracker, "thread/resume", parent)?;
        resume_child(&mut tracker, child)?;
        tracker.incoming(&json!({"method":"thread/closed","params":{"threadId":parent}}))?;
        tracker.incoming(&child_response(parent, child))?;
        assert!(tracker.state.loaded_thread().is_none());

        open(&mut tracker, "thread/resume", Uuid::new_v4())?;
        resume_child(&mut tracker, child)?;
        tracker.incoming(&child_response(parent, child))?;
        assert!(tracker.state.loaded_thread().is_none());
        Ok(())
    }

    #[test]
    fn permissions_only_modify_new_user_threads() -> Result<()> {
        let mut tracker = Tracker {
            profile: Some("local".to_owned()),
            ..Tracker::default()
        };
        for (method, source) in [
            ("thread/resume", "user"),
            ("thread/fork", "user"),
            ("thread/start", "thread_title"),
        ] {
            let mut message = json!({"id":1,"method":method,"params":{"threadSource":source,"sandbox":"read-only"}});
            let original = message.clone();
            assert!(!tracker.outgoing(&mut message)?);
            assert_eq!(message, original);
        }
        let mut message = json!({"id":2,"method":"thread/start","params":{"threadSource":"user","sandbox":"workspace-write"}});
        assert!(tracker.outgoing(&mut message)?);
        assert!(message["params"].get("sandbox").is_none());
        assert_eq!(message["params"]["permissions"], "local");
        assert!(
            tracker
                .incoming(&json!({"id":2,"result":{"activePermissionProfile":{"id":"other"}}}))
                .is_err()
        );
        assert!(tracker.state.ready().is_err());
        Ok(())
    }

    #[test]
    fn running_indicator_returns_after_reverting_a_turn() -> Result<()> {
        let mut tracker = Tracker::default();
        let thread = Uuid::new_v4();
        open(&mut tracker, "thread/resume", thread)?;
        tracker.outgoing(&mut json!({
            "method": "thread/revert", "id": 8,
            "params": {"threadId": thread, "beforeTurnId": "previous"}
        }))?;
        for status in ["notLoaded", "idle"] {
            tracker.incoming(&json!({
                "method": "thread/status/changed",
                "params": {"threadId": thread, "status": {"type": status}}
            }))?;
        }
        tracker.incoming(&json!({
            "id": 8,
            "result": {"thread": {"id": thread, "status": {"type": "idle"}}}
        }))?;
        tracker.incoming(&json!({
            "method": "thread/reverted", "params": {"threadId": thread}
        }))?;
        tracker.incoming(&json!({
            "method": "thread/status/changed",
            "params": {"threadId": thread, "status": {"type": "active", "activeFlags": []}}
        }))?;
        tracker.incoming(&json!({
            "method": "turn/started", "params": {"threadId": thread, "turn": {"id": "next"}}
        }))?;
        assert_eq!(tracker.state.status, Some(TitleState::Busy));
        assert_eq!(tracker.state.ready()?, thread);
        Ok(())
    }

    #[test]
    fn an_unloaded_thread_cannot_receive_input_or_follow_another_thread() -> Result<()> {
        let mut tracker = Tracker::default();
        let thread = Uuid::new_v4();
        open(&mut tracker, "thread/resume", thread)?;
        let queued = tracker.state.submission("hello", false)?;
        let status = |thread: Uuid, kind: &str| {
            json!({
                "method": "thread/status/changed",
                "params": {"threadId": thread, "status": {"type": kind}}
            })
        };
        tracker.incoming(&status(thread, "notLoaded"))?;
        tracker.incoming(&status(Uuid::new_v4(), "active"))?;
        assert_eq!(tracker.state.status, None);
        assert!(tracker.state.ready().is_err());
        assert!(tracker.state.loaded_thread().is_none());
        assert!(queued.request(&tracker.state, "3").is_err());

        tracker.incoming(&json!({"method":"thread/closed","params":{"threadId":thread}}))?;
        tracker.incoming(&status(thread, "active"))?;
        assert_eq!(tracker.state.status, None);
        assert!(tracker.state.ready().is_err());
        Ok(())
    }

    #[test]
    fn turn_events_drive_the_indicator_without_repeated_status_notifications() -> Result<()> {
        let mut tracker = Tracker::default();
        let thread = Uuid::new_v4();
        open(&mut tracker, "thread/resume", thread)?;
        let event = |method: &str, turn: &str| json!({"method":method, "params":{"threadId":thread, "turn":{"id":turn}}});
        tracker.incoming(&event("turn/started", "current"))?;
        tracker.incoming(&event("turn/completed", "other"))?;
        assert_eq!(tracker.state.status, Some(TitleState::Busy));
        tracker.incoming(&json!({
            "method": "thread/status/changed",
            "params": {"threadId": thread, "status": {
                "type": "active", "activeFlags": ["waitingOnApproval"]
            }}
        }))?;
        tracker.incoming(&event("turn/started", "current"))?;
        assert_eq!(tracker.state.status, Some(TitleState::ActionRequired));
        tracker.incoming(&event("turn/completed", "current"))?;
        assert_eq!(tracker.state.status, Some(TitleState::Idle));
        Ok(())
    }

    #[test]
    fn a_go_is_protected_before_acknowledgement_and_on_same_thread_resume() -> Result<()> {
        let thread = Uuid::new_v4();
        let mut tracker = Tracker::default();
        open(&mut tracker, "thread/start", thread)?;
        let first = "[from: Task Overview]\nTo do\nGo: #1 One";
        let send = tracker.state.submission(first, false)?;
        let pending = HashMap::from_iter([("id".into(), send)]);
        let duplicate = tracker.state.submission(first, false)?;
        assert!(duplicate.check_pending(&pending).is_err());
        tracker
            .state
            .submission("[from: Task Overview]\nTo do\nGo: #10 Ten", false)?
            .check_pending(&pending)?;
        tracker.outgoing(
            &mut json!({"method":"thread/resume","id":13,"params":{"threadId":thread}}),
        )?;
        let mut queue = None;
        let resumed = json!({"id":13,"result":{"thread":{"id":thread,"status":{"type":"idle"}}}});
        assert!(tracker.track_queue(&resumed, &mut queue)?.is_some());
        assert!(duplicate.request(&tracker.state, "id2").is_err());
        let other = json!({"method":"thread/queue/changed","params":{"threadId":Uuid::new_v4()}});
        tracker.track_queue(&other, &mut queue)?;
        assert!(!queue.as_ref().context("restore")?.refresh);
        Ok(())
    }

    #[test]
    fn restore_checks_all_queue_pages_and_discards_an_outdated_read() -> Result<()> {
        let thread = Uuid::new_v4();
        let mut tracker = Tracker::default();
        open(&mut tracker, "thread/resume", thread)?;
        let first = "[from: Task Overview]\nTo do\nGo: #1 First";
        let second = "[from: Task Overview]\nTo do\nGo: #2 Second";
        let state = &mut tracker.state;
        assert!(state.check_go(first).is_err());
        state.check_go("[from: Task Overview]\nAnswer: yes")?;
        let page = |body: &str, cursor: Option<&str>| {
            json!({"result":{
                "data":[{"input":[{"type":"text","text":body}]}],
                "nextCursor":cursor
            }})
        };
        let mut pending = None;
        QueueRead::refresh(&mut pending, thread).context("initial read")?;
        let read = pending.take().context("first page")?;
        read.receive(&page(first, Some("next")), state, &mut pending)?;
        assert!(!state.queue_synced);
        let read = pending.take().context("second page")?;
        read.receive(&page(second, None), state, &mut pending)?;
        assert!(state.check_go(first).is_err());
        assert!(state.check_go(second).is_err());
        assert_eq!(state.todos.queued, [1, 2].into());

        QueueRead::refresh(&mut pending, thread).context("new read")?;
        assert!(QueueRead::refresh(&mut pending, thread).is_none());
        let read = pending.take().context("stale read")?;
        read.receive(&page(first, None), state, &mut pending)?;
        assert_eq!(state.todos.queued, [1, 2].into());
        let read = pending.take().context("retry after change")?;
        read.receive(&page(second, None), state, &mut pending)?;
        assert_eq!(state.todos.queued, [2].into());
        state.check_go(first)?;
        assert!(pending.is_none());
        Ok(())
    }

    #[test]
    fn queued_go_waits_for_its_own_input_even_after_an_interrupt() -> Result<()> {
        let mut tracker = Tracker::default();
        let thread = Uuid::new_v4();
        open(&mut tracker, "thread/start", thread)?;
        let state = &mut tracker.state;
        let go = "[from: Task Overview]\nTo do\nGo: #2496 First\n  :: #17\n  Go: #90 note\n\nGo: #1718 Second";
        let event = |method: &str, turn: &str| {
            json!({
                "method":method, "params":{"threadId":thread,"turn":{"id":turn}}
            })
        };
        state.observe_notification(&event("turn/started", "previous"));
        state.observe_notification(&json!({"method":"item/completed","params":{
            "threadId":thread,"turnId":"previous",
            "item":{"type":"agentMessage","text":"Done","phase":"final_answer"}
        }}));
        let answered = state.answered_at.context("missing answer timestamp")?;
        assert!(!state.finishing(answered));
        assert!(state.finishing(answered + TURN_END_WARNING));
        let mut queue = QueueRead::new(thread);
        assert!(
            queue
                .page(&json!({"data":[
                    {"input":[{"type":"text","text":go}]}
                ]}))?
                .is_none()
        );
        state.todos.queued = queue.todos;
        assert!(state.check_go(go).is_err());
        assert!(state.todos.working.is_empty());
        assert_eq!(state.todos.queued, [1718, 2496].into());
        state.observe_notification(&event("turn/completed", "previous"));
        assert!(!state.finishing(answered + TURN_END_WARNING));
        state.observe_notification(&event("turn/started", "manual"));
        let user = |turn: &str, text: &str| {
            json!({"method":"item/completed","params":{
                "threadId":thread,"turnId":turn,
                "item":{"type":"userMessage","content":[{"type":"text","text":text}]}
            }})
        };
        state.observe_notification(&user("manual", "#2496 and #1718"));
        assert!(state.todos.working.is_empty());
        assert!(state.check_go(go).is_err());
        state.observe_notification(&event("turn/completed", "manual"));
        state.observe_notification(&event("turn/started", "next"));
        state.observe_notification(&user("previous", go));
        assert!(state.todos.working.is_empty());
        state.observe_notification(&user("next", go));
        assert_eq!(state.todos.working, [1718, 2496].into());
        state.observe_notification(&event("turn/completed", "next"));
        assert!(state.todos.working.is_empty());
        Ok(())
    }

    #[test]
    fn queued_input_never_steers_or_answers_an_approval() -> Result<()> {
        let mut tracker = Tracker::default();
        let thread = Uuid::new_v4();
        open(&mut tracker, "thread/start", thread)?;
        assert!(tracker.state.submission("hello", true).is_err());
        tracker.incoming(
            &json!({"method":"turn/started","params":{"threadId":thread,"turn":{"id":"first"}}}),
        )?;
        let queued = tracker.state.submission("hello", false)?;
        assert_eq!(
            queued.request(&tracker.state, "1")?["method"],
            "thread/queue/add"
        );
        let steer = tracker.state.submission("hello", true)?;
        let request = steer.request(&tracker.state, "2")?;
        assert_eq!(request["method"], "turn/steer");
        assert_eq!(request["params"]["expectedTurnId"], "first");
        for flag in ["waitingOnApproval", "waitingOnUserInput"] {
            tracker.incoming(&json!({"method":"thread/status/changed","params":{"threadId":thread,"status":{"type":"active","activeFlags":[flag]}}}))?;
            assert!(queued.request(&tracker.state, "1").is_err());
            assert!(tracker.state.submission("hi", true).is_err());
        }
        tracker.incoming(&json!({"method":"thread/status/changed","params":{"threadId":thread,"status":{"type":"idle"}}}))?;
        tracker.incoming(
            &json!({"method":"turn/completed","params":{"threadId":thread,"turn":{"id":"first"}}}),
        )?;
        assert!(steer.request(&tracker.state, "3").is_err());
        assert!(tracker.state.persisted);
        Ok(())
    }

    #[test]
    fn remaining_limits_follow_the_duration_and_account() -> Result<()> {
        let limits = Limits::parse(&json!({"rateLimitsByLimitId":{"codex":{
            "primary":{"windowDurationMins":10080,"usedPercent":61,"resetsAt":12345},
            "secondary":{"windowDurationMins":300,"usedPercent":23}
        }}}))
        .context("expected account limits")?;
        assert_eq!(limits.session.map(|window| window.remaining), Some(77.0));
        assert_eq!(
            limits.week,
            Some(WindowLimit {
                remaining: 39.0,
                resets_at: 12345
            })
        );
        for limit in [
            json!({"primary":{"windowDurationMins":300}}),
            json!({"primary":{"windowDurationMins":60,"usedPercent":12}}),
            json!({"limitId":"review","primary":{"windowDurationMins":300,"usedPercent":50}}),
        ] {
            assert!(Limits::parse(&json!({"rateLimits":limit})).is_none());
        }
        Ok(())
    }

    #[test]
    fn history_only_includes_conversation_text() {
        assert_eq!(
            message_text(
                &json!({"type":"userMessage","content":[{"type":"text","text":"質問"},{"type":"image","url":"hidden"}]})
            ),
            Some(("user", "質問".into()))
        );
        assert_eq!(
            message_text(&json!({"type":"agentMessage","text":"answer"})),
            Some(("assistant", "answer".into()))
        );
        for kind in ["commandExecution", "reasoning", "toolCall"] {
            assert!(message_text(&json!({"type":kind,"text":"hidden"})).is_none());
        }
    }
}
