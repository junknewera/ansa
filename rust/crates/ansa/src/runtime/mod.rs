//! Synthetic owned runtime; production entry point remains C++ until cutover.
mod dispatch;
mod outbox;
mod owner;
mod shutdown;
mod work;
pub use crate::auth::Cancel;
pub use crate::frontend::protocol_v1::*;
pub use crate::session::journal_v1::DirectoryIdentity;
pub use crate::session::state::ForkSeed;
use crate::{
    context::legacy_compact::CompactedContext,
    provider::{request::Request, responses::AdmittedResponse},
    session::journal_v1::Observer,
    tools::registry::Snapshot as ToolSnapshot,
};
use std::{path::PathBuf, sync::Arc};
pub type Result<T> = std::result::Result<T, &'static str>;
pub type PreviewSink = Arc<dyn Fn(&str) -> Result<()> + Send + Sync>;
pub type Generate =
    Arc<dyn Fn(&Request, &Cancel, PreviewSink) -> Result<AdmittedResponse> + Send + Sync>;
pub type Compact = Arc<dyn Fn(&Request, usize, &Cancel) -> Result<CompactedContext> + Send + Sync>;
pub type CheckDispatch = Arc<dyn Fn(u64, &Cancel) -> Result<()> + Send + Sync>;
pub type CheckRequest = Arc<dyn Fn(&Request, u64, &Cancel) -> Result<()> + Send + Sync>;
pub type SelectGeneration = Arc<dyn Fn(&GenerationSelection, &Cancel) -> Result<()> + Send + Sync>;
pub type ToolGuard = Arc<dyn Fn(&Cancel) -> Result<Lease> + Send + Sync>;
pub type PlanGuard = Arc<dyn Fn() -> Result<Box<dyn Send>> + Send + Sync>;
pub type ModelWindow = Arc<dyn Fn(&Request) -> Option<usize> + Send + Sync>;
/// Ownership is retained and dropped on the auth worker, never on the reactor.
pub struct Lease {
    pub ownership: Box<dyn Send>,
    pub stop: Cancel,
}
impl Default for Lease {
    fn default() -> Self {
        Self {
            ownership: Box::new(()),
            stop: Cancel::default(),
        }
    }
}
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub commands: usize,
    pub events: usize,
    pub submit_ids: usize,
    /// Per-segment budgets. Zero leaves the corresponding count unlimited.
    pub tool_rounds: usize,
    pub tool_calls: usize,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            commands: 16,
            events: 64,
            submit_ids: 4096,
            tool_rounds: 0,
            tool_calls: 0,
        }
    }
}
pub(crate) type InspectWriter =
    Arc<dyn Fn(&str, &str, &Cancel) -> Result<(bool, Option<String>)> + Send + Sync>;

pub(crate) type HelperReport =
    Arc<dyn Fn(&str, &Cancel) -> Result<crate::protocol::json::Json> + Send + Sync>;

