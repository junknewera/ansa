//! One current-thread control owner. Only acknowledged storage state is adopted.
use super::{
    dispatch::Gate,
    outbox::Outbox,
    shutdown::{ChildLookup, ChildQuery, Closing, Envelope, Mailboxes},
    work::*,
    *,
};
use crate::{
    protocol::json::Json,
    provider::replay::Effects,
    session::{
        codec_v1::{Invocation, SavedResult, save_response},
        state::{Receipt as SubmitReceipt, State, display_response},
        transcript::ToolDetail,
    },
    tools::{delegation::Revision as DelegationRevision, registry::Snapshot as Tools},
};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, atomic::Ordering},
};
use tokio::sync::{mpsc, oneshot, watch};
struct PendingStore {
    identity: Identity,
    kind: Kind,
    known: Option<SavedResult>,
}

struct Cancellation {
    command: CommandId,
    dismiss_followups: bool,
}

fn child_tool_receipt(saved: &SavedResult, detail: Option<&ToolDetail>) -> ChildToolReceipt {
    let result = &saved.result;
    let tool = detail.map_or("unknown", |detail| detail.name.as_str());
    let local_evidence = matches!(
        tool,
        "read_file"
            | "list_directory"
            | "search_files"
            | "edit_file"
            | "edit_file_batch"
            | "git_snapshot"
    );
    let output_excerpt = if local_evidence {
        result.output().chars().take(200).collect()
    } else {
        String::new()
    };
    let target = detail
        .filter(|_| local_evidence)
        .map_or_else(String::new, |detail| {
            detail.target.chars().take(160).collect()
        });
    ChildToolReceipt {
        operation: result.operation_id().into(),
        tool: tool.into(),
        target,
        dispatched: saved.dispatched,
        execution: format!("{:?}", result.execution()),
        effects: format!("{:?}", result.effects()),
        output_bytes: result.output().len(),
        output_excerpt,
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum ToolTask {
    CheckFinal,
    Prepare,
    Execute,
    Recover,
}
pub(crate) struct Owner {
    state: Arc<State>,
    journal_identity: Option<DirectoryIdentity>,
    tools: Arc<Tools>,
    plan_tools: Arc<Tools>,
    limits: Limits,
    options: Options,
    incarnation: RuntimeIncarnation,
    closing: Arc<Closing>,
    outbox: Arc<Outbox>,
    gate: Arc<Gate>,
    mail: Mailboxes,
    done: mpsc::Receiver<Completion>,
    starts: mpsc::Receiver<(Identity, Started)>,
    previews: watch::Receiver<Option<Arc<PreviewUpdate>>>,
    initialized: bool,
    starting: bool,
    recovery_attempted: bool,
    phase: String,
    diagnostic: String,
    storage_failed: bool,
    recovered_pause: bool,
    recovery: Option<OperationId>,
    receipts: BTreeMap<String, SubmitReceipt>,
    queued: VecDeque<RuntimeCommand>,
    new_followups: VecDeque<RuntimeCommand>,
    control_replies: BTreeMap<String, oneshot::Sender<Result<PostStatus>>>,
    control_commands: BTreeMap<String, RuntimeCommand>,
    selections: VecDeque<RuntimeCommand>,
    autocompact_selections: VecDeque<RuntimeCommand>,
    selecting: Option<RuntimeCommand>,
    selection_stop: Option<Cancel>,
    deferred_completions: VecDeque<Completion>,
    pending_receipt: Option<SubmitReceipt>,
    cancelling: Option<Cancellation>,
    resuming: Option<Resume>,
    plan_admission_pending: bool,
    plan_workspace: Option<Box<dyn Send>>,
    generation: u64,
    resume_epoch: u64,
    preview_sequence: u64,
    preview: Option<Preview>,
    activity: Vec<Activity>,
    completed_tools: usize,
    turn_stop: Cancel,
    storing: Option<PendingStore>,
    provider: Option<Identity>,
    provider_activity: Option<watch::Receiver<Option<crate::auth::RequestTiming>>>,
    sent_followups: std::collections::BTreeSet<String>,
    announced_retry: u32,
    announced_attempt: u32,
    side_reply: Option<CommandId>,
    side_cursor: usize,
    tool: Option<(Identity, ToolTask)>,
    auth: Option<(Identity, AuthTask, bool)>,
    release_sent: bool,
    lease_stop: Option<Cancel>,
    plan: Option<(Vec<Invocation>, Arc<Tools>)>,
    permit: Option<DurableIntent>,
    owned_intent: bool,
    pending_outcome: Option<SavedResult>,
    pending_pause: Option<&'static str>,
    shutting_down: bool,
}
impl Limits {
    fn tool_budget_fields(self) -> Result<[(&'static str, Json); 3]> {
        Ok([
            ("tool_budget_version", number(2)?),
            ("round_limit", number(self.tool_rounds)?),
            ("call_limit", number(self.tool_calls)?),
        ])
    }
}

fn number(n: usize) -> Result<Json> {
    Json::parse(&n.to_string())
}
fn transition(turn: &TurnId, kind: &str, mut fields: Vec<(&str, Json)>) -> Result<Json> {
    fields.push(("kind", Json::string(kind)?));
    fields.push(("turn", Json::string(&turn.0)?));
    Json::object_with_limits(fields, crate::session::journal_v1::MAX_RECORD)
}
impl Owner {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        state: State,
        tools: Arc<Tools>,
        plan_tools: Arc<Tools>,
        limits: Limits,
        options: Options,
        incarnation: RuntimeIncarnation,
        closing: Arc<Closing>,
        outbox: Arc<Outbox>,
        gate: Arc<Gate>,
        mail: Mailboxes,
        done: mpsc::Receiver<Completion>,
        starts: mpsc::Receiver<(Identity, Started)>,
        previews: watch::Receiver<Option<Arc<PreviewUpdate>>>,
    ) -> Self {
        Self {
            state: Arc::new(state),
            tools,
            plan_tools,
            limits,
            options,
            incarnation,
            closing,
            outbox,
            gate,
            mail,
            done,
            starts,
            previews,
            initialized: false,
            starting: true,
            recovery_attempted: false,
            phase: "loading".into(),
            diagnostic: String::new(),
            storage_failed: false,
            recovered_pause: false,
            recovery: None,
            journal_identity: None,
            receipts: BTreeMap::new(),
            queued: VecDeque::new(),
            new_followups: VecDeque::new(),
            control_replies: BTreeMap::new(),
            control_commands: BTreeMap::new(),
            selections: VecDeque::new(),
            autocompact_selections: VecDeque::new(),
            selecting: None,
            selection_stop: None,
            deferred_completions: VecDeque::new(),
            pending_receipt: None,
            cancelling: None,
            resuming: None,
            plan_admission_pending: false,
            plan_workspace: None,
            generation: 0,
            resume_epoch: 0,
            preview_sequence: 0,
            preview: None,
            activity: vec![],
            completed_tools: 0,
            turn_stop: Cancel::default(),
            storing: None,
            provider: None,
            provider_activity: None,
            sent_followups: Default::default(),
            announced_attempt: 0,
            announced_retry: 0,
            side_reply: None,
            side_cursor: 0,
            tool: None,
            auth: None,
            release_sent: false,
            lease_stop: None,
            plan: None,
            permit: None,
            owned_intent: false,
            pending_outcome: None,
            pending_pause: None,
            shutting_down: false,
        }
    }
    fn turn(&self) -> TurnId {
        self.pending_receipt
            .as_ref()
            .map(|r| r.turn.clone())
            .or_else(|| self.state.turn.as_ref().map(|t| t.receipt.turn.clone()))
            .unwrap_or_else(|| "idle".into())
    }
    fn request(&self) -> Option<RequestId> {
        self.pending_receipt
            .as_ref()
            .map(|r| r.request.clone())
            .or_else(|| self.state.turn.as_ref().map(|t| t.receipt.request.clone()))
    }
    fn identity(&mut self) -> Result<Identity> {
        self.generation = self
            .generation
            .checked_add(1)
            .ok_or("runtime_generation_limit")?;
        Ok(Identity {
            incarnation: self.incarnation.clone(),
            turn: self.turn(),
            request: self.request().unwrap_or_else(|| "control".into()),
            resume_epoch: self.resume_epoch,
            generation: self.generation,
        })
    }
    fn emit(&self, payload: EventPayload) {
        self.emit_at(payload, self.turn(), self.request());
    }
    fn emit_at(&self, payload: EventPayload, turn: TurnId, request: Option<RequestId>) {
        self.outbox.publish(RuntimeEvent {
            schema_version: 1,
            stream_sequence: 0,
            session: self.state.session.clone(),
            turn,
            incarnation: self.incarnation.clone(),
            request,
            payload,
        });
    }
    fn busy(&self) -> bool {
        self.storing.is_some()
            || self.provider.is_some()
            || self.tool.is_some()
            || self.auth.is_some()
            || self.plan_admission_pending
    }
    fn can_cancel(&self) -> bool {
        !self.options.inspect_only
            && self.request().is_some()
            && (!matches!(self.phase.as_str(), "completed" | "cancelled" | "finishing")
                || self.resuming.is_some())
    }
    fn resume_matches(&self, unknown: Option<&OperationId>) -> bool {
        (self.phase == "paused" || (self.phase == "cancelled" && unknown.is_some()))
            && self.recovery.as_ref() == unknown
            && (unknown.is_some()
                || self.state.pending_followups().next().is_some()
                || self.state.turn.as_ref().is_none_or(|turn| {
                    !turn.has_dispatched_rejection()
                        || turn.rejected_terminal_operation().is_some()
                        || turn.observed_terminal_error().is_some()
                }))
            && unknown.is_none_or(|operation| {
                !self.starting
                    && !self.busy()
                    && self.pending_outcome.is_none()
                    && self
                        .state
                        .turn
                        .as_ref()
                        .and_then(|turn| turn.recoverable_unknown())
                        == Some(operation.0.as_str())
            })
    }
    fn resume_is_current(&self, resume: &Resume) -> bool {
        resume.matches_phase(&self.phase)
            && self.cancelling.is_none()
            && self.resume_matches(resume.unknown.as_ref())
    }
    fn can_act(&self) -> bool {
        !self.shutting_down
            && self.closing.mode.load(Ordering::Acquire) != 2
            && self.cancelling.is_none()
            && !self.turn_stop.cancelled()
            && !self.storage_failed
            && !self.recovered_pause
            && self.recovery.is_none()
            && self.state.turn.as_ref().is_some_and(|t| !t.paused)
            && !matches!(self.phase.as_str(), "cancelled" | "paused")
    }
    fn available(&self) -> bool {
        !self.busy()
            && self.pending_outcome.is_none()
            && !self.recovered_pause
            && self.state.turn.as_ref().is_none_or(|t| {
                t.stage == "completed" || t.stage == "cancelled" && !t.needs_delegate_recovery()
            })
    }
    fn snapshot(&self, command: Option<CommandId>) {
        let text = if self.phase == "completed" && !self.storage_failed {
            self.state
                .turn
                .as_ref()
                .and_then(|t| t.response.as_ref())
                .and_then(|r| display_response(r).ok())
                .unwrap_or_default()
        } else {
            String::new()
        };
        let current = self
            .pending_receipt
            .as_ref()
            .or_else(|| self.state.turn.as_ref().map(|t| &t.receipt));
        self.emit(EventPayload::FrontendSnapshot(Box::new(Snapshot {
            provider_activity: self
                .provider_activity
                .as_ref()
                .map(|activity| crate::frontend::protocol_v1::ProviderActivity(activity.clone())),
            timeline_size: self.state.timeline.len(),
            conversation_size: self.state.timeline.conversation_len(),
            generation: self.state.generation.clone(),
            autocompact_percent: self.state.autocompact_percent,
            followups: self
                .state
                .followups
                .iter()
                .rev()
                .take(32)
                .map(|message| {
                    let mut message = message.as_ref().clone();
                    if message.state == "included"
                        && self.sent_followups.contains(&message.command.0)
                    {
                        message.state = "delivered".into();
                    }
                    message
                })
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect(),
            through_sequence: 0,
            state: self.phase.clone(),
            request: self.request(),
            worker_busy: self.busy(),
            completed_tools: self.completed_tools,
            text,
            diagnostic: if self.options.instructions_archive && !self.storage_failed {
                "instructions_changed".into()
            } else {
                self.diagnostic.clone()
            },
            recovery_operation: self.recovery.clone(),
            submit: current.map(|r| r.command.clone()),
            command,
            tools: self.activity.clone(),
            history_items: self.state.history.len(),
            compactions: self.state.compactions,
            storage_failed: self.storage_failed,
            durable: self.storing.is_none() && !self.storage_failed,
            resume_available: !self.storage_failed
                && !self.options.inspect_only
                && !self.starting
                && self.state.turn.is_some()
                && self.resume_matches(self.recovery.as_ref()),
            mode: current
                .filter(|receipt| {
                    !receipt.internal
                        && receipt.draft.is_none()
                        && receipt.mode != AgentMode::OrchestrationChat
                })
                .map_or(self.state.user_mode, |receipt| receipt.mode),
            transcript_size: self.state.transcript().len(),
            preview: self.preview.clone(),
        })));
    }
    fn message_receipt(&self, command: &CommandId) -> Option<MessageReceiptInfo> {
        if let Some(receipt) = self.receipts.get(&command.0) {
            if receipt.internal {
                return None;
            }
            let state = if self.request().as_ref() == Some(&receipt.request) {
                self.phase.clone()
            } else {
                receipt.state.clone()
            };
            let admission_durable = self.options.directory.is_some()
                && !self.storage_failed
                && self.state.submits.contains_key(&command.0);
            return Some(MessageReceiptInfo {
                kind: MessageKind::Submit,
                turn: receipt.turn.clone(),
                request: (!receipt.request.0.is_empty()).then(|| receipt.request.clone()),
                state_durable: admission_durable
                    && self
                        .state
                        .submits
                        .get(&command.0)
                        .is_some_and(|r| r.state == state),
                state,
                mode: Some(receipt.mode),
                image_sha256: receipt.image_sha256.clone(),
                text_sha256: crate::protocol::legacy_json_v1::sha256(receipt.text.as_bytes()),
                admission_durable,
            });
        }
        if let Some(message) = self.state.followups.iter().find(|m| m.command == *command) {
            let source = self
                .state
                .submits
                .values()
                .find(|r| r.request == message.target);
            let live_sent = message.state == "included" && self.sent_followups.contains(&command.0);
            return Some(MessageReceiptInfo {
                kind: MessageKind::Steer,
                turn: source
                    .map(|r| r.turn.clone())
                    .unwrap_or_else(|| self.turn()),
                request: Some(message.target.clone()),
                state: if live_sent {
                    "delivered".into()
                } else {
                    message.state.clone()
                },
                mode: source.map(|r| r.mode),
                image_sha256: Vec::new(),
                text_sha256: crate::protocol::legacy_json_v1::sha256(message.text.as_bytes()),
                admission_durable: self.options.directory.is_some() && !self.storage_failed,
                state_durable: !live_sent
                    && self.options.directory.is_some()
                    && !self.storage_failed,
            });
        }
        if let Some(pending) = self.control_commands.get(&command.0)
            && let CommandPayload::Steer(message) = &pending.payload
        {
            return Some(MessageReceiptInfo {
                kind: MessageKind::Steer,
                turn: pending.turn.clone(),
                request: Some(message.target.clone()),
                state: "queued".into(),
                mode: self
                    .state
                    .submits
                    .values()
                    .find(|r| r.request == message.target)
                    .map(|r| r.mode),
                admission_durable: false,
                image_sha256: Vec::new(),
                text_sha256: crate::protocol::legacy_json_v1::sha256(message.text.as_bytes()),
                state_durable: false,
            });
        }
        None
    }

    fn child_attempt(&self, lookup: &ChildLookup) -> Result<ChildAttempt> {
        if !self.initialized || self.starting {
            return Err("runtime_not_ready");
        }
        if self.storage_failed {
            return Err("child_journal_read_only");
        }
        let journal = self.journal_identity.ok_or("child_requires_journal")?;
        let mut tool_evidence = None;
        let mut pause = None;
        let state = match self.state.submits.get(&lookup.command.0) {
            Some(receipt) => {
                Self::match_child_submit(receipt, lookup)?;
                let turn = self
                    .state
                    .turn
                    .as_ref()
                    .filter(|turn| {
                        turn.receipt.command == lookup.command
                            && turn.receipt.request == receipt.request
                    })
                    .ok_or("child_attempt_not_current")?;
                if turn.paused && !turn.diagnostic.is_empty() {
                    pause = Some(turn.pause_diagnostic().to_owned());
                }
                let quiescent = !self.busy()
                    && self.pending_outcome.is_none()
                    && self.cancelling.is_none()
                    && self.resuming.is_none()
                    && self.plan_workspace.is_none()
                    && !self.owned_intent;
                let final_response = if receipt.state == "completed" {
                    if turn.stage != "completed" {
                        return Err("child_completion_not_current");
                    }
                    if quiescent {
                        let results: Vec<_> =
                            turn.previous_results.iter().chain(&turn.results).collect();
                        tool_evidence = Some(ChildToolEvidence {
                            command: receipt.command.0.clone(),
                            request: receipt.request.0.clone(),
                            outcomes: results.len(),
                            dispatched: results.iter().filter(|saved| saved.dispatched).count(),
                            receipts: results
                                .iter()
                                .skip(results.len().saturating_sub(12))
                                .map(|saved| {
                                    let detail = self.state.timeline.current_tool(
                                        &receipt.turn,
                                        &receipt.request,
                                        saved.result.operation_id(),
                                    );
                                    child_tool_receipt(saved, detail)
                                })
                                .collect(),
                        });
                    }
                    Some(turn.response.clone().ok_or("child_completion_missing")?)
                } else {
                    None
                };
                ChildAttemptState::Durable {
                    request: receipt.request.clone(),
                    state: receipt.state.clone(),
                    quiescent,
                    resume_required: self.recovered_pause || turn.paused,
                    recovery_required: self.recovery.is_some()
                        || quiescent && self.state.unknown_operation().is_some(),
                    final_response,
                }
            }
            None => match self.receipts.get(&lookup.command.0) {
                Some(receipt) => {
                    Self::match_child_submit(receipt, lookup)?;
                    ChildAttemptState::Pending
                }
                None if self
                    .state
                    .generation_commands
                    .contains_key(&lookup.command.0)
                    || self
                        .state
                        .autocompact_commands
                        .contains_key(&lookup.command.0)
                    || self
                        .state
                        .followups
                        .iter()
                        .any(|item| item.command == lookup.command) =>
                {
                    return Err("child_submit_conflict");
                }
                None => ChildAttemptState::Missing,
            },
        };
        Ok(ChildAttempt {
            session: self.state.session.clone(),
            incarnation: self.incarnation.clone(),
            journal,
            command: lookup.command.clone(),
            turn: lookup.turn.clone(),
            mode: lookup.submit.mode,
            text_sha256: crate::protocol::legacy_json_v1::sha256(lookup.submit.text.as_bytes()),
            latest_tool: self
                .activity
                .iter()
                .rev()
                .find_map(|activity| match activity {
                    Activity::Started(tool) => {
                        let target = self
                            .state
                            .turn
                            .as_ref()
                            .and_then(|turn| turn.intent.as_ref())
                            .filter(|intent| intent.operation == tool.operation.0)
                            .and_then(|intent| intent.arguments.text_field("path").ok())
                            .map(|path| path.chars().take(120).collect());
                        Some((tool.name.clone(), target))
                    }
                    Activity::Finished(_) => None,
                }),
            tool_evidence,
            pause,
            state,
        })
    }

    fn match_child_submit(receipt: &SubmitReceipt, lookup: &ChildLookup) -> Result<()> {
        if receipt.internal
            || receipt.draft.is_some()
            || !receipt.image_sha256.is_empty()
            || receipt.turn != lookup.turn
            || receipt.mode != lookup.submit.mode
            || *receipt.text != lookup.submit.text
        {
            return Err("child_submit_conflict");
        }
        Ok(())
    }
    fn finish_preview(&mut self, state: &str, final_text: bool) {
        if let Some(preview) = &mut self.preview
            && (preview.state == "preview"
                || (state == "committed" && preview.state == "discarded"))
        {
            if final_text
                && let Some(response) = self.state.turn.as_ref().and_then(|t| t.response.as_ref())
            {
                preview.text = display_response(response).unwrap_or_default();
            }
            preview.state = state.into();
            let value = preview.clone();
            self.emit(EventPayload::Preview(value));
        }
    }
    fn automatic_terminal_resume(&self) -> Option<Resume> {
        if self.starting
            || self.options.inspect_only
            || self.shutting_down
            || self.closing.mode.load(Ordering::Acquire) == 2
            || self.phase == "cancelled"
            || self.cancelling.is_some()
            || self.turn_stop.cancelled()
            || self.pending_pause.is_some()
        {
            return None;
        }
        let turn = self
            .state
            .turn
            .as_ref()
            .filter(|turn| turn.resumes.len() < 4096)?;
        let operation = turn.automatic_terminal_recovery()?;
        let digest = crate::protocol::legacy_json_v1::sha256(operation.as_bytes());
        Some(Resume {
            command: CommandId(format!("auto-terminal-{}", &digest[..32])),
            unknown: Some(OperationId(operation.into())),
            from_cancelled: false,
            automatic: true,
        })
    }

    fn show_outcome(&mut self, result: &SavedResult, recovery_required: bool) {
        if !result.dispatched {
            return;
        }
        let finished = Finished {
            operation: OperationId(result.result.operation_id().into()),
            call_id: result.result.call_id().into(),
            execution: result.result.execution(),
            effects: result.result.effects(),
            output: Arc::new(result.result.output().into()),
        };
        Activity::Finished(finished.clone()).record(&mut self.activity, &mut self.completed_tools);
        self.emit(EventPayload::ToolFinished(finished.clone()));
        if finished.effects == Effects::Unknown {
            self.recovery = Some(finished.operation.clone());
            if recovery_required {
                self.emit(EventPayload::RecoveryRequired {
                    operation: finished.operation,
                    effects: Effects::Unknown,
                });
            }
        }
    }
    fn reject(&self, command: &RuntimeCommand, code: &str) {
        self.emit_at(
            EventPayload::RuntimeError {
                command: Some(command.command.clone()),
                diagnostic: code.into(),
            },
            command.turn.clone(),
            None,
        );
    }

    fn reject_pending_submit(&mut self, command: &RuntimeCommand, code: &str) {
        // This Submit was queued but never reached the durable admission.
        self.receipts.remove(&command.command.0);
        self.reject(command, code);
    }
    fn fail(&mut self, code: &'static str) {
        if let Some(stop) = &self.selection_stop {
            stop.cancel();
        }
        for (_, reply) in std::mem::take(&mut self.control_replies) {
            let _ = reply.send(Err(code));
        }
        self.control_commands.clear();
        // A provider/auth completion can be parked behind the failing journal
        // write. It has already returned, so do not retain a fictitious busy
        // worker that would prevent bounded shutdown.
        while let Some(done) = self.deferred_completions.pop_front() {
            match done {
                Completion::Provider { identity, .. }
                    if self.provider.as_ref() == Some(&identity) =>
                {
                    self.provider = None
                }
                Completion::Auth { identity, task, .. }
                    if self
                        .auth
                        .as_ref()
                        .is_some_and(|(active, kind, _)| *active == identity && *kind == task) =>
                {
                    self.auth = None;
                    self.selecting = None;
                }
                _ => {}
            }
        }
        self.storage_failed = true;
        self.diagnostic = if crate::provider::contracts::valid_id(code) {
            code.into()
        } else {
            "runtime_failure".into()
        };
        self.gate.cancel();
        self.turn_stop.cancel();
        self.tools.signal_cancel();
        self.finish_preview("discarded", false);
        if self.phase != "cancelled" {
            self.phase = "paused".into();
        }
        if let Some(cancel) = self.cancelling.take() {
            self.phase = "cancelled".into();
            self.emit(EventPayload::Cancelled {
                command: cancel.command,
            });
        }
        self.emit(EventPayload::RuntimeError {
            command: self
                .pending_receipt
                .as_ref()
                .map(|r| r.command.clone())
                .or_else(|| self.state.turn.as_ref().map(|t| t.receipt.command.clone())),
            diagnostic: self.diagnostic.clone(),
        });
        self.snapshot(None);
    }
    fn persist(
        &mut self,
        workers: &Workers,
        kind: Kind,
        build: Build,
        known: Option<SavedResult>,
    ) -> Result<()> {
        if self.storing.is_some() {
            return Err("concurrent_journal_transition");
        }
        let identity = self.identity()?;
        workers
            .store
            .as_ref()
            .ok_or("journal_worker_closed")?
            .try_send(StoreJob {
                identity: identity.clone(),
                kind,
                build,
            })
            .map_err(|_| "journal_queue_full")?;
        self.storing = Some(PendingStore {
            identity,
            kind,
            known,
        });
        Ok(())
    }
    fn record(
        &mut self,
        workers: &Workers,
        kind: Kind,
        name: &'static str,
        fields: Vec<(&'static str, Json)>,
    ) -> Result<()> {
        let turn = self.turn();
        self.persist(
            workers,
            kind,
            Box::new(move |_| transition(&turn, name, fields)),
            None,
        )
    }
    fn pause(&mut self, code: &'static str) {
        self.finish_preview("discarded", false);
        self.pending_pause = Some(if crate::provider::contracts::valid_id(code) {
            code
        } else {
            "worker_failure"
        });
    }
    fn release_auth(&mut self, workers: &Workers) -> Result<()> {
        if let Some((identity, _, holding)) = &self.auth
            && *holding
            && !self.release_sent
        {
            workers
                .release
                .as_ref()
                .ok_or("auth_worker_closed")?
                .try_send(identity.clone())
                .map_err(|_| "auth_release_queue")?;
            self.release_sent = true;
        }
        Ok(())
    }
    fn authorize(&mut self, workers: &Workers, task: AuthTask) -> Result<()> {
        let identity = self.identity()?;
        self.gate.allow(&identity)?;
        let request = if matches!(task, AuthTask::Generate | AuthTask::Compact) {
            let current = self.state.turn.as_ref().ok_or("runtime_turn")?;
            Some(if task == AuthTask::Generate {
                if let Some(response) = &current.tools_response {
                    match crate::session::codec_v1::next_request(response, &current.results) {
                        Ok(request) => request,
                        Err("json_build_limit" | "json_structure_limit" | "request_context") => {
                            self.pause("request_frame_limit");
                            return self.advance(workers);
                        }
                        Err(code) => return Err(code),
                    }
                } else {
                    current.next.clone()
                }
            } else {
                current.next.clone()
            })
        } else {
            None
        };
        workers
            .auth
            .as_ref()
            .ok_or("auth_worker_closed")?
            .try_send(AuthJob {
                selection: None,
                request,
                identity: identity.clone(),
                stop: self.turn_stop.clone(),
                task,
            })
            .map_err(|_| "auth_queue_full")?;
        self.auth = Some((identity, task, false));
        self.snapshot(None);
        Ok(())
    }
    fn observe_provider_send(&mut self) {
        let Some(timing) = self
            .provider_activity
            .as_mut()
            .and_then(|activity| *activity.borrow_and_update())
        else {
            return;
        };
        let attempt = timing.retry.map_or(1, |(attempt, _)| attempt);
        if let Some((attempt, delay_ms)) = timing.retry
            && attempt > self.announced_retry
        {
            self.announced_retry = attempt;
            self.emit(EventPayload::ProviderRetry { attempt, delay_ms });
        }
        if timing.retry_started.is_none() && attempt > self.announced_attempt {
            self.announced_attempt = attempt;
            if attempt > 1 {
                self.emit(EventPayload::ProviderAttempt { attempt });
            }
        }
        if !timing.sent {
            return;
        }
        let target = self.request();
        let commands: Vec<_> = self
            .state
            .followups
            .iter()
            .filter(|m| m.state == "included" && Some(&m.target) == target.as_ref())
            .filter(|m| self.sent_followups.insert(m.command.0.clone()))
            .map(|m| m.command.clone())
            .collect();
        if !commands.is_empty() {
            self.emit(EventPayload::FollowupDelivered { commands });
            self.snapshot(None);
        }
    }
    fn provider(&mut self, workers: &Workers, task: ProviderTask) -> Result<()> {
        let identity = self.identity()?;
        self.gate.allow(&identity)?;
        let preview_generation = if self.options.streaming
            && matches!(task, ProviderTask::Generate)
            && self
                .state
                .turn
                .as_ref()
                .is_none_or(|turn| turn.receipt.draft.is_none())
        {
            self.preview_sequence += 1;
            self.preview = Some(Preview {
                generation: self.preview_sequence,
                text: String::new(),
                state: "preview".into(),
            });
            self.preview_sequence
        } else {
            0
        };
        let stop = if matches!(task, ProviderTask::Generate) {
            let (stop, activity) = self.turn_stop.observe_request();
            self.announced_retry = 0;
            self.announced_attempt = 0;
            self.provider_activity = Some(activity);
            stop
        } else {
            self.turn_stop.clone()
        };
        workers
            .provider
            .as_ref()
            .ok_or("provider_worker_closed")?
            .try_send(ProviderJob {
                identity: identity.clone(),
                state: self.state.clone(),
                stop,
                task,
                preview_generation,
            })
            .map_err(|_| "provider_queue_full")?;
        self.provider = Some(identity);
        self.snapshot(None);
        Ok(())
    }
    fn prepare(&mut self, workers: &Workers) -> Result<()> {
        let current = self.state.turn.as_ref().ok_or("runtime_turn")?;
        let selected = if current.receipt.mode.leads() {
            let delegate = self
                .options
                .delegate
                .clone()
                .ok_or("delegation_unavailable")?;
            let source = &current.next;
            let request = Request::new(
                source.binding.clone(),
                source.epoch.clone(),
                source.tools.clone(),
                vec![],
            )?
            .with_effort(source.effort.clone())?;
            let roles = current.receipt.lead_profile.clone();
            self.tools.for_lead(
                DelegationRevision::advertised(&source.tools)?,
                Arc::new(move |invocation, stop| {
                    delegate(&request, roles.as_ref(), invocation, stop)
                }),
            )?
        } else if current
            .receipt
            .draft
            .as_ref()
            .is_some_and(|draft| draft.read_skill_context)
        {
            self.plan_tools
                .compatible(&current.next.tools)
                .ok_or("runtime_plan_skill_tools")?
        } else if current.next.tools.revision == self.plan_tools.advertisement().revision {
            self.plan_tools.clone()
        } else {
            self.tools.clone()
        };
        let identity = self.identity()?;
        workers
            .tool
            .as_ref()
            .ok_or("tool_worker_closed")?
            .try_send(ToolJob::Prepare {
                identity: identity.clone(),
                state: self.state.clone(),
                tools: selected.clone(),
            })
            .map_err(|_| "tool_queue_full")?;
        self.tool = Some((identity, ToolTask::Prepare));
        self.plan = Some((vec![], selected));
        self.phase = "executing".into();
        self.snapshot(None);
        Ok(())
    }
    fn execute(&mut self, workers: &Workers, lease_stop: Cancel) -> Result<()> {
        let tools = self
            .plan
            .as_ref()
            .ok_or("missing_prepared_batch")?
            .1
            .clone();
        let identity = self.identity()?;
        self.gate.allow(&identity)?;
        let permit = self.permit.take().ok_or("missing_durable_intent")?;
        workers
            .tool
            .as_ref()
            .ok_or("tool_worker_closed")?
            .try_send(ToolJob::Execute {
                identity: identity.clone(),
                permit,
                tools,
                agent_writes: self.state.agent_writes.clone(),
                stop: self.turn_stop.clone(),
                lease_stop: lease_stop.clone(),
            })
            .map_err(|_| "tool_queue_full")?;
        self.tool = Some((identity, ToolTask::Execute));
        self.lease_stop = Some(lease_stop);
        self.snapshot(None);
        Ok(())
    }
    fn park_on_shutdown(&mut self) -> bool {
        if self.phase == "paused" && self.resuming.is_none()
            || self
                .storing
                .as_ref()
                .is_some_and(|store| store.kind == Kind::Pause)
        {
            return true;
        }
        // The next model request is disposable. Its input and the effects
        // of the preceding batch are already committed to the journal.
        let after_tools = self.state.turn.as_ref().is_some_and(|turn| {
            turn.stage == "generating"
                && turn.intent.is_none()
                && turn
                    .results
                    .iter()
                    .chain(&turn.previous_results)
                    .any(|result| {
                        result.dispatched && result.result.effects() == Effects::KnownResult
                    })
        });
        if !after_tools
            || self.journal_identity.is_none()
            || self.storage_failed
            || self.recovery.is_some()
            || self.cancelling.is_some()
            || self.tool.is_some()
            || self.active_delegates()
            || self.state.configuration.final_format()
                == Some(crate::provider::structured::FinalFormat::ChildResult)
        {
            return false;
        }
        if self.pending_pause.is_none() {
            self.pause("session_interrupted");
        }
        true
    }
    fn cancel(&mut self, command: CommandId) {
        self.gate.cancel();
        self.drain_started();
        self.turn_stop.cancel();
        self.tools.signal_cancel();
        self.finish_preview("discarded", false);
        let dismiss_followups = self
            .state
            .pending_followups()
            .any(|m| m.state == "answered")
            || (self.phase == "paused" && self.recovery.is_none())
            || self
                .state
                .turn
                .as_ref()
                .is_some_and(|turn| turn.receipt.mode.leads());
        self.cancelling = Some(Cancellation {
            command,
            dismiss_followups,
        });
        if self
            .storing
            .as_ref()
            .is_none_or(|pending| pending.kind != Kind::Resume)
        {
            self.resuming = None;
        }
        self.phase = "cancelled".into();
        self.pending_pause = None;
        if self.state.pending_followups().next().is_some() && self.recovery.is_none() {
            self.recovered_pause = false;
        }
        if self.storage_failed {
            let command = self.cancelling.take().expect("owned cancel").command;
            self.emit(EventPayload::Cancelled { command });
            self.snapshot(None);
        }
    }
    fn admit(&mut self, envelope: Envelope) -> Result<()> {
        let command = envelope.command;
        let status = if envelope.running_assignment
            && (!self.can_act()
                || self.state.turn.as_ref().is_none_or(|turn| {
                    matches!(turn.stage.as_str(), "completed" | "cancelled" | "final")
                })
                || self.storing.as_ref().is_some_and(|store| {
                    matches!(store.kind, Kind::Done | Kind::Pause | Kind::Cancel)
                })) {
            Ok(PostStatus::StaleTarget)
        } else {
            self.admit_inner(&command)
        };
        if matches!(status, Ok(PostStatus::Accepted))
            && matches!(
                command.payload,
                CommandPayload::Steer(_)
                    | CommandPayload::SetGeneration(_)
                    | CommandPayload::SetAutocompact(_)
            )
        {
            // Admission is acknowledged only after the durable queued/selection
            // record. Cancel and snapshot use independent mailboxes meanwhile.
            self.control_commands
                .insert(command.command.0.clone(), command.clone());
            self.control_replies
                .insert(command.command.0, envelope.reply);
        } else {
            let _ = envelope.reply.send(status);
        }
        Ok(())
    }
    fn admit_inner(&mut self, command: &RuntimeCommand) -> Result<PostStatus> {
        if self.closing.mode.load(Ordering::Acquire) != 0 {
            return Ok(PostStatus::Closed);
        }
        let archive_fork = self.options.instructions_archive
            && matches!(command.payload, CommandPayload::GetContext);
        if self.options.inspect_only
            && !archive_fork
            && !matches!(
                command.payload,
                CommandPayload::GetSnapshot(_)
                    | CommandPayload::GetTranscript(_)
                    | CommandPayload::GetTimeline(_)
                    | CommandPayload::GetConversation(_)
                    | CommandPayload::GetMessageReceipt(_)
            )
        {
            return Err(if self.options.instructions_archive {
                "instructions_changed"
            } else {
                "archive_only"
            });
        }
        if let Some(pending) = self.control_commands.get(&command.command.0) {
            return Ok(
                if pending.payload == command.payload && pending.turn == command.turn {
                    PostStatus::QueueFull
                } else {
                    PostStatus::CommandConflict
                },
            );
        }
        match &command.payload {
            CommandPayload::GetMessageReceipt(target) => {
                self.emit(EventPayload::MessageReceipt {
                    query: command.command.clone(),
                    command: target.clone(),
                    receipt: self.message_receipt(target).map(Box::new),
                    ready: self.initialized && !self.starting && self.phase != "loading",
                    storage_failed: self.storage_failed,
                    recovery_required: self.recovery.is_some(),
                });
            }
            CommandPayload::Steer(message) => {
                if let Some(previous) = self
                    .state
                    .followups
                    .iter()
                    .find(|m| m.command == command.command)
                {
                    let turn_matches = self
                        .state
                        .submits
                        .values()
                        .any(|r| r.request == previous.target && r.turn == command.turn);
                    return Ok(
                        if previous.target == message.target
                            && previous.text == message.text
                            && turn_matches
                        {
                            PostStatus::Duplicate
                        } else {
                            PostStatus::CommandConflict
                        },
                    );
                }
                if self
                    .new_followups
                    .iter()
                    .any(|c| c.command == command.command)
                    || self.control_replies.contains_key(&command.command.0)
                {
                    return Ok(PostStatus::QueueFull);
                }
                if self.receipts.contains_key(&command.command.0)
                    || self
                        .state
                        .generation_commands
                        .contains_key(&command.command.0)
                    || self
                        .state
                        .autocompact_commands
                        .contains_key(&command.command.0)
                {
                    return Ok(PostStatus::CommandConflict);
                }
                if !self.state.turn.as_ref().is_some_and(|turn| {
                    turn.receipt.request == message.target && turn.receipt.turn == command.turn
                }) || self.pending_receipt.is_some()
                {
                    return Ok(PostStatus::StaleTarget);
                }
                if self
                    .cancelling
                    .as_ref()
                    .is_some_and(|cancel| cancel.dismiss_followups)
                    || self
                        .state
                        .turn
                        .as_ref()
                        .is_some_and(|turn| turn.stage == "cancelled" && self.recovery.is_none())
                {
                    return Ok(PostStatus::StaleTarget);
                }
                if self.storage_failed {
                    return Err("journal_read_only");
                }
                // An admitted command remains reserved while it is waiting,
                // selected by advance(), or in the journal worker. Popping it
                // from the deque does not release its durable queue slot.
                let reserved = self
                    .control_commands
                    .values()
                    .filter(|c| {
                        matches!(c.payload, CommandPayload::Steer(_))
                            && !self.state.followups.iter().any(|m| m.command == c.command)
                    })
                    .count();
                if self.state.followups.len() + reserved >= 4096 {
                    return Ok(PostStatus::CommandIdLimit);
                }
                if self.state.pending_followups().count() + reserved >= self.limits.commands.min(16)
                {
                    return Ok(PostStatus::QueueFull);
                }
                if self.resuming.is_none()
                    && self.cancelling.is_none()
                    && matches!(self.phase.as_str(), "paused" | "cancelled")
                    && let Some(operation) = &self.recovery
                    && self.state.turn.as_ref().is_some_and(|turn| {
                        turn.resumes.len() < 4096
                            && !turn.needs_delegate_recovery()
                            && turn.recoverable_unknown() == Some(operation.0.as_str())
                    })
                {
                    // advance persists reserved follow-ups before acting on a resume.
                    // Cancel clears this resume even if the follow-up is being saved.
                    let digest =
                        crate::protocol::legacy_json_v1::sha256(command.command.0.as_bytes());
                    self.resuming = Some(Resume {
                        command: CommandId(format!("auto-followup-{}", &digest[..32])),
                        unknown: Some(operation.clone()),
                        from_cancelled: self.phase == "cancelled",
                        automatic: true,
                    });
                }
                self.new_followups.push_back(command.clone());
            }
            CommandPayload::SetGeneration(selection) => {
                if let Some(previous) = self.state.generation_commands.get(&command.command.0) {
                    return Ok(if previous == selection {
                        PostStatus::Duplicate
                    } else {
                        PostStatus::CommandConflict
                    });
                }
                if self.control_replies.contains_key(&command.command.0) {
                    return Ok(PostStatus::QueueFull);
                }
                if self.receipts.contains_key(&command.command.0)
                    || self
                        .state
                        .autocompact_commands
                        .contains_key(&command.command.0)
                    || self
                        .state
                        .followups
                        .iter()
                        .any(|m| m.command == command.command)
                {
                    return Ok(PostStatus::CommandConflict);
                }
                if self.storage_failed {
                    return Err("journal_read_only");
                }
                let reserved = self
                    .control_commands
                    .values()
                    .filter(|c| {
                        matches!(c.payload, CommandPayload::SetGeneration(_))
                            && !self.state.generation_commands.contains_key(&c.command.0)
                    })
                    .count();
                if self.state.generation_commands.len() + reserved >= 4096 {
                    return Ok(PostStatus::CommandIdLimit);
                }
                if reserved >= 4 {
                    return Ok(PostStatus::QueueFull);
                }
                self.selections.push_back(command.clone());
            }
            CommandPayload::SetAutocompact(percent) => {
                let id = &command.command.0;
                if let Some(previous) = self.state.autocompact_commands.get(id) {
                    return Ok(if previous == percent {
                        PostStatus::Duplicate
                    } else {
                        PostStatus::CommandConflict
                    });
                }
                if self.receipts.contains_key(id)
                    || self.state.generation_commands.contains_key(id)
                    || self
                        .state
                        .followups
                        .iter()
                        .any(|m| m.command == command.command)
                {
                    return Ok(PostStatus::CommandConflict);
                }
                if self.storage_failed {
                    return Err("journal_read_only");
                }
                let reserved = self.autocompact_selections.len()
                    + usize::from(
                        self.storing
                            .as_ref()
                            .is_some_and(|pending| pending.kind == Kind::AutocompactSelected),
                    );
                if self.state.autocompact_commands.len() + reserved >= 4096 {
                    return Ok(PostStatus::CommandIdLimit);
                }
                if reserved >= 4 {
                    return Ok(PostStatus::QueueFull);
                }
                self.autocompact_selections.push_back(command.clone());
            }
            CommandPayload::GetContext => {
                if archive_fork
                    && (self.state.unknown_operation().is_some()
                        || self.storage_failed
                        || self.state.pending_followups().next().is_some())
                {
                    return Err("archive_unsettled");
                }
                let mut seed = self.state.fork_seed()?;
                if archive_fork {
                    seed.use_current_instructions();
                }
                self.emit(EventPayload::ContextSnapshot {
                    command: command.command.clone(),
                    seed,
                });
            }
            CommandPayload::GetTimeline(query) | CommandPayload::GetConversation(query) => {
                let conversation = matches!(command.payload, CommandPayload::GetConversation(_));
                let page = if conversation {
                    self.state.timeline.conversation_page(query.clone())
                } else {
                    self.state.timeline.page(query.clone())
                };
                let page = TranscriptPage {
                    begin: page.begin,
                    end: page.end,
                    total: page.total,
                    entries: page.entries,
                    query: page.query,
                };
                self.emit(if conversation {
                    EventPayload::ConversationPage(page)
                } else {
                    EventPayload::TimelinePage(page)
                });
            }
            CommandPayload::Submit(submitted)
            | CommandPayload::SubmitImages(submitted, _)
            | CommandPayload::SubmitWithRoles(submitted, _, _)
            | CommandPayload::Handoff(submitted)
            | CommandPayload::DraftPlan(submitted, _, _) => {
                let internal = matches!(command.payload, CommandPayload::Handoff(_));
                let image_sha256 = match &command.payload {
                    CommandPayload::SubmitImages(_, images)
                    | CommandPayload::DraftPlan(_, _, images)
                    | CommandPayload::SubmitWithRoles(_, images, _) => images
                        .iter()
                        .map(|image| image.sha256().to_owned())
                        .collect(),
                    _ => Vec::new(),
                };
                let draft = match &command.payload {
                    CommandPayload::DraftPlan(_, draft, _) => Some(draft.as_ref()),
                    _ => None,
                };
                let lead_profile = match &command.payload {
                    CommandPayload::SubmitWithRoles(_, _, roles) => Some(roles.as_ref()),
                    _ => None,
                };
                if self
                    .state
                    .generation_commands
                    .contains_key(&command.command.0)
                    || self
                        .state
                        .autocompact_commands
                        .contains_key(&command.command.0)
                    || self
                        .state
                        .followups
                        .iter()
                        .any(|m| m.command == command.command)
                    || self.control_replies.contains_key(&command.command.0)
                {
                    return Ok(PostStatus::CommandConflict);
                }
                if let Some(receipt) = self.receipts.get(&command.command.0) {
                    if *receipt.text != submitted.text
                        || receipt.image_sha256 != image_sha256
                        || receipt.turn != command.turn
                        || receipt.mode != submitted.mode
                        || receipt.internal != internal
                        || receipt.draft.as_ref() != draft
                        || receipt.lead_profile.as_ref() != lead_profile
                    {
                        return Ok(PostStatus::CommandConflict);
                    }
                    if internal
                        && (!self.state.submits.contains_key(&command.command.0)
                            || self.storage_failed)
                    {
                        return Ok(PostStatus::QueueFull);
                    }
                    let state = if self.request().as_ref() == Some(&receipt.request) {
                        self.phase.clone()
                    } else {
                        receipt.state.clone()
                    };
                    self.emit_at(
                        EventPayload::CommandReplayed {
                            command: command.command.clone(),
                            state,
                        },
                        receipt.turn.clone(),
                        if receipt.request.0.is_empty() {
                            None
                        } else {
                            Some(receipt.request.clone())
                        },
                    );
                    return Ok(PostStatus::Duplicate);
                }
                if self.receipts.len() >= self.limits.submit_ids {
                    return Ok(PostStatus::CommandIdLimit);
                }
                if self.queued.len() == self.limits.commands {
                    return Ok(PostStatus::QueueFull);
                }
                self.receipts.insert(
                    command.command.0.clone(),
                    SubmitReceipt {
                        command: command.command.clone(),
                        turn: command.turn.clone(),
                        request: RequestId(String::new()),
                        text: Arc::new(submitted.text.clone()),
                        image_sha256,
                        state: "queued".into(),
                        mode: submitted.mode,
                        internal,
                        draft: draft.cloned(),
                        lead_profile: lead_profile.cloned(),
                    },
                );
                self.queued.push_back(command.clone());
            }
            CommandPayload::Cancel(target) => {
                if !self.can_cancel()
                    || self.request().as_ref() != Some(target)
                    || self.turn() != command.turn
                {
                    return Ok(PostStatus::StaleTarget);
                }
                if self.cancelling.is_some() {
                    return Ok(PostStatus::Duplicate);
                }
                self.cancel(command.command.clone());
            }
            CommandPayload::GetSnapshot(after) => {
                if *after > self.outbox.sequence() {
                    self.reject(command, "resync_cursor_ahead");
                } else {
                    self.snapshot(Some(command.command.clone()));
                }
            }
            CommandPayload::GetTranscript(query) => {
                let page = self.state.transcript().page(query.clone());
                self.emit(EventPayload::TranscriptPage(TranscriptPage {
                    begin: page.begin,
                    end: page.end,
                    total: page.total,
                    entries: page.entries,
                    query: page.query,
                }));
            }
            CommandPayload::Resume(target) | CommandPayload::ResumeUnknown(target, _) => {
                if self.request().as_ref() != Some(target) || self.turn() != command.turn {
                    return Ok(PostStatus::StaleTarget);
                }
                if self.resuming.is_some() || self.plan_admission_pending {
                    return Ok(PostStatus::QueueFull);
                }
                let unknown = match &command.payload {
                    CommandPayload::ResumeUnknown(_, operation) => Some(operation.clone()),
                    _ => None,
                };
                if self.phase != "paused" && (self.phase != "cancelled" || unknown.is_none()) {
                    return Ok(PostStatus::StaleTarget);
                }
                if self.storage_failed || !self.resume_matches(unknown.as_ref()) {
                    self.reject(
                        command,
                        if self.storage_failed {
                            "journal_read_only"
                        } else {
                            "recovery_required"
                        },
                    );
                } else if self
                    .state
                    .turn
                    .as_ref()
                    .is_some_and(|t| t.resumes.contains(&command.command.0))
                {
                    self.emit(EventPayload::CommandReplayed {
                        command: command.command.clone(),
                        state: self.phase.clone(),
                    });
                } else if self
                    .state
                    .turn
                    .as_ref()
                    .is_some_and(|t| t.resumes.len() >= 4096)
                {
                    self.reject(command, "resume_id_limit");
                } else {
                    self.resuming = Some(Resume {
                        command: command.command.clone(),
                        unknown,
                        from_cancelled: self.phase == "cancelled",
                        automatic: false,
                    });
                }
            }
        }
        Ok(PostStatus::Accepted)
    }
    fn submit(&mut self, workers: &Workers, command: RuntimeCommand) -> Result<()> {
        let lead = matches!(&command.payload, CommandPayload::Submit(s) | CommandPayload::SubmitImages(s, _) | CommandPayload::SubmitWithRoles(s, _, _) | CommandPayload::Handoff(s) if s.mode.leads());
        let delegate_revision = if lead {
            if self.options.delegate.is_none() || self.options.directory.is_none() {
                self.reject_pending_submit(&command, "delegation_unavailable");
                return Ok(());
            }
            match DelegationRevision::for_new_lead(&self.state.configuration.tools) {
                Ok(revision) => revision,
                Err(error) => {
                    self.reject_pending_submit(&command, error);
                    return Ok(());
                }
            }
        } else {
            DelegationRevision::V3
        };
        if self.recovery.is_some() || self.storage_failed {
            self.reject(
                &command,
                if self.recovery.is_some() {
                    "recovery_required"
                } else {
                    "journal_read_only"
                },
            );
            return Ok(());
        }
        if matches!(&command.payload, CommandPayload::Submit(submitted) | CommandPayload::SubmitImages(submitted, _) | CommandPayload::Handoff(submitted) if submitted.mode == AgentMode::Plan)
            && !self.tools.plan_ready()
        {
            self.reject_pending_submit(&command, "terminal_workspace_busy");
            return Ok(());
        }
        if matches!(&command.payload, CommandPayload::DraftPlan(_, draft, _)
            if !draft.accepts_generation(&self.state.generation))
            || matches!(&command.payload, CommandPayload::SubmitWithRoles(_, _, roles)
                if roles.strong != self.state.generation)
        {
            self.reject_pending_submit(&command, "orchestration_generation_changed");
            return Ok(());
        }
        let (submitted, internal, images) = match command.payload {
            CommandPayload::Submit(submitted) => (submitted, false, Vec::new()),
            CommandPayload::SubmitImages(submitted, images)
            | CommandPayload::DraftPlan(submitted, _, images)
            | CommandPayload::SubmitWithRoles(submitted, images, _) => (submitted, false, images),
            CommandPayload::Handoff(submitted) => (submitted, true, Vec::new()),
            _ => return Err("submit_contract"),
        };
        self.tools.begin_turn();
        let request_number = self.state.next_request + 1;
        let request = RequestId(format!("request_{request_number}"));
        let run = format!("{}_{}", self.incarnation.0, request.0);
        let receipt = self
            .receipts
            .get_mut(&command.command.0)
            .ok_or("submit_receipt")?;
        receipt.request = request.clone();
        self.pending_receipt = Some(receipt.clone());
        let receipt = receipt.clone();
        self.activity.clear();
        self.completed_tools = 0;
        self.preview = None;
        self.diagnostic.clear();
        self.recovered_pause = false;
        self.recovery = None;
        self.turn_stop = Cancel::default();
        self.gate.reset();
        self.phase = "persisting".into();
        self.plan = None;
        self.permit = None;
        self.owned_intent = false;
        self.pending_pause = None;
        let limits = self.limits;
        let can_compact = self.options.compact.is_some();
        let keep = self.options.keep_recent_turns;
        let model_window = self.options.model_window.clone();
        self.persist(
            workers,
            Kind::Accepted,
            Box::new(move |state| {
                let image_content = (!images.is_empty())
                    .then(|| crate::provider::contracts::image::content(&submitted.text, &images))
                    .transpose()?;
                let mut next = state.request_for_input(
                    &submitted.text,
                    submitted.mode,
                    internal,
                    receipt.draft.as_ref(),
                    image_content.as_ref(),
                    delegate_revision,
                )?;
                let archived_images = next.archive_history_images()?;
                let inherited_incomplete_turn = next.input.len() != state.history.len() + 1;
                let compact = can_compact
                    && !inherited_incomplete_turn
                    && state.completed_context_turns() > keep
                    && state.compaction_prefix().is_some()
                    && state
                        .context_estimate(&next, || model_window(&next))
                        .is_some_and(|(tokens, window)| {
                            tokens as u128 * 100
                                >= window as u128 * u128::from(state.autocompact_percent)
                        });
                let mut fields = vec![
                    ("kind", Json::string("accepted")?),
                    ("command", Json::string(&receipt.command.0)?),
                    ("turn", Json::string(&receipt.turn.0)?),
                    ("request", Json::string(&request.0)?),
                    ("request_number", number(request_number)?),
                    ("text", Json::string(&receipt.text)?),
                    (
                        "mode",
                        Json::string(if receipt.mode.read_only() {
                            "plan"
                        } else {
                            "basic"
                        })?,
                    ),
                    ("operation_run", Json::string(&run)?),
                    ("next", next.save()?),
                    (
                        "compact",
                        Json::parse(if compact { "true" } else { "false" })?,
                    ),
                ];
                fields.extend(limits.tool_budget_fields()?);
                if !receipt.image_sha256.is_empty() {
                    fields.push((
                        "image_sha256",
                        Json::array(
                            receipt
                                .image_sha256
                                .iter()
                                .map(|hash| Json::string(hash))
                                .collect::<Result<Vec<_>>>()?,
                        )?,
                    ));
                }
                if let Some(originals) = crate::provider::contracts::image::originals(&images)? {
                    fields.push(("image_originals", originals));
                }
                if !archived_images.is_empty() {
                    fields.push((
                        "archived_images",
                        Json::array(
                            archived_images
                                .into_iter()
                                .map(number)
                                .collect::<Result<_>>()?,
                        )?,
                    ));
                }
                if internal {
                    fields.push(("handoff", Json::parse("true")?));
                }
                if submitted.mode == AgentMode::OrchestrationChat {
                    fields.push(("orchestration_chat", Json::parse("true")?));
                }
                if submitted.mode.leads() {
                    fields.push(("orchestration_lead", Json::parse("true")?));
                    if submitted.mode == AgentMode::LeadPlus {
                        fields.push(("orchestration_plus", Json::parse("true")?));
                        if let Some(roles) = &receipt.lead_profile {
                            fields.push(("orchestration_roles", roles.encode()?));
                        }
                    }
                }
                if let Some(draft) = receipt.draft {
                    fields.push(("draft", draft.save()?));
                }
                Json::object_with_limits(fields, crate::session::journal_v1::MAX_RECORD)
            }),
            None,
        )?;
        self.snapshot(None);
        Ok(())
    }
    fn active_delegates(&self) -> bool {
        self.options
            .delegate_scope
            .as_ref()
            .is_some_and(|scope| *scope.active.borrow() != 0)
    }
    fn advance(&mut self, workers: &Workers) -> Result<()> {
        if !self.initialized || self.storing.is_some() {
            return Ok(());
        }
        // Only explicit cancellation, shutdown or loss of durable storage closes
        // the helper scope. A provider pause belongs to the lead's request.
        if self.active_delegates()
            && (self.cancelling.is_some() || self.shutting_down || self.storage_failed)
        {
            if let Some(scope) = &self.options.delegate_scope {
                (scope.cancel)();
            }
            return Ok(());
        }
        if self.storage_failed {
            if let Some(value) = self.pending_outcome.take() {
                self.show_outcome(&value, true);
            }
            if self.tool.is_none() {
                self.release_auth(workers)?;
            }
            return Ok(());
        }
        let dismiss_followups = self
            .cancelling
            .as_ref()
            .is_some_and(|cancel| cancel.dismiss_followups);
        if dismiss_followups && let Some(command) = self.new_followups.pop_front() {
            // Cancel has already closed the dispatch gate. Finish admitting
            // previously reserved questions so the cancel record covers them.
            return self.queue_followup(workers, command);
        }
        if self.cancelling.is_some() && self.state.turn.is_some() {
            let mut fields = vec![];
            if dismiss_followups {
                let ids = self
                    .state
                    .pending_followups()
                    .map(|m| Json::string(&m.command.0))
                    .collect::<Result<Vec<_>>>()?;
                if !ids.is_empty() {
                    fields.push(("dismissed", Json::array(ids)?));
                }
            }
            return self.record(workers, Kind::Cancel, "cancel", fields);
        }
        if let Some(outcome) = self.pending_outcome.take() {
            let known = outcome.clone();
            let turn = self.turn();
            return self.persist(
                workers,
                Kind::Outcome,
                Box::new(move |_| transition(&turn, "outcome", vec![("result", outcome.save()?)])),
                Some(known),
            );
        }
        if self.phase == "cancelled"
            && self.owned_intent
            && self.tool.is_none()
            && let Some(intent) = self.state.turn.as_ref().and_then(|t| t.intent.as_ref())
        {
            self.pending_outcome = Some(not_started(intent));
            self.permit = None;
            return self.advance(workers);
        }
        if self.tool.is_none() && self.phase == "cancelled" {
            self.release_auth(workers)?;
        }
        if let Some(done) = self.deferred_completions.pop_front() {
            self.completed(workers, done)?;
            // A consumed completion can remove the last worker without
            // producing another wake (e.g. late provider success after Cancel).
            // Continue the bounded owner transition instead of parking B until
            // an unrelated frontend command happens to arrive.
            return self.advance(workers);
        }
        if !self.starting
            && let Some(command) = self.new_followups.pop_front()
        {
            return self.queue_followup(workers, command);
        }
        if self.starting {
            if !self.recovery_attempted {
                self.recovery_attempted = true;
                if !self.options.inspect_only
                    && let Some(invocation) =
                        self.state.turn.as_ref().and_then(|t| t.intent.clone())
                    && self
                        .tools
                        .policy(&invocation.name)
                        .is_some_and(|p| p.recover.is_some())
                {
                    let identity = self.identity()?;
                    workers
                        .tool
                        .as_ref()
                        .ok_or("tool_worker_closed")?
                        .try_send(ToolJob::Recover {
                            identity: identity.clone(),
                            invocation,
                            tools: self.tools.clone(),
                        })
                        .map_err(|_| "tool_queue_full")?;
                    self.tool = Some((identity, ToolTask::Recover));
                }
            }
            return Ok(());
        }
        if !self.shutting_down
            && self.closing.mode.load(Ordering::Acquire) != 2
            && let Some(command) = self.autocompact_selections.pop_front()
        {
            let CommandPayload::SetAutocompact(percent) = command.payload else {
                return Err("autocompact_selection");
            };
            return self.record(
                workers,
                Kind::AutocompactSelected,
                "autocompact_selected",
                vec![
                    ("command", Json::string(&command.command.0)?),
                    ("autocompact_percent", number(usize::from(percent))?),
                ],
            );
        }
        if !self.shutting_down
            && self.closing.mode.load(Ordering::Acquire) != 2
            && self.auth.is_none()
            && let Some(command) = self.selections.pop_front()
        {
            let CommandPayload::SetGeneration(selection) = &command.payload else {
                return Err("generation_selection");
            };
            let identity = self.identity()?;
            let stop = Cancel::default();
            workers
                .auth
                .as_ref()
                .ok_or("auth_worker_closed")?
                .try_send(AuthJob {
                    selection: Some(selection.clone()),
                    request: None,
                    identity: identity.clone(),
                    stop: stop.clone(),
                    task: AuthTask::SelectGeneration,
                })
                .map_err(|_| "auth_queue_full")?;
            self.selection_stop = Some(stop);
            self.auth = Some((identity, AuthTask::SelectGeneration, false));
            self.selecting = Some(command);
            return Ok(());
        }
        // A status observation is local. The terminal executor retains both its
        // workspace and account lease while the journal writer publishes it.
        if self.can_act()
            && self
                .tool
                .as_ref()
                .is_some_and(|(_, task)| *task == ToolTask::Execute)
            && let Some(intent) = self
                .state
                .turn
                .as_ref()
                .and_then(|turn| turn.intent.as_ref())
            && intent.name == crate::terminal_host::tools::EXEC
            && let Some(sample) = self
                .tools
                .terminal_monitor()
                .and_then(|m| m.get(&intent.operation))
            && let Some((message, status_only)) = self
                .state
                .followups
                .iter()
                .filter(|m| m.state == "queued")
                .find_map(|m| {
                    crate::terminal_host::progress::status_intent(&m.text).map(|only| (m, only))
                })
        {
            let answer = sample.answer(&message.text, intent.arguments.text_field("command")?);
            let fields = vec![
                ("command", Json::string(&message.command.0)?),
                ("observation", sample.to_json()?),
                (
                    "status_only",
                    Json::parse(if status_only { "true" } else { "false" })?,
                ),
                ("text", Json::string(&answer)?),
            ];
            return self.record(workers, Kind::SideReply, "terminal_status", fields);
        }
        // The helper is already inside its executor, so the parent provider is
        // free. Its tool-free reply can use the same worker and cancel gate.
        if self.can_act()
            && self.provider.is_none()
            && self.auth.is_none()
            && self.tool.as_ref().is_some_and(|(_, task)| *task == ToolTask::Execute)
            && self.state.turn.as_ref().is_some_and(|turn| turn.receipt.mode.leads()
                && turn.intent.as_ref().is_some_and(|intent| (intent.name == crate::tools::delegation::NAME
                    || intent.name == crate::tools::delegation::STATUS
                        && intent.arguments.field("wait").and_then(Json::boolean) == Ok(true))
                    && self.activity.iter().any(|item| matches!(item, Activity::Started(started) if started.operation.0 == intent.operation))))
            && let Some((index, message)) = self.state.followups.iter().enumerate().skip(self.side_cursor)
                .find(|(_, m)| m.state == "queued")
        {
            let command = message.command.clone();
            self.side_cursor = index + 1;
            self.side_reply = Some(command.clone());
            return self.provider(workers, ProviderTask::SideReply(command));
        }
        if self.busy() {
            return Ok(());
        }
        if self.state.pending_followups().next().is_some()
            && self.owned_intent
            && let Some(intent) = self.state.turn.as_ref().and_then(|t| t.intent.as_ref())
        {
            self.pending_outcome = Some(not_started(intent));
            self.permit = None;
            return self.advance(workers);
        }
        if let Some(resume) = self.resuming.take() {
            if !self.resume_is_current(&resume)
                || resume.automatic
                    && (self.shutting_down || self.closing.mode.load(Ordering::Acquire) == 2)
            {
                if resume.automatic {
                    self.snapshot(None);
                }
                return Ok(());
            }
            let plan_mode = self.state.turn.as_ref().is_some_and(|turn| {
                turn.receipt.mode == AgentMode::Plan && turn.receipt.draft.is_none()
            });
            if plan_mode && !self.tools.plan_ready() {
                self.emit(EventPayload::RuntimeError {
                    command: Some(resume.command),
                    diagnostic: "terminal_workspace_busy".into(),
                });
                return Ok(());
            }
            if plan_mode
                && self.plan_workspace.is_none()
                && let Some(plan) = &workers.plan
            {
                plan.try_send(PlanTarget::Resume(resume.clone()))
                    .map_err(|_| "plan_worker_queue")?;
                self.resuming = Some(resume);
                self.plan_admission_pending = true;
                return Ok(());
            }
            let mut fields = vec![("command", Json::string(&resume.command.0)?)];
            if resume.automatic {
                fields.push(("automatic", Json::parse("true")?));
            }
            if let Some(operation) = &resume.unknown {
                let turn = self.state.turn.as_ref().ok_or("runtime_turn")?;
                if let Err(code) = turn.recovery_request(&operation.0) {
                    self.emit(EventPayload::RuntimeError {
                        command: Some(resume.command),
                        diagnostic: code.into(),
                    });
                    if resume.automatic {
                        self.snapshot(None);
                    }
                    return Ok(());
                }
                fields.push(("unknown_operation", Json::string(&operation.0)?));
            } else if let Some(turn) = self.state.turn.as_ref()
                && let Some(operation) = turn.rejected_terminal_operation()
            {
                if let Err(code) = turn.terminal_recovery_request(operation) {
                    self.emit(EventPayload::RuntimeError {
                        command: Some(resume.command),
                        diagnostic: code.into(),
                    });
                    return Ok(());
                }
                fields.push(("rejected_terminal_operation", Json::string(operation)?));
            } else if let Some(operation) = self
                .state
                .turn
                .as_ref()
                .and_then(|turn| turn.observed_terminal_error())
            {
                fields.push(("observed_terminal_error", Json::string(operation)?));
            }
            if !resume.automatic
                && self
                    .state
                    .turn
                    .as_ref()
                    .is_some_and(|turn| turn.renew_tool_budget_on_resume())
            {
                fields.extend(self.limits.tool_budget_fields()?);
            }
            self.resuming = Some(resume);
            return self.record(workers, Kind::Resume, "resume", fields);
        }
        if let Some(code) = self.pending_pause.take()
            && self.phase != "cancelled"
        {
            let mut fields = vec![("diagnostic", Json::string(code)?)];
            let target = self.request();
            let sent = self
                .state
                .followups
                .iter()
                .filter(|message| {
                    message.state == "included"
                        && Some(&message.target) == target.as_ref()
                        && self.sent_followups.contains(&message.command.0)
                })
                .map(|message| Json::string(&message.command.0))
                .collect::<Result<Vec<_>>>()?;
            if !sent.is_empty() {
                fields.push(("sent_followups", Json::array(sent)?));
            }
            return self.record(workers, Kind::Pause, "pause", fields);
        }
        if !self.shutting_down
            && !self.recovered_pause
            && self.recovery.is_none()
            && self.phase != "paused"
            && self.state.pending_followups().next().is_some()
        {
            let messages = self.state.pending_followups().cloned().collect::<Vec<_>>();
            let turn = self.turn();
            self.finish_preview("discarded", false);
            return self.persist(
                workers,
                Kind::Steered,
                Box::new(move |state| {
                    let commands = Json::array(
                        messages
                            .iter()
                            .map(|m| Json::string(&m.command.0))
                            .collect::<Result<Vec<_>>>()?,
                    )?;
                    match state
                        .followup_request(&messages)
                        .and_then(|request| request.save())
                    {
                        Ok(next) => transition(
                            &turn,
                            "steered",
                            vec![("commands", commands), ("next", next)],
                        ),
                        Err("json_build_limit" | "json_structure_limit" | "request_context") => {
                            transition(&turn, "steer_rejected", vec![("commands", commands)])
                        }
                        Err(code) => Err(code),
                    }
                }),
                None,
            );
        }
        if self.available()
            && self.closing.mode.load(Ordering::Acquire) != 2
            && let Some(command) = self.queued.pop_front()
        {
            if matches!(&command.payload, CommandPayload::Submit(value) | CommandPayload::SubmitImages(value, _) | CommandPayload::Handoff(value) if value.mode == AgentMode::Plan)
                && let Some(plan) = &workers.plan
            {
                plan.try_send(PlanTarget::Submit(command))
                    .map_err(|_| "plan_worker_queue")?;
                self.plan_admission_pending = true;
                return Ok(());
            }
            return self.submit(workers, command);
        }
        if !self.can_act() {
            return Ok(());
        }
        let current = self.state.turn.as_ref().ok_or("runtime_turn")?;
        match current.stage.as_str() {
            "generating" => {
                self.phase = "generating".into();
                self.authorize(workers, AuthTask::Generate)
            }
            "compacting" => {
                self.phase = "compacting".into();
                self.authorize(workers, AuthTask::Compact)
            }
            "tools" => {
                if current.intent.is_some() {
                    if self.permit.is_some() {
                        // A nested runtime acquires its own account lease for each operation.
                        // Holding the parent's lease while waiting on it would deadlock SIWC.
                        let nested = current.receipt.mode.leads()
                            && current.intent.as_ref().is_some_and(|i| {
                                matches!(
                                    i.name.as_str(),
                                    crate::tools::delegation::NAME
                                        | crate::tools::delegation::START
                                        | crate::tools::delegation::STATUS
                                        | crate::tools::delegation::STEER
                                )
                            });
                        return self.authorize(
                            workers,
                            if nested {
                                AuthTask::ChildDispatch
                            } else {
                                AuthTask::ToolLease
                            },
                        );
                    }
                    return Ok(());
                }
                if current
                    .results
                    .iter()
                    .any(|r| r.result.effects() != Effects::KnownResult || !r.dispatched)
                {
                    self.pause("tool_failed");
                    return self.advance(workers);
                }
                if current
                    .tools_response
                    .as_ref()
                    .is_some_and(|r| current.results.len() == r.calls().len())
                {
                    match crate::session::codec_v1::next_request(
                        current
                            .tools_response
                            .as_ref()
                            .expect("matched tool response"),
                        &current.results,
                    ) {
                        Ok(_) => {}
                        Err("json_build_limit" | "json_structure_limit" | "request_context") => {
                            self.pause("request_frame_limit");
                            return self.advance(workers);
                        }
                        Err(code) => return Err(code),
                    }
                    self.plan = None;
                    return self.record(workers, Kind::Continued, "continued", vec![]);
                }
                if self
                    .plan
                    .as_ref()
                    .is_none_or(|(values, _)| values.is_empty())
                {
                    self.prepare(workers)
                } else {
                    self.authorize(workers, AuthTask::BeforeIntent)
                }
            }
            "final" => {
                if self.active_delegates() {
                    self.phase = "waiting_for_helpers".into();
                    return Ok(());
                }
                if !current.unread_helpers.is_empty()
                    || self.state.agent_writes.iter().next().is_some()
                {
                    let unread_helpers = current.unread_helpers.clone();
                    let identity = self.identity()?;
                    workers
                        .tool
                        .as_ref()
                        .ok_or("tool_worker_closed")?
                        .try_send(ToolJob::CheckFinal {
                            identity: identity.clone(),
                            writers: self.state.agent_writes.clone(),
                            unread_helpers,
                            stop: self.turn_stop.clone(),
                        })
                        .map_err(|_| "tool_queue_full")?;
                    self.tool = Some((identity, ToolTask::CheckFinal));
                    return Ok(());
                }
                self.phase = "finishing".into();
                self.record(workers, Kind::Done, "done", vec![])
            }
            _ => Ok(()),
        }
    }
    fn queue_followup(&mut self, workers: &Workers, command: RuntimeCommand) -> Result<()> {
        let CommandPayload::Steer(message) = command.payload else {
            return Err("steer_contract");
        };
        self.record(
            workers,
            Kind::Queued,
            "queued",
            vec![
                ("command", Json::string(&command.command.0)?),
                ("target", Json::string(&message.target.0)?),
                ("text", Json::string(&message.text)?),
            ],
        )
    }
    fn stored(&mut self, done: Stored) -> Result<()> {
        let Some(pending) = self.storing.as_ref() else {
            return Ok(());
        };
        if pending.identity != done.identity || pending.kind != done.kind {
            return Ok(());
        }
        let pending = self.storing.take().expect("matched store job");
        if done.rejected_frame {
            if done.kind == Kind::SideReply {
                // The question is already queued for the normal follow-up.
                return Ok(());
            }
            if done.kind != Kind::Accepted {
                if self.cancelling.is_none() {
                    self.pause("request_frame_limit");
                }
                return Ok(());
            }
            let submitted = self.pending_receipt.take().ok_or("submit_receipt")?;
            self.receipts.remove(&submitted.command.0);
            self.plan_workspace = None;
            self.phase = self
                .state
                .turn
                .as_ref()
                .map_or_else(|| "idle".into(), |turn| turn.stage.clone());
            self.emit_at(
                EventPayload::RuntimeError {
                    command: Some(submitted.command),
                    diagnostic: if submitted.image_sha256.is_empty() {
                        "request_frame_limit"
                    } else {
                        "image_request_frame_limit"
                    }
                    .into(),
                },
                submitted.turn.clone(),
                None,
            );
            if let Some(cancel) = self.cancelling.take() {
                self.emit_at(
                    EventPayload::Cancelled {
                        command: cancel.command,
                    },
                    submitted.turn,
                    None,
                );
            }
            self.snapshot(None);
            return Ok(());
        }
        let receipt = match done.result {
            Ok(receipt) => receipt,
            Err(code) => {
                if let Some(outcome) = done.known.or(pending.known) {
                    self.show_outcome(&outcome, true);
                }
                if done.kind != Kind::Accepted {
                    self.pending_receipt = None;
                }
                self.fail(code);
                return Ok(());
            }
        };
        self.state = done.state;
        if let Some(turn) = &self.state.turn {
            self.receipts
                .insert(turn.receipt.command.0.clone(), turn.receipt.clone());
        }
        self.pending_receipt = None;
        match done.kind {
            Kind::SideReply => self.snapshot(None),
            Kind::Queued => {
                let command: CommandId = receipt.event().text_field("command")?.into();
                self.control_commands.remove(&command.0);
                if let Some(reply) = self.control_replies.remove(&command.0) {
                    let _ = reply.send(Ok(PostStatus::Accepted));
                }
                self.emit(EventPayload::FollowupQueued { command });
                self.snapshot(None);
            }
            Kind::Steered => {
                if receipt.event().text_field("kind")? == "steer_rejected" {
                    self.emit(EventPayload::RuntimeError {
                        command: None,
                        diagnostic: "followup_frame_limit".into(),
                    });
                    self.snapshot(None);
                    return Ok(());
                }
                self.turn_stop = Cancel::default();
                self.gate.reset();
                self.resume_epoch += 1;
                self.plan = None;
                self.permit = None;
                self.pending_pause = None;
                self.diagnostic.clear();
                self.phase = "generating".into();
                let commands = receipt
                    .event()
                    .field("commands")?
                    .elements()?
                    .iter()
                    .map(|id| Ok(CommandId(id.text()?.into())))
                    .collect::<Result<Vec<_>>>()?;
                self.emit(EventPayload::FollowupIncluded { commands });
                self.snapshot(None);
            }
            Kind::AutocompactSelected => {
                let command: CommandId = receipt.event().text_field("command")?.into();
                self.control_commands.remove(&command.0);
                if let Some(reply) = self.control_replies.remove(&command.0) {
                    let _ = reply.send(Ok(PostStatus::Accepted));
                }
                self.emit(EventPayload::AutocompactSelected {
                    command,
                    percent: self.state.autocompact_percent,
                });
                self.snapshot(None);
            }
            Kind::GenerationSelected => {
                let command: CommandId = receipt.event().text_field("command")?.into();
                self.control_commands.remove(&command.0);
                if let Some(reply) = self.control_replies.remove(&command.0) {
                    let _ = reply.send(Ok(PostStatus::Accepted));
                }
                self.emit(EventPayload::GenerationSelected {
                    command,
                    selection: self.state.generation.clone(),
                });
                self.snapshot(None);
            }
            Kind::Accepted => {
                if self.phase != "cancelled" {
                    self.phase = self
                        .state
                        .turn
                        .as_ref()
                        .ok_or("runtime_turn")?
                        .stage
                        .clone();
                }
                self.emit(EventPayload::CommandAccepted {
                    command: self
                        .state
                        .turn
                        .as_ref()
                        .ok_or("runtime_turn")?
                        .receipt
                        .command
                        .clone(),
                    request: self.request(),
                });
            }
            Kind::Intent => {
                self.owned_intent = true;
                self.permit = Some(receipt.intent()?);
            }
            Kind::Outcome => {
                self.owned_intent = false;
                self.permit = None;
                let automatic = self.automatic_terminal_resume();
                if !self.starting {
                    let result = self
                        .state
                        .turn
                        .as_ref()
                        .and_then(|t| t.results.last())
                        .ok_or("runtime_outcome")?
                        .clone();
                    self.show_outcome(&result, automatic.is_none());
                }
                self.recovery = self
                    .state
                    .unknown_operation()
                    .map(|id| OperationId(id.into()));
                if self.recovery.is_some() {
                    if self.phase != "cancelled" {
                        self.phase = "paused".into();
                    }
                    if let Some(resume) = automatic {
                        self.resuming = Some(resume);
                    } else {
                        self.snapshot(None);
                    }
                }
            }
            Kind::Done => {
                self.plan_workspace = None;
                self.phase = "completed".into();
                self.finish_preview("committed", true);
                if let Some(response) = self.state.turn.as_ref().and_then(|t| t.response.as_ref()) {
                    let text = display_response(response)?;
                    if !text.is_empty() {
                        self.emit(EventPayload::TextDelta { text });
                    }
                }
                self.emit(EventPayload::Done);
                self.snapshot(None);
            }
            Kind::Pause => {
                if receipt.event().has("agent_write") {
                    self.recovery = self
                        .state
                        .unknown_operation()
                        .map(|op| OperationId(op.to_owned()));
                }
                self.plan_workspace = None;
                self.phase = "paused".into();
                self.diagnostic = self
                    .state
                    .turn
                    .as_ref()
                    .ok_or("runtime_turn")?
                    .pause_diagnostic()
                    .to_owned();
                self.emit(EventPayload::RuntimeError {
                    command: self
                        .pending_receipt
                        .as_ref()
                        .map(|r| r.command.clone())
                        .or_else(|| self.state.turn.as_ref().map(|t| t.receipt.command.clone())),
                    diagnostic: self.diagnostic.clone(),
                });
                self.snapshot(None);
            }
            Kind::Cancel => {
                self.plan_workspace = None;
                self.phase = "cancelled".into();
                if let Some(cancel) = self.cancelling.take() {
                    if cancel.dismiss_followups {
                        self.recovered_pause = false;
                    }
                    self.emit(EventPayload::Cancelled {
                        command: cancel.command,
                    });
                }
                self.snapshot(None);
            }
            Kind::Resume => {
                self.recovered_pause = false;
                self.recovery = None;
                if self
                    .resuming
                    .as_ref()
                    .is_some_and(|resume| resume.unknown.is_some())
                {
                    self.owned_intent = false;
                    self.permit = None;
                }
                self.resume_epoch += 1;
                self.turn_stop = Cancel::default();
                self.gate.reset();
                self.plan = None;
                self.pending_pause = None;
                self.diagnostic.clear();
                self.phase = self
                    .state
                    .turn
                    .as_ref()
                    .ok_or("runtime_turn")?
                    .stage
                    .clone();
                if let Some(resume) = self.resuming.take() {
                    if resume.automatic {
                        self.snapshot(None);
                    } else {
                        self.emit(EventPayload::CommandAccepted {
                            command: resume.command,
                            request: self.request(),
                        });
                    }
                }
            }
            Kind::Response
                if self
                    .state
                    .turn
                    .as_ref()
                    .is_some_and(|turn| turn.stage == "tools") =>
            {
                self.finish_preview("committed", false);
            }
            Kind::Response | Kind::RejectBatch | Kind::Continued | Kind::Compacted => {}
        }
        Ok(())
    }
    fn completed(&mut self, workers: &Workers, done: Completion) -> Result<()> {
        if self.storing.is_some()
            && matches!(
                &done,
                Completion::Provider { .. }
                    | Completion::Tool {
                        result: Ok(ToolValue::InvalidArguments { .. }),
                        ..
                    }
                    | Completion::Plan { .. }
                    | Completion::Auth {
                        task: AuthTask::BeforeIntent | AuthTask::SelectGeneration,
                        ..
                    }
            )
        {
            if self.deferred_completions.len() >= 3 {
                return Err("runtime_completion_limit");
            }
            self.deferred_completions.push_back(done);
            return Ok(());
        }
        // A biased select is only priority at poll time. Started can be sent
        // after that poll but before Completion becomes ready. Every executor
        // sends Started before its completion, so consume it while the exact
        // active tool identity is still owned here.
        if matches!(done, Completion::Tool { .. }) {
            self.drain_started();
        }
        match done {
            Completion::Plan { target, result } => {
                self.plan_admission_pending = false;
                if self.shutting_down
                    || self.storage_failed
                    || self.closing.mode.load(Ordering::Acquire) == 2
                {
                    return Ok(());
                }
                match (target, result) {
                    (PlanTarget::Submit(command), Ok(lease)) => {
                        if self.tools.plan_ready() {
                            self.plan_workspace = Some(lease);
                            self.submit(workers, command)?;
                        } else {
                            self.reject_pending_submit(&command, "terminal_workspace_busy");
                        }
                    }
                    (PlanTarget::Submit(command), Err(code)) => {
                        self.reject_pending_submit(&command, code)
                    }
                    (PlanTarget::Resume(resume), result) => {
                        if self
                            .resuming
                            .as_ref()
                            .is_some_and(|pending| pending.command == resume.command)
                        {
                            if !self.resume_is_current(&resume) {
                                self.resuming = None;
                            } else {
                                match result {
                                    Ok(lease) if self.tools.plan_ready() => {
                                        self.plan_workspace = Some(lease)
                                    }
                                    result => {
                                        let code =
                                            result.err().unwrap_or("terminal_workspace_busy");
                                        self.resuming = None;
                                        self.emit(EventPayload::RuntimeError {
                                            command: Some(resume.command),
                                            diagnostic: code.into(),
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Completion::Stored(value) => self.stored(value)?,
            Completion::Provider { identity, result } => {
                if self.provider.as_ref() != Some(&identity) {
                    return Ok(());
                }
                self.observe_provider_send();
                self.provider_activity = None;
                self.provider = None;
                let side = self.side_reply.take();
                if !self.can_act() {
                    self.snapshot(None);
                    return Ok(());
                }
                if let Some(command) = side {
                    // If generation failed, the ordinary queued question still
                    // reaches the parent as soon as the tool outcome is known.
                    if let Ok(ProviderValue::Response(response)) = result {
                        let turn = self.turn();
                        return self.persist(
                            workers,
                            Kind::SideReply,
                            Box::new(move |_| {
                                transition(
                                    &turn,
                                    "side_reply",
                                    vec![
                                        ("command", Json::string(&command.0)?),
                                        ("response", save_response(&response)?),
                                    ],
                                )
                            }),
                            None,
                        );
                    }
                    return Ok(());
                }
                match result {
                    Err(code) => self.pause(code),
                    Ok(ProviderValue::Response(response)) => {
                        let current = self.state.turn.as_ref().ok_or("runtime_turn")?;
                        if response.calls().is_empty()
                            && current.receipt.draft.is_some()
                            && current.receipt.mode == AgentMode::Plan
                            && !response.orchestration_plan()?.is_read_only()
                        {
                            self.pause("plan_mode_read_only");
                            return Ok(());
                        }
                        if let Some(reason) = current.tool_budget_pause(response.calls().len()) {
                            self.pause(reason);
                            return Ok(());
                        }
                        let turn = self.turn();
                        self.persist(
                            workers,
                            Kind::Response,
                            Box::new(move |_| {
                                transition(
                                    &turn,
                                    "response",
                                    vec![("response", save_response(&response)?)],
                                )
                            }),
                            None,
                        )?;
                    }
                    Ok(ProviderValue::ActiveContext { window, summary }) => {
                        let mut fields = vec![("context_window", number(window)?)];
                        if let Some(summary) = summary {
                            fields.push(("summary", summary));
                        }
                        self.record(workers, Kind::Compacted, "active_context_reduced", fields)?;
                    }
                    Ok(ProviderValue::Compacted(value)) => {
                        let turn = self.turn();
                        self.persist(
                            workers,
                            Kind::Compacted,
                            Box::new(move |_| {
                                transition(
                                    &turn,
                                    "compacted",
                                    vec![(
                                        "compaction",
                                        Json::object_with_limits(
                                            vec![
                                                ("request", value.request().save()?),
                                                ("native", value.native().clone()),
                                            ],
                                            crate::session::journal_v1::MAX_RECORD,
                                        )?,
                                    )],
                                )
                            }),
                            None,
                        )?;
                    }
                }
            }
            Completion::Tool { identity, result } => {
                let Some((active, task)) = &self.tool else {
                    return Ok(());
                };
                if active != &identity {
                    return Ok(());
                }
                let task = *task;
                self.tool = None;
                match result {
                    Ok(ToolValue::FinalChecked(blocked, reports)) => {
                        if self.can_act()
                            && self
                                .state
                                .turn
                                .as_ref()
                                .is_some_and(|turn| turn.stage == "final")
                            && self.new_followups.is_empty()
                            && self.state.pending_followups().next().is_none()
                        {
                            if let Some(blocked) = blocked {
                                self.finish_preview("discarded", false);
                                if blocked.effects() == Effects::Unknown {
                                    let detail = Json::parse(
                                        std::str::from_utf8(blocked.output())
                                            .map_err(|_| "delegate_receipt")?,
                                    )?;
                                    self.record(
                                        workers,
                                        Kind::Pause,
                                        "pause",
                                        vec![
                                            (
                                                "diagnostic",
                                                Json::string("delegate_effect_unknown")?,
                                            ),
                                            ("agent_write", detail),
                                        ],
                                    )?;
                                } else {
                                    self.pause("agent_still_writing");
                                }
                            } else if !reports.is_empty() {
                                self.finish_preview("discarded", false);
                                self.record(
                                    workers,
                                    Kind::Continued,
                                    "helper_reports",
                                    vec![("reports", Json::array(reports)?)],
                                )?;
                            } else {
                                self.phase = "finishing".into();
                                self.record(workers, Kind::Done, "done", vec![])?;
                            }
                        }
                    }
                    Ok(ToolValue::Outcome(value)) => {
                        if self.lease_stop.as_ref().is_some_and(Cancel::cancelled)
                            && !self.turn_stop.cancelled()
                        {
                            self.pending_pause = Some("auth_required");
                        }
                        self.pending_outcome = Some(value);
                        self.release_auth(workers)?;
                    }
                    Ok(ToolValue::Recovered(value)) => {
                        if let Some(value) = value {
                            self.pending_outcome = Some(value);
                        }
                    }
                    Ok(ToolValue::InvalidArguments {
                        response_id,
                        call_id,
                        message,
                    }) => {
                        self.plan = None;
                        if self.can_act() {
                            self.record(
                                workers,
                                Kind::RejectBatch,
                                "tool_batch_rejected",
                                vec![
                                    ("response_id", Json::string(&response_id)?),
                                    ("call_id", Json::string(&call_id)?),
                                    ("message", Json::string(&message)?),
                                ],
                            )?;
                        }
                    }
                    Ok(ToolValue::Plan(values)) => {
                        if self.can_act() {
                            self.plan.as_mut().ok_or("runtime_plan")?.0 = values;
                            self.finish_preview("committed", true);
                        } else {
                            self.plan = None;
                        }
                    }
                    Err(code) => {
                        if task == ToolTask::Recover {
                            self.diagnostic = "operation_recovery_failed".into();
                        } else if self.can_act() {
                            self.pause(code);
                        }
                    }
                }
                self.snapshot(None);
            }
            Completion::Auth {
                identity,
                task,
                result,
            } => {
                if !self
                    .auth
                    .as_ref()
                    .is_some_and(|(active, kind, _)| active == &identity && *kind == task)
                {
                    return Ok(());
                }
                let holding = task == AuthTask::ToolLease && result.is_ok();
                if holding {
                    self.auth.as_mut().expect("matched auth").2 = true;
                    self.release_sent = false;
                } else {
                    self.auth = None;
                }
                if task == AuthTask::SelectGeneration {
                    self.selection_stop = None;
                    let command = self.selecting.take().ok_or("generation_selection")?;
                    if self.shutting_down || self.storage_failed {
                        self.control_commands.remove(&command.command.0);
                        if let Some(reply) = self.control_replies.remove(&command.command.0) {
                            let _ = reply.send(if self.storage_failed {
                                Err("journal_read_only")
                            } else {
                                Ok(PostStatus::Closed)
                            });
                        }
                        return Ok(());
                    }
                    match result {
                        Err(code) => {
                            self.control_commands.remove(&command.command.0);
                            if let Some(reply) = self.control_replies.remove(&command.command.0) {
                                let _ = reply.send(Err(code));
                            }
                            self.reject(&command, code);
                        }
                        Ok(_) => {
                            let CommandPayload::SetGeneration(selection) = command.payload else {
                                return Err("generation_selection");
                            };
                            self.record(
                                workers,
                                Kind::GenerationSelected,
                                "generation_selected",
                                vec![
                                    ("command", Json::string(&command.command.0)?),
                                    ("model", Json::string(&selection.model)?),
                                    (
                                        "effort",
                                        selection.effort.as_ref().map_or_else(
                                            || Json::parse("null"),
                                            |value| Json::string(value),
                                        )?,
                                    ),
                                ],
                            )?;
                        }
                    }
                    return Ok(());
                }
                if !self.can_act() {
                    if holding {
                        self.release_auth(workers)?;
                    }
                    self.snapshot(None);
                    return Ok(());
                }
                match result {
                    Err(code) => {
                        if matches!(task, AuthTask::ToolLease | AuthTask::ChildDispatch)
                            && let Some(intent) =
                                self.state.turn.as_ref().and_then(|t| t.intent.as_ref())
                        {
                            self.pending_outcome = Some(not_started(intent));
                        }
                        self.pause(code);
                    }
                    Ok(stop) => match task {
                        AuthTask::SelectGeneration => unreachable!("selection handled above"),
                        AuthTask::Generate => {
                            if self.state.pending_followups().next().is_none() {
                                self.provider(workers, ProviderTask::Generate)?;
                            }
                        }
                        AuthTask::Compact => self.provider(workers, ProviderTask::Compact)?,
                        AuthTask::BeforeIntent => {
                            if self.state.pending_followups().next().is_some() {
                                return Ok(());
                            }
                            let current = self.state.turn.as_ref().ok_or("runtime_turn")?;
                            let invocation = self
                                .plan
                                .as_ref()
                                .and_then(|(p, _)| p.get(current.results.len()))
                                .ok_or("runtime_plan")?
                                .clone();
                            self.record(
                                workers,
                                Kind::Intent,
                                "intent",
                                vec![("invocation", invocation.save()?)],
                            )?;
                        }
                        AuthTask::ToolLease | AuthTask::ChildDispatch => {
                            if stop.cancelled() || self.state.pending_followups().next().is_some() {
                                let intent = self
                                    .state
                                    .turn
                                    .as_ref()
                                    .and_then(|t| t.intent.as_ref())
                                    .ok_or("runtime_intent")?;
                                self.pending_outcome = Some(not_started(intent));
                                if stop.cancelled() {
                                    self.pause("auth_required");
                                }
                                self.release_auth(workers)?;
                            } else {
                                self.execute(workers, stop)?;
                            }
                        }
                    },
                }
            }
            Completion::AuthReleased { identity, result } => {
                if self
                    .auth
                    .as_ref()
                    .is_some_and(|(active, _, holding)| active == &identity && *holding)
                {
                    self.auth = None;
                    self.release_sent = false;
                    self.lease_stop = None;
                    if let Err(code) = result {
                        self.fail(code);
                    }
                    self.snapshot(None);
                }
            }
        }
        Ok(())
    }
    fn finish_start(&mut self, status: &watch::Sender<Option<Result<()>>>) {
        if self.initialized
            && self.starting
            && (self.recovery_attempted || self.storage_failed)
            && self.tool.is_none()
            && self.storing.is_none()
            && self.pending_outcome.is_none()
        {
            self.starting = false;
            self.activity.clear();
            self.completed_tools = 0;
            if let Some(turn) = &self.state.turn {
                let dispatched = turn
                    .previous_results
                    .iter()
                    .chain(&turn.results)
                    .filter(|result| result.dispatched);
                self.completed_tools = dispatched
                    .clone()
                    .filter(|result| result.result.effects() == Effects::KnownResult)
                    .count();
                for result in dispatched.rev().take(RECENT_TOOL_ACTIVITY) {
                    self.activity.push(Activity::Finished(Finished {
                        operation: OperationId(result.result.operation_id().into()),
                        call_id: result.result.call_id().into(),
                        execution: result.result.execution(),
                        effects: result.result.effects(),
                        output: Arc::new(result.result.output().into()),
                    }));
                }
                self.activity.reverse();
            }
            self.recovery = self
                .state
                .unknown_operation()
                .map(|id| OperationId(id.into()));
            status.send_replace(Some(Ok(())));
            self.snapshot(None);
        }
    }
    fn started(&mut self, identity: Identity, value: Started) {
        if self
            .tool
            .as_ref()
            .is_some_and(|(active, task)| active == &identity && *task == ToolTask::Execute)
        {
            if value.name == crate::terminal_host::tools::EXEC
                && let Some(monitor) = self.tools.terminal_monitor()
            {
                monitor.dispatched(&value.operation.0);
            }
            Activity::Started(value.clone()).record(&mut self.activity, &mut self.completed_tools);
            self.emit(EventPayload::ToolStarted(value));
        }
    }
    fn drain_started(&mut self) {
        while let Ok((identity, value)) = self.starts.try_recv() {
            self.started(identity, value);
        }
    }
    pub async fn run(
        mut self,
        mut boot: oneshot::Receiver<Result<Ready>>,
        workers: &Workers,
        status: &watch::Sender<Option<Result<()>>>,
    ) -> Result<()> {
        loop {
            if self.closing.mode.load(Ordering::Acquire) == 2 && !self.shutting_down {
                self.shutting_down = true;
                if let Some(stop) = &self.selection_stop {
                    stop.cancel();
                }
                // Commands not yet assigned to a journal write have no durable
                // admission. Release their callers; never start a new catalog
                // validation while shutting down.
                for command in self
                    .new_followups
                    .drain(..)
                    .chain(self.selections.drain(..))
                    .chain(self.autocompact_selections.drain(..))
                {
                    self.control_commands.remove(&command.command.0);
                    if let Some(reply) = self.control_replies.remove(&command.command.0) {
                        let _ = reply.send(Ok(PostStatus::Closed));
                    }
                }
                self.queued.clear();
                if self.can_cancel() && !self.park_on_shutdown() {
                    self.cancel("shutdown".into());
                } else {
                    self.gate.cancel();
                    self.turn_stop.cancel();
                }
            }
            if let Err(code) = self.advance(workers)
                && (code != "dispatch_cancelled" || self.closing.mode.load(Ordering::Acquire) != 2)
            {
                self.fail(code);
            }
            self.finish_start(status);
            // A shutdown can race the last dispatch check in advance(). The
            // owner must close any unexecuted durable intent before exiting.
            let closing_mode = self.closing.mode.load(Ordering::Acquire);
            if closing_mode == 2 && !self.shutting_down {
                continue;
            }
            if self.initialized
                && closing_mode > 0
                && !self.active_delegates()
                && !self.busy()
                && self.pending_outcome.is_none()
                && !(self.available() && !self.queued.is_empty() && !self.shutting_down)
            {
                break;
            }
            enum Action {
                Boot(std::result::Result<Result<Ready>, oneshot::error::RecvError>),
                Command(Option<Envelope>),
                Child(Option<ChildQuery>),
                Start(Option<(Identity, Started)>),
                Complete(Option<Completion>),
                ProviderActivity,
                Preview(std::result::Result<(), watch::error::RecvError>),
                Wake,
            }
            let action = tokio::select! {biased;
                value=self.starts.recv()=>Action::Start(value),
                value=self.mail.cancel.recv()=>Action::Command(value),
                _=self.closing.wake.notified()=>Action::Wake,
                _=async {
                    match self.options.delegate_scope.as_mut() {
                        Some(scope) => { let _ = scope.active.changed().await; }
                        None => std::future::pending::<()>().await,
                    }
                }=>Action::Wake,
                value=&mut boot,if !self.initialized=>Action::Boot(value),
                value=self.done.recv()=>Action::Complete(value),
                value=self.mail.snapshot.recv()=>Action::Command(value),
                value=self.mail.child.recv()=>Action::Child(value),
                value=self.mail.transcript.recv()=>Action::Command(value),
                value=self.mail.resume.recv()=>Action::Command(value),
                value=self.mail.submits.recv()=>Action::Command(value),
                _=async {
                    match self.provider_activity.as_mut() {
                        Some(activity) if activity.has_changed().is_ok() => { let _ = activity.changed().await; }
                        _ => std::future::pending::<()>().await,
                    }
                }=>Action::ProviderActivity,
                value=self.previews.changed()=>Action::Preview(value),
            };
            let result = match action {
                Action::Boot(value) => match value.unwrap_or(Err("journal_worker_closed")) {
                    Ok(ready) => {
                        if ready.state.submits.len() > self.limits.submit_ids {
                            status.send_replace(Some(Err("session_command_limit")));
                            return Err("session_command_limit");
                        }
                        self.state = ready.state;
                        self.journal_identity = ready.journal_identity;
                        self.diagnostic = ready.diagnostic.into();
                        self.storage_failed = !ready.diagnostic.is_empty();
                        self.recovered_pause = ready.requires_resume;
                        if self.diagnostic.is_empty() && ready.requires_resume {
                            self.diagnostic = self
                                .state
                                .turn
                                .as_ref()
                                .map(|turn| turn.pause_diagnostic())
                                .filter(|code| crate::provider::contracts::valid_id(code))
                                .unwrap_or("session_interrupted")
                                .to_owned();
                        }
                        self.receipts = self.state.submits.clone();
                        self.recovery = self
                            .state
                            .unknown_operation()
                            .map(|id| OperationId(id.into()));
                        self.phase = if self.storage_failed || ready.requires_resume {
                            "paused".into()
                        } else {
                            self.state
                                .turn
                                .as_ref()
                                .map_or_else(|| "idle".into(), |t| t.stage.clone())
                        };
                        if self.state.turn.is_some() {
                            self.gate.reset();
                        }
                        self.initialized = true;
                        Ok(())
                    }
                    Err(code) => {
                        status.send_replace(Some(Err(code)));
                        return Err(code);
                    }
                },
                Action::Command(Some(value)) => self.admit(value),
                Action::Command(None) => Err("runtime_mailbox_closed"),
                Action::Child(Some(ChildQuery::Assignment { target, reply })) => {
                    let value = if self.request().as_ref() == Some(&target) && !self.storage_failed
                    {
                        AssignmentView::from_state(&self.state).map(|mut view| {
                            for m in &mut view.followups {
                                if m.state == "included"
                                    && self.sent_followups.contains(&m.command.0)
                                {
                                    Arc::make_mut(m).state = "delivered".into();
                                }
                            }
                            // An actively owned intent is still in flight. Recovery can be required
                            // only after the owner has lost or received an unknown effect.
                            view.unknown_operation = self.recovery.as_ref().map(|op| op.0.clone());
                            view
                        })
                    } else {
                        Err("agent_assignment_unavailable")
                    };
                    let _ = reply.send(value);
                    Ok(())
                }
                Action::Child(Some(ChildQuery::Attempt(lookup))) => {
                    let result = self.child_attempt(&lookup);
                    let _ = lookup.reply.send(result);
                    Ok(())
                }
                Action::Child(None) => Err("runtime_mailbox_closed"),
                Action::Start(Some((identity, value))) => {
                    self.started(identity, value);
                    Ok(())
                }
                Action::Start(None) => Err("tool_worker_closed"),
                Action::ProviderActivity => {
                    self.observe_provider_send();
                    Ok(())
                }
                Action::Complete(Some(value)) => self.completed(workers, value),
                Action::Complete(None) => Err("runtime_workers_closed"),
                Action::Preview(Ok(())) => {
                    let value = self.previews.borrow_and_update().clone();
                    if let Some(update) = value
                        && self.provider.as_ref() == Some(&update.identity)
                        && self.can_act()
                        && let Some(preview) = &mut self.preview
                        && preview.generation == update.generation
                        && preview.state == "preview"
                    {
                        if update.text.len() > 64 * 1024 || !update.text.starts_with(&preview.text)
                        {
                            self.pause("preview_prefix_conflict");
                        } else if update.text != preview.text {
                            preview.text = update.text.clone();
                            let value = preview.clone();
                            self.emit(EventPayload::Preview(value));
                        }
                    }
                    Ok(())
                }
                Action::Preview(Err(_)) => Err("provider_worker_closed"),
                Action::Wake => Ok(()),
            };
            if let Err(code) = result
                && (code != "dispatch_cancelled" || self.closing.mode.load(Ordering::Acquire) != 2)
            {
                self.fail(code);
            }
        }
        Ok(())
    }
}
impl Drop for Owner {
    fn drop(&mut self) {
        if let Some(stop) = &self.selection_stop {
            stop.cancel();
        }
        self.gate.cancel();
        self.turn_stop.cancel();
    }
}

#[cfg(test)]
#[test]
fn child_receipts_preserve_scoped_read_evidence_and_omit_command_output() {
    use crate::{
        provider::replay::{Execution, ToolResult},
        session::transcript::ToolPhase,
    };

    let saved = SavedResult {
        result: ToolResult::new(
            "fixture-operation".into(),
            "fixture-call".into(),
            "a".repeat(300),
            Execution::Succeeded,
            Effects::KnownResult,
        ),
        dispatched: true,
    };
    let mut detail = ToolDetail {
        operation: "fixture-operation".into(),
        name: "read_file".into(),
        call: "fixture-call".into(),
        purpose: "Fixture read".into(),
        target: "fixture.txt".into(),
        phase: ToolPhase::Prepared,
        content_start: 0,
        continued: false,
        last_chunk: true,
    };
    let read = child_tool_receipt(&saved, Some(&detail));
    assert_eq!(read.operation, "fixture-operation");
    assert_eq!(read.target, "fixture.txt");
    assert_eq!(read.execution, "Succeeded");
    assert_eq!(read.effects, "KnownResult");
    assert_eq!(read.output_excerpt.len(), 200);
    detail.name = "run_command".into();
    let shell = child_tool_receipt(&saved, Some(&detail));
    assert_eq!(shell.output_bytes, 300);
    assert!(shell.output_excerpt.is_empty());
    assert!(shell.target.is_empty());
}

#[cfg(test)]
#[tokio::test(flavor = "current_thread")]
async fn native_draft_keeps_compacted_context_and_cancels_with_submit_queue_full() {
    use crate::{
        frontend::{app, offline},
        provider::{
            contracts::PlanDraft,
            request::{Epoch, Request},
            structured::FinalFormat,
        },
    };
    use std::time::Duration;

    let tools = app::pure_tools().unwrap();
    let configuration = Request::new(
        app::binding(),
        Epoch {
            id: "test".into(),
            instructions: "test".into(),
            exact_state: Json::parse("{}").unwrap(),
        },
        tools.advertisement().clone(),
        vec![],
    )
    .unwrap();
    let (observed, mut drafts) = mpsc::unbounded_channel();
    let attempts = std::sync::atomic::AtomicUsize::new(0);
    let generate: Generate = Arc::new(move |request, stop, _| {
        if request.final_format().is_some() {
            observed.send(request.clone()).unwrap();
            if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err("fixture_draft_retry");
            }
            while !stop.cancelled() {
                stop.wait(Duration::from_millis(10));
            }
            return Err("fixture_draft_cancelled");
        }
        offline::generate(request, stop)
    });
    let mut runtime = Runtime::new(
        "draft_test".into(),
        configuration,
        tools,
        generate,
        Limits {
            commands: 1,
            ..Limits::default()
        },
        Options {
            compact: Some(Arc::new(offline::compact_retained)),
            model_window: Arc::new(|_| Some(100_000)),
            keep_recent_turns: 2,
            autocompact_percent: Some(100),
            plan_guard: Some(Arc::new(|| Err("fixture_busy_workspace"))),
            ..Options::default()
        },
    )
    .unwrap();
    runtime.ready().await.unwrap();
    let handle = runtime.handle();
    let command = |id: &str, payload| RuntimeCommand {
        schema_version: 1,
        session: handle.session().clone(),
        incarnation: handle.incarnation().clone(),
        turn: id.into(),
        command: id.into(),
        payload,
    };
    let for_draft = |id: &str, payload| RuntimeCommand {
        turn: "planner".into(),
        ..command(id, payload)
    };
    let next = |stage: &'static str| {
        let handle = &handle;
        async move {
            let event = tokio::time::timeout(Duration::from_secs(3), handle.next_event())
                .await
                .unwrap_or_else(|_| panic!("no event while {stage}"))
                .unwrap();
            if let EventPayload::RuntimeError { diagnostic, .. } = &event.payload {
                assert_eq!(diagnostic, "fixture_draft_retry", "error while {stage}");
            }
            event
        }
    };
    let done = |id: &'static str| async move {
        loop {
            let event = next(id).await;
            if event.turn.0 == id && matches!(event.payload, EventPayload::Done) {
                break;
            }
        }
    };
    let basic = |text: &str| {
        CommandPayload::Submit(Submit {
            text: text.into(),
            mode: AgentMode::Basic,
        })
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        let earliest = format!("prior-{}", "context ".repeat(1700));
        for (id, text) in [
            ("early", earliest.as_str()),
            ("later", "retained exact text"),
            ("latest", "most recent turn"),
        ] {
            assert_eq!(
                handle.post(command(id, basic(text))).await.unwrap(),
                PostStatus::Accepted
            );
            done(id).await;
        }
        assert_eq!(
            handle
                .post(command(
                    "compact_threshold",
                    CommandPayload::SetAutocompact(1)
                ))
                .await
                .unwrap(),
            PostStatus::Accepted
        );
        let draft = CommandPayload::DraftPlan(
            Submit {
                text: "revise our plan".into(),
                mode: AgentMode::Plan,
            },
            Box::new(PlanDraft {
                instructions: "Draft a read-only plan.".into(),
                format: FinalFormat::OrchestrationPlanWithReadFolder,
                previous_prompt: None,
                skill: None,
                profile: None,
                read_skill_context: false,
            }),
            Vec::new(),
        );
        assert_eq!(
            handle.post(command("planner", draft)).await.unwrap(),
            PostStatus::Accepted
        );
        let request = loop {
            let event = next("accepting the draft").await;
            if let EventPayload::CommandAccepted {
                command,
                request: Some(request),
            } = event.payload
                && command.0 == "planner"
            {
                break request;
            }
        };
        let input = loop {
            tokio::select! {
                biased;
                input = drafts.recv() => break input.unwrap(),
                _ = next("compacting and generating the draft") => {}
            }
        };
        assert!(input.tools.descriptors.is_empty());
        assert_eq!(
            input.input.last().unwrap().text_field("content"),
            Ok("revise our plan")
        );
        assert!(
            input
                .input
                .iter()
                .any(|item| item.text_field("content") == Ok("retained exact text"))
        );
        assert!(input.input.iter().any(|item| {
            item.dump()
                .contains("Earlier fixture turns were summarized.")
        }));
        assert!(
            !input
                .input
                .iter()
                .any(|item| item.text_field("content") == Ok(earliest.as_str()))
        );

        loop {
            let event = next("waiting for the synthetic pause").await;
            if matches!(event.payload, EventPayload::RuntimeError { diagnostic, .. }
                if diagnostic == "fixture_draft_retry")
            {
                break;
            }
        }
        assert_eq!(
            handle
                .post(for_draft(
                    "resume_draft",
                    CommandPayload::Resume(request.clone())
                ))
                .await
                .unwrap(),
            PostStatus::Accepted
        );
        let resumed = loop {
            tokio::select! {
                biased;
                input = drafts.recv() => break input.unwrap(),
                _ = next("resuming the draft") => {}
            }
        };
        assert_eq!(resumed.save().unwrap(), input.save().unwrap());
        assert_eq!(
            handle
                .post(command("waiting", basic("queued Work")))
                .await
                .unwrap(),
            PostStatus::Accepted
        );
        assert_eq!(
            handle
                .post(command("overflow", basic("must stay out")))
                .await
                .unwrap(),
            PostStatus::QueueFull
        );
        assert_eq!(
            handle
                .post(for_draft(
                    "cancel_draft",
                    CommandPayload::Cancel(request.clone())
                ))
                .await
                .unwrap(),
            PostStatus::Accepted
        );
        loop {
            let event = next("cancelling the draft").await;
            if matches!(event.payload, EventPayload::Cancelled { .. }) {
                assert_eq!(event.turn.0, "planner");
                assert_eq!(event.request, Some(request));
                break;
            }
        }
        done("waiting").await;
    })
    .await
    .expect("native draft, compaction and cancellation completed");
    runtime.shutdown().await.unwrap();
}
