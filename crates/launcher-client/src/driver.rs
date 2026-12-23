//! Provider-neutral handle implemented by the desktop RPC adapter.

use std::path::PathBuf;
use std::sync::Arc;

use crossbeam_channel::{Receiver, SendError, Sender, unbounded};
use launcher_protocol::model::{
    BackgroundWorkKey, DriverEvent, GoalOperation, ProviderResumeCursor, RuntimeMode,
    UserInputAnswer,
};
use uuid::Uuid;

#[derive(Clone)]
pub struct DriverEventSender {
    events: Sender<DriverEvent>,
    wake: smol::channel::Sender<()>,
}

impl DriverEventSender {
    pub fn send(&self, event: DriverEvent) -> Result<(), SendError<DriverEvent>> {
        self.events.send(event)?;
        let _ = self.wake.try_send(());
        Ok(())
    }
}

pub fn event_channel(
    wake: smol::channel::Sender<()>,
) -> (DriverEventSender, Receiver<DriverEvent>) {
    let (events, receiver) = unbounded();
    (DriverEventSender { events, wake }, receiver)
}

#[derive(Clone)]
pub struct DriverHandle {
    inner: Arc<dyn DriverControl>,
}

/// The outer result of prompt and steer covers local enqueue only. Once queued, a lost
/// reply cannot establish whether the daemon received the submission.
pub type ControlReply = std::pin::Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>>;
pub type SteerReply = ControlReply;

impl DriverHandle {
    pub fn from_control(control: Arc<dyn DriverControl>) -> Self {
        Self { inner: control }
    }

    /// Send a prompt along with the ids this client gave the turn it opened
    /// and that turn's user message, so the daemon can publish the same
    /// identity to every other client attached to the runtime.
    pub fn prompt(
        &self,
        prompt: String,
        turn_id: Option<Uuid>,
        message_id: Option<Uuid>,
        context: launcher_protocol::TurnContext,
    ) -> anyhow::Result<ControlReply> {
        self.inner.prompt(prompt, turn_id, message_id, context)
    }

    pub fn daemon_runtime(&self) -> bool {
        self.inner.daemon_runtime()
    }

    pub fn stop_computer_use(&self, turn_id: Uuid) {
        self.inner.stop_computer_use(turn_id);
    }

    pub fn cancel_turn(&self, turn_id: Uuid) {
        self.inner.cancel_turn(turn_id);
    }

    pub fn authoritative_stream(&self) -> bool {
        self.inner.authoritative_stream()
    }

    pub fn supports_steer(&self) -> bool {
        self.inner.supports_steer()
    }

    pub fn steer(
        &self,
        turn_id: Option<Uuid>,
        submission: launcher_protocol::model::QueuedMessage,
        options: SessionOptions,
    ) -> anyhow::Result<SteerReply> {
        self.inner.steer(turn_id, submission, options)
    }

    pub fn cancel(&self) {
        self.inner.cancel();
    }

    pub fn cancel_computer_use(&self) {
        self.inner.cancel_computer_use();
    }

    pub fn refresh_background_work(&self) {
        self.inner.refresh_background_work();
    }

    pub fn stop_background_work(&self, key: BackgroundWorkKey, control_id: String) {
        self.inner.stop_background_work(key, control_id);
    }

    pub fn respond(&self, request_id: String, option_id: String) {
        self.inner.respond(request_id, option_id);
    }

    pub fn respond_user_input(&self, request_id: String, answers: Vec<UserInputAnswer>) {
        self.inner.respond_user_input(request_id, answers);
    }

    /// Read or mutate the provider-persisted thread goal. Outcomes arrive
    /// asynchronously as `DriverEvent::GoalUpdated` or `DriverEvent::Error`.
    pub fn goal(&self, operation: GoalOperation) {
        self.inner.goal(operation);
    }

    pub fn rename(&self, title: String) {
        self.inner.rename(title);
    }

    pub fn apply_options(&self, options: SessionOptions) -> bool {
        self.inner.apply_options(options)
    }

    pub fn fork(&self, turns_to_remove: usize) -> anyhow::Result<ProviderResumeCursor> {
        self.inner.fork(turns_to_remove)
    }

    pub fn close(&self) {
        self.inner.close();
    }
}

pub trait DriverControl: Send + Sync {
    fn prompt(
        &self,
        prompt: String,
        turn_id: Option<Uuid>,
        message_id: Option<Uuid>,
        context: launcher_protocol::TurnContext,
    ) -> anyhow::Result<ControlReply>;
    fn daemon_runtime(&self) -> bool {
        false
    }
    fn stop_computer_use(&self, turn_id: Uuid) {
        self.cancel_turn(turn_id);
    }
    fn cancel_turn(&self, _turn_id: Uuid) {
        self.cancel();
    }
    fn authoritative_stream(&self) -> bool {
        false
    }
    fn supports_steer(&self) -> bool {
        false
    }
    fn steer(
        &self,
        _turn_id: Option<Uuid>,
        _submission: launcher_protocol::model::QueuedMessage,
        _options: SessionOptions,
    ) -> anyhow::Result<SteerReply> {
        anyhow::bail!("steering is unsupported")
    }
    fn cancel(&self);
    fn cancel_computer_use(&self) {}
    fn refresh_background_work(&self) {}
    fn stop_background_work(&self, _key: BackgroundWorkKey, _control_id: String) {}
    fn respond(&self, request_id: String, option_id: String);
    fn respond_user_input(&self, _request_id: String, _answers: Vec<UserInputAnswer>) {}
    fn goal(&self, _operation: GoalOperation) {}
    fn rename(&self, _title: String) {}
    fn apply_options(&self, _options: SessionOptions) -> bool {
        false
    }
    fn fork(&self, _turns_to_remove: usize) -> anyhow::Result<ProviderResumeCursor> {
        anyhow::bail!("conversation forking is not supported by this provider transport")
    }
    fn close(&self) {}
}

#[derive(Clone, PartialEq)]
pub struct DriverStartOptions {
    pub binary: PathBuf,
    pub cwd: PathBuf,
    pub mode: RuntimeMode,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub service_tier: Option<String>,
    pub context_window: Option<String>,
    pub agent_preset: Option<String>,
    pub computer_use_enabled: bool,
    pub provider_cursor: Option<ProviderResumeCursor>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionOptions {
    pub mode: RuntimeMode,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub service_tier: Option<String>,
    pub context_window: Option<String>,
}

impl From<SessionOptions> for launcher_protocol::WireSessionOptions {
    fn from(options: SessionOptions) -> Self {
        Self {
            mode: launcher_protocol::encode_enum(options.mode).expect("serializable runtime mode"),
            model: options.model,
            reasoning_effort: options.reasoning_effort,
            service_tier: options.service_tier,
            context_window: options.context_window,
        }
    }
}