/// Runtime-owned boundary for direct helpers that outlive their launch call.
#[derive(Clone)]
pub struct DelegateScope {
    pub(crate) active: tokio::sync::watch::Receiver<usize>,
    pub(crate) cancel: Arc<dyn Fn() + Send + Sync>,
    pub(crate) inspect_writer: InspectWriter,
    pub(crate) report: HelperReport,
}
#[derive(Clone)]
pub struct Options {
    pub delegate_scope: Option<DelegateScope>,
    pub delegate: Option<crate::tools::delegation::Delegate>,
    pub fork_seed: Option<crate::session::state::ForkSeed>,
    pub check_request: CheckRequest,
    pub select_generation: SelectGeneration,
    pub directory: Option<PathBuf>,
    /// Require the original initialized journal when resuming a child.
    pub existing_journal: Option<DirectoryIdentity>,
    pub inspect_only: bool,
    pub instructions_archive: bool,
    pub compact: Option<Compact>,
    pub model_window: ModelWindow,
    pub journal: Option<Observer>,
    pub keep_recent_turns: usize,
    pub autocompact_percent: Option<u8>,
    pub check_dispatch: CheckDispatch,
    pub tool_guard: ToolGuard,
    pub plan_guard: Option<PlanGuard>,
    pub streaming: bool,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            delegate: None,
            delegate_scope: None,
            fork_seed: None,
            check_request: Arc::new(|_, _, _| Ok(())),
            select_generation: Arc::new(|_, _| Err("generation_selection_unavailable")),
            directory: None,
            existing_journal: None,
            inspect_only: false,
            instructions_archive: false,
            compact: None,
            model_window: Arc::new(|_| None),
            journal: None,
            keep_recent_turns: 0,
            autocompact_percent: None,
            check_dispatch: Arc::new(|_, _| Ok(())),
            tool_guard: Arc::new(|_| Ok(Lease::default())),
            plan_guard: None,
            streaming: false,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PostStatus {
    Accepted,
    QueueFull,
    Closed,
    StaleTarget,
    StaleIncarnation,
    Duplicate,
    CommandIdLimit,
    CommandConflict,
}

/// Snapshot of an acknowledged direct assignment. Timeline storage is persistent and shared.
pub(crate) struct AssignmentView {
    pub(crate) timeline: Arc<crate::session::timeline::Timeline>,
    pub(crate) state: String,
    pub(crate) report: Option<crate::provider::structured::ChildResult>,
    pub(crate) unknown_operation: Option<String>,
    pub(crate) origin_operation: Option<String>,
    pub(crate) writable: bool,
    pub(crate) followups: Vec<Arc<Followup>>,
}
impl AssignmentView {
    pub(crate) fn from_state(state: &crate::session::state::State) -> Result<Self> {
        let turn = state
            .turn
            .as_ref()
            .filter(|turn| {
                turn.receipt.command.0 == "assignment"
                    && turn.receipt.turn.0 == "task"
                    && state.configuration.final_format()
                        == Some(crate::provider::structured::FinalFormat::ChildResult)
            })
            .ok_or("agent_assignment_not_found")?;
        let report = if turn.stage == "completed" {
            turn.response
                .as_ref()
                .map(|response| response.child_result())
                .transpose()?
        } else {
            None
        };
        Ok(Self {
            timeline: state.timeline.clone(),
            state: turn.receipt.state.clone(),
            report,
            writable: !state
                .configuration
                .epoch
                .exact_state
                .field("orchestration_writes")?
                .elements()?
                .is_empty(),
            origin_operation: state
                .configuration
                .epoch
                .exact_state
                .text_field("orchestration_origin_operation")
                .ok()
                .map(str::to_owned),
            unknown_operation: state.unknown_operation().map(str::to_owned),
            followups: state.followups.clone(),
        })
    }
}

/// Result of inspecting an exact child Submit through the native owner.
/// It bypasses the lossy frontend event stream and is never a JSONL event.
#[derive(Debug)]
pub struct ChildAttempt {
    session: SessionId,
    incarnation: RuntimeIncarnation,
    journal: DirectoryIdentity,
    command: CommandId,
    turn: TurnId,
    mode: AgentMode,
    text_sha256: String,
    state: ChildAttemptState,
    latest_tool: Option<(String, Option<String>)>,
    tool_evidence: Option<ChildToolEvidence>,
    pause: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ChildToolEvidence {
    pub(crate) command: String,
    pub(crate) request: String,
    pub(crate) outcomes: usize,
    pub(crate) dispatched: usize,
    pub(crate) receipts: Vec<ChildToolReceipt>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ChildToolReceipt {
    operation: String,
    tool: String,
    target: String,
    dispatched: bool,
    execution: String,
    effects: String,
    output_bytes: usize,
    output_excerpt: String,
}

impl ChildAttempt {
    pub fn session(&self) -> &SessionId {
        &self.session
    }
    pub(crate) fn incarnation(&self) -> &RuntimeIncarnation {
        &self.incarnation
    }
    pub fn journal(&self) -> DirectoryIdentity {
        self.journal
    }
    pub fn command(&self) -> &CommandId {
        &self.command
    }
    pub fn turn(&self) -> &TurnId {
        &self.turn
    }
    pub fn mode(&self) -> AgentMode {
        self.mode
    }
    pub fn text_sha256(&self) -> &str {
        &self.text_sha256
    }
    pub fn state(&self) -> &ChildAttemptState {
        &self.state
    }
    pub(crate) fn latest_tool(&self) -> Option<(&str, Option<&str>)> {
        self.latest_tool
            .as_ref()
            .map(|(name, target)| (name.as_str(), target.as_deref()))
    }
    pub(crate) fn tool_evidence(&self) -> Option<&ChildToolEvidence> {
        self.tool_evidence.as_ref()
    }
    pub(crate) fn pause_diagnostic(&self) -> Option<&str> {
        self.pause.as_deref()
    }
    pub fn into_state(self) -> ChildAttemptState {
        self.state
    }
}

#[derive(Debug)]
pub enum ChildAttemptState {
    Missing,
    Pending,
    Durable {
        request: RequestId,
        state: String,
        /// The exact turn and all of its workers have settled. A cancelled
        /// journal transition by itself cannot release a writer's slot.
        quiescent: bool,
        resume_required: bool,
        recovery_required: bool,
        final_response: Option<Arc<AdmittedResponse>>,
    },
}
pub use dispatch::DurableIntent;
pub use shutdown::{Handle, Runtime};
pub(crate) fn valid_configuration(
    session: &SessionId,
    config: &Request,
    tools: &ToolSnapshot,
    limits: Limits,
    options: &Options,
) -> Result<()> {
    if !crate::provider::contracts::valid_id(&session.0)
        || options.instructions_archive
            && (!options.inspect_only || config.final_format().is_some())
        || !options.instructions_archive && config.tools != *tools.advertisement()
        || !config.input.is_empty()
        || limits.commands == 0
        || limits.commands > 256
        || limits.events < 2
        || limits.events > 256
        || limits.submit_ids == 0
        || limits.submit_ids > 65536
    {
        return Err("runtime_configuration");
    }
    if tools.requires_journal() && options.directory.is_none() {
        return Err("durable_tools_require_session");
    }
    if options.existing_journal.is_some() && options.directory.is_none() {
        return Err("missing_journal_directory");
    }
    if options.inspect_only && options.existing_journal.is_none() {
        return Err("inspection_requires_existing_journal");
    }
    if !tools.owner_matches(&session.0, options.directory.as_deref()) {
        return Err("tool_owner_binding");
    }
    Ok(())
}
