//! The owner of an approved plan and its durable child dispatch decisions.
use super::{
    journal::{Journal, Result},
    plan::{Access, Plan, Progress, Step},
    profile::RoleProfile,
};
use crate::{
    protocol::{json::Json, legacy_json_v1::sha256},
    provider::{
        contracts::valid_id,
        native,
        structured::{ChildResult, ChildStatus},
    },
    runtime::{
        AgentMode, Cancel, ChildAttempt, ChildAttemptState, ChildToolEvidence, CommandId,
        CommandPayload, DirectoryIdentity, Handle, PostStatus, RuntimeCommand,
    },
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::Path};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunId {
    pub parent_session: String,
    pub run: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DispatchBudget {
    pub started_at: u64,
    pub deadline: u64,
    pub submissions: u8,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    version: u8,
    identity: RunId,
    plan: String,
    budget: DispatchBudget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    context: Option<RunContext>,
    #[serde(default, skip_serializing_if = "is_false")]
    phase_evidence: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RunContext {
    pub prompt: String,
    pub configuration: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_window: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_tokens: Option<usize>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub conversation_plan: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub shared_coordinator: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub host_checks_approved: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plus_profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_timeout_ms: Option<usize>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PlusAcceptance {
    pub(crate) session: String,
    pub(crate) command: String,
    pub(crate) request: String,
    pub(crate) result: ChildResult,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    session: String,
    device: u64,
    inode: u64,
    command: String,
    turn: String,
    text_sha256: String,
    plan_mode: bool,
}

impl Binding {
    fn from_receipt(receipt: &ChildAttempt) -> Self {
        let journal = receipt.journal();
        Self {
            session: receipt.session().0.clone(),
            device: journal.device,
            inode: journal.inode,
            command: receipt.command().0.clone(),
            turn: receipt.turn().0.clone(),
            text_sha256: receipt.text_sha256().to_owned(),
            plan_mode: receipt.mode() == AgentMode::Plan,
        }
    }

    fn valid(&self, parent: &str, step: &Step) -> bool {
        valid_id(&self.session)
            && self.session != parent
            && self.inode != 0
            && valid_id(&self.command)
            && valid_id(&self.turn)
            && self.text_sha256 == sha256(step.assignment().text.as_bytes())
            && self.plan_mode == (step.access == Access::Read)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
enum Outcome {
    Result {
        digest: String,
        value: ChildResult,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_evidence: Option<ChildToolEvidence>,
    },
    Cancelled,
    Unresolved,
}

#[derive(Clone)]
struct Child {
    binding: Binding,
    seeded_decisions: usize,
    posts: u8,
    request: Option<String>,
    outcome: Option<Outcome>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case", deny_unknown_fields)]
enum Event {
    Approved {
        digest: String,
    },
    Bound {
        step: String,
        binding: Binding,
    },
    Post {
        step: String,
        at: u64,
    },
    ResumePost {
        step: String,
        request: String,
        at: u64,
    },
    Expired {
        at: u64,
    },
    RenewDeadline {
        previous: u64,
        deadline: u64,
    },
    Admitted {
        step: String,
        request: String,
    },
    Finished {
        step: String,
        request: String,
        outcome: Outcome,
    },
    Clarification {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<String>,
    },
    CoordinatorDecision {
        through: usize,
        result: ChildResult,
    },
    PlusStarted {
        step: String,
    },
    PlusReviewStarted,
    PlusResult {
        step: String,
        session: String,
        result: ChildResult,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replan: Option<ChildResult>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_evidence: Option<ChildToolEvidence>,
        acceptance: PlusAcceptance,
    },
    PlusStopped {
        step: String,
        phase: String,
        report: ChildResult,
    },
    Cancelled,
    Continued,
}

#[derive(Clone)]
struct State {
    plan: Plan,
    digest: String,
    budget: DispatchBudget,
    last_post: u64,
    posts: u8,
    approved: bool,
    cancelled: bool,
    expired: bool,
    unresolved: bool,
    clarifications: Vec<String>,
    clarification_sources: BTreeMap<String, usize>,
    clarification_targets: Vec<Option<String>>,
    decision_targets: Vec<Option<String>>,
    clarification_rejection: Option<String>,
    decisions: Vec<ChildResult>,
    clarified: usize,
    children: BTreeMap<String, Child>,
    plus: bool,
    shared_coordinator: bool,
    plus_review_started: bool,
    plus_active: BTreeMap<String, usize>,
    plus_stop: Option<(String, String, ChildResult)>,
    plus_results: BTreeMap<String, (String, ChildResult, Option<ChildToolEvidence>)>,
    plus_replan: Option<ChildResult>,
}

impl State {
    fn new(header: &Header) -> Result<Self> {
        let budget = header.budget;
        if header.version != 1
            || !valid_id(&header.identity.parent_session)
            || !valid_id(&header.identity.run)
            || !(1..=64).contains(&budget.submissions)
            || budget.deadline <= budget.started_at
            || header.context.as_ref().is_some_and(|context| {
                context.prompt.is_empty()
                    || context
                        .check_timeout_ms
                        .is_some_and(|ms| !(1..=600_000).contains(&ms))
            })
        {
            return Err("run_configuration");
        }
        let plan = Plan::parse(&header.plan)?;
        let digest = sha256(plan.encode()?.as_bytes());
        let profile = header
            .context
            .as_ref()
            .and_then(|context| context.plus_profile.as_deref());
        if let Some(profile) = profile {
            RoleProfile::decode(&Json::parse(profile)?)?;
        }
        let shared_coordinator = header
            .context
            .as_ref()
            .is_some_and(|context| context.shared_coordinator);
        if shared_coordinator
            && (profile.is_none()
                || plan.execution_ready().is_err()
                || (plan.requires_host_approval()
                    && !header
                        .context
                        .as_ref()
                        .is_some_and(|context| context.host_checks_approved)))
        {
            return Err("run_configuration");
        }
        Ok(Self {
            plan,
            digest,
            budget,
            last_post: budget.started_at,
            posts: 0,
            // A workflow header is created only for an accepted, executable user request.
            approved: shared_coordinator,
            cancelled: false,
            expired: false,
            unresolved: false,
            clarifications: Vec::new(),
            clarification_sources: BTreeMap::new(),
            clarification_targets: Vec::new(),
            decision_targets: Vec::new(),
            clarification_rejection: None,
            decisions: Vec::new(),
            clarified: 0,
            children: BTreeMap::new(),
            plus: profile.is_some(),
            shared_coordinator,
            plus_review_started: false,
            plus_active: BTreeMap::new(),
            plus_stop: None,
            plus_results: BTreeMap::new(),
            plus_replan: None,
        })
    }

    fn can_dispatch(&self) -> Result<()> {
        if self.expired {
            return Err("run_dispatch_unavailable");
        }
        self.can_resume()
    }

    fn can_resume(&self) -> Result<()> {
        if self
            .decisions
            .last()
            .is_some_and(|decision| decision.status != ChildStatus::Completed)
        {
            return Err("run_scope_confirmation");
        }
        if !self.approved || self.cancelled || self.unresolved {
            return Err("run_dispatch_unavailable");
        }
        Ok(())
    }

    fn progress(&self) -> BTreeMap<String, Progress> {
        self.children
            .iter()
            .map(|(id, child)| {
                let progress = match &child.outcome {
                    None => Progress::Running,
                    Some(Outcome::Result { value, .. })
                        if value.status == ChildStatus::Completed =>
                    {
                        Progress::Succeeded
                    }
                    Some(_) => Progress::Failed,
                };
                (id.clone(), progress)
            })
            .chain(
                self.plus_results
                    .keys()
                    .map(|id| (id.clone(), Progress::Succeeded)),
            )
            .collect()
    }

    fn apply(&mut self, parent: &str, event: &Event) -> Result<()> {
        match event {
            Event::Approved { digest }
                if !self.approved
                    && !self.cancelled
                    && !self.plan.is_plan_only()
                    && digest == &self.digest =>
            {
                self.approved = true;
            }
            Event::Bound { step, binding } => {
                self.can_dispatch()?;
                if self.plus {
                    return Err("run_transition");
                }
                if self.clarified != self.clarifications.len() {
                    return Err("run_clarification_pending");
                }
                let ready = self.plan.ready(&self.progress())?;
                let task = ready
                    .into_iter()
                    .find(|task| task.id == *step)
                    .ok_or("run_step_unavailable")?;
                if !binding.valid(parent, task)
                    || self.children.values().any(|child| {
                        child.binding.session == binding.session
                            || (child.binding.device, child.binding.inode)
                                == (binding.device, binding.inode)
                    })
                {
                    return Err("run_child_binding");
                }
                self.children.insert(
                    step.clone(),
                    Child {
                        binding: binding.clone(),
                        seeded_decisions: self.decisions.len(),
                        posts: 0,
                        request: None,
                        outcome: None,
                    },
                );
            }
            Event::Post { step, at } => {
                self.can_dispatch()?;
                if *at < self.last_post
                    || *at >= self.budget.deadline
                    || self.posts >= self.budget.submissions
                {
                    return Err("run_budget");
                }
                let child = self.children.get_mut(step).ok_or("run_child_missing")?;
                if child.request.is_some() || child.outcome.is_some() {
                    return Err("run_child_already_admitted");
                }
                child.posts += 1;
                self.posts += 1;
                self.last_post = *at;
            }
            Event::ResumePost { step, request, at } => {
                self.can_dispatch()?;
                if *at < self.last_post
                    || *at >= self.budget.deadline
                    || self.posts >= self.budget.submissions
                {
                    return Err("run_budget");
                }
                let child = self.children.get_mut(step).ok_or("run_child_missing")?;
                if child.request.as_ref() != Some(request) || child.outcome.is_some() {
                    return Err("run_child_not_resumable");
                }
                child.posts += 1;
                self.posts += 1;
                self.last_post = *at;
            }
            Event::Admitted { step, request } => {
                let child = self.children.get_mut(step).ok_or("run_child_missing")?;
                if child.posts == 0 || child.request.is_some() || !valid_id(request) {
                    return Err("run_child_admission");
                }
                child.request = Some(request.clone());
            }
            Event::Finished {
                step,
                request,
                outcome,
            } => {
                let child = self.children.get_mut(step).ok_or("run_child_missing")?;
                if child.request.as_ref() != Some(request) || child.outcome.is_some() {
                    return Err("run_child_outcome");
                }
                if let Outcome::Result {
                    digest,
                    value,
                    tool_evidence,
                } = outcome
                {
                    if !valid_digest(digest) {
                        return Err("run_child_outcome_digest");
                    }
                    if tool_evidence.as_ref().is_some_and(|evidence| {
                        evidence.command != child.binding.command
                            || &evidence.request != request
                            || evidence.dispatched > evidence.outcomes
                            || evidence.receipts.len() > evidence.outcomes.min(12)
                    }) {
                        return Err("run_child_evidence_identity");
                    }
                    value.validate()?;
                }
                self.unresolved |= *outcome == Outcome::Unresolved;
                child.outcome = Some(outcome.clone());
            }
            Event::Expired { at } if !self.expired && *at >= self.budget.deadline => {
                self.expired = true
            }
            Event::RenewDeadline { previous, deadline } => {
                self.can_resume()?;
                if *previous != self.budget.deadline || *deadline <= *previous {
                    return Err("run_deadline_identity");
                }
                self.budget.deadline = *deadline;
                self.expired = false;
            }
            Event::Clarification {
                text,
                source,
                target,
            } => {
                self.can_dispatch()?;
                if self.plus_review_started {
                    return Err("orchestration_review_started");
                }
                if text.trim().is_empty() || self.clarifications.len() >= 64 {
                    return Err("run_clarification");
                }
                if target.as_ref().is_some_and(|id| {
                    !self.shared_coordinator
                        || self.plus_results.contains_key(id)
                        || !self.plan.steps().iter().any(|step| &step.id == id)
                }) {
                    return Err("run_clarification_target");
                }
                if let Some(source) = source {
                    if !self.shared_coordinator
                        || !valid_id(source)
                        || self.clarification_sources.contains_key(source)
                    {
                        return Err("run_clarification");
                    }
                    self.clarification_sources
                        .insert(source.clone(), self.clarifications.len());
                }
                self.clarifications.push(text.clone());
                self.clarification_targets.push(target.clone());
            }
            Event::CoordinatorDecision { through, result } => {
                self.can_dispatch()?;
                if *through <= self.clarified || *through > self.clarifications.len() {
                    return Err("run_clarification");
                }
                result.validate()?;
                if self.shared_coordinator && *through != self.clarified + 1 {
                    return Err("run_clarification");
                }
                let target = self.clarification_targets[self.clarified].clone();
                self.clarified = *through;
                if self.shared_coordinator && result.status != ChildStatus::Completed {
                    self.clarification_rejection = Some(result.summary.clone());
                } else {
                    self.clarification_rejection = None;
                    self.decisions.push(result.clone());
                    self.decision_targets.push(target);
                }
            }
            Event::PlusReviewStarted => {
                self.can_dispatch()?;
                if !self.shared_coordinator
                    || self.plus_review_started
                    || !self.plus_active.is_empty()
                    || self.clarified != self.clarifications.len()
                    || self.plus_results.len() != self.plan.steps().len()
                {
                    return Err("run_plus_review");
                }
                self.plus_review_started = true;
            }
            Event::PlusStarted { step } => {
                self.can_dispatch()?;
                let ready = self.plan.ready(&self.progress())?;
                let next = ready.iter().find(|task| task.id == *step);
                if !self.plus
                    || self.plus_active.contains_key(step)
                    || self.clarified != self.clarifications.len()
                    || next.is_none()
                    || (!self.plus_active.is_empty()
                        && (!self.shared_coordinator
                            || self.plus_active.len() >= 2
                            || !next.is_some_and(|task| task.access == Access::Read)
                            || !ready
                                .iter()
                                .filter(|task| self.plus_active.contains_key(&task.id))
                                .all(|task| task.access == Access::Read)))
                {
                    return Err("run_plus_step");
                }
                self.plus_active.insert(step.clone(), self.decisions.len());
            }
            Event::PlusResult {
                step,
                session,
                result,
                replan,
                tool_evidence,
                acceptance,
            } => {
                self.can_dispatch()?;
                if !self.plus
                    || !self.plus_active.contains_key(step)
                    || result.status != ChildStatus::Completed
                    || result.findings.is_empty()
                    || !valid_id(session)
                    || session == parent
                    || &acceptance.session == session
                    || acceptance.session == parent
                    || !valid_id(&acceptance.session)
                    || !valid_id(&acceptance.command)
                    || !valid_id(&acceptance.request)
                    || acceptance.result.status != ChildStatus::Completed
                    || self
                        .plus_results
                        .values()
                        .any(|(previous, _, _)| previous == session)
                {
                    return Err("run_plus_result");
                }
                result.validate()?;
                acceptance.result.validate()?;
                if let Some(replan) = replan {
                    if replan.status != ChildStatus::Completed {
                        return Err("run_plus_result");
                    }
                    replan.validate()?;
                    self.plus_replan = Some(replan.clone());
                }
                self.plus_results.insert(
                    step.clone(),
                    (session.clone(), result.clone(), tool_evidence.clone()),
                );
                self.plus_active.remove(step);
            }
            Event::PlusStopped {
                step,
                phase,
                report,
            } => {
                self.can_dispatch()?;
                report.validate()?;
                if !self.plus_active.contains_key(step)
                    || report.status == ChildStatus::Completed
                    || !matches!(
                        phase.as_str(),
                        "coordinator planning" | "coordinator verification" | "strong escalation"
                    )
                {
                    return Err("run_plus_stop");
                }
                self.plus_stop = Some((step.clone(), phase.clone(), report.clone()));
                self.cancelled = true;
            }
            Event::Cancelled if !self.cancelled => self.cancelled = true,
            Event::Continued => self.can_dispatch()?,
            _ => return Err("run_transition"),
        }
        Ok(())
    }
}

/// A live owner has an exclusive journal lease. Reopen does not authorize
/// dispatch until the original child stores are reconciled from native receipts.
/// Observations for presentation only. This value cannot dispatch or append.
pub(crate) struct RunInspection {
    pub(crate) plan: Plan,
    pub(crate) context: Option<RunContext>,
    pub(crate) children: Vec<InspectedChild>,
}

pub(crate) struct InspectedChild {
    pub(crate) step: String,
    pub(crate) session: String,
    pub(crate) result: Option<ChildResult>,
    pub(crate) tool_calls: Option<usize>,
    pub(crate) cancelled: bool,
}

pub struct Run {
    header: Header,
    state: State,
    journal: Journal,
    needs_reconciliation: bool,
    storage_failed: bool,
}

impl Run {
    pub fn create(
        path: &Path,
        identity: RunId,
        plan: Plan,
        budget: DispatchBudget,
    ) -> Result<Self> {
        Self::create_with_context(path, identity, plan, budget, None)
    }

    pub(crate) fn create_with_context(
        path: &Path,
        identity: RunId,
        plan: Plan,
        budget: DispatchBudget,
        context: Option<RunContext>,
    ) -> Result<Self> {
        Self::create_journal(path, identity, plan, budget, context, false)
    }

    pub(crate) fn create_phase(
        storage: &Path,
        identity: RunId,
        plan: Plan,
        budget: DispatchBudget,
    ) -> Result<Self> {
        use ring::rand::{SecureRandom, SystemRandom};
        let directory = ansa_linux::fs::private_directory(storage).map_err(|_| "store_create")?;
        let mut nonce = [0; 16];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| "orchestration_random")?;
        let pending = format!(".phase-{}", sha256(&nonce));
        let name = identity.run.clone();
        let phase =
            Self::create_journal(&storage.join(&pending), identity, plan, budget, None, true)?;
        ansa_linux::local::publish_directory(&directory, &pending, &name)
            .map_err(|_| "store_publish")?;
        Ok(phase)
    }

    fn create_journal(
        path: &Path,
        identity: RunId,
        plan: Plan,
        budget: DispatchBudget,
        context: Option<RunContext>,
        phase_evidence: bool,
    ) -> Result<Self> {
        let header = Header {
            version: 1,
            identity,
            plan: plan.encode()?,
            budget,
            context,
            phase_evidence,
        };
        let state = State::new(&header)?;
        let (journal, header) = Journal::create(path, |_| Ok(header))?;
        Ok(Self {
            header,
            state,
            journal,
            needs_reconciliation: false,
            storage_failed: false,
        })
    }

    pub fn open(path: &Path, expected: &RunId) -> Result<Self> {
        let (journal, header, events): (_, Header, Vec<Event>) = Journal::open(path)?;
        let state = Self::replay(&header, events, expected)?;
        Ok(Self {
            header,
            state,
            journal,
            needs_reconciliation: true,
            storage_failed: false,
        })
    }

    pub(crate) fn inspect(
        path: &Path,
        expected: &RunId,
        budget: &mut usize,
    ) -> Result<RunInspection> {
        let (header, events): (Header, Vec<Event>) = Journal::inspect(path, budget)?;
        let state = Self::replay(&header, events, expected)?;
        let children = state
            .children
            .into_iter()
            .map(|(step, child)| {
                let (result, tool_calls, cancelled) = match child.outcome {
                    Some(Outcome::Result {
                        value,
                        tool_evidence,
                        ..
                    }) => (
                        Some(value),
                        tool_evidence.map(|evidence| evidence.dispatched),
                        false,
                    ),
                    Some(Outcome::Cancelled) => (None, None, true),
                    _ => (None, None, false),
                };
                InspectedChild {
                    step,
                    session: child.binding.session,
                    result,
                    tool_calls,
                    cancelled,
                }
            })
            .collect();
        Ok(RunInspection {
            plan: state.plan,
            context: header.context,
            children,
        })
    }

    fn replay(header: &Header, events: Vec<Event>, expected: &RunId) -> Result<State> {
        if &header.identity != expected {
            return Err("run_identity");
        }
        let mut state = State::new(header)?;
        for event in events {
            state.apply(&expected.parent_session, &event)?;
        }
        Ok(state)
    }

    pub fn plan(&self) -> &Plan {
        &self.state.plan
    }

    pub(crate) fn identity(&self) -> &RunId {
        &self.header.identity
    }

    pub(crate) fn context(&self) -> Option<&RunContext> {
        self.header.context.as_ref()
    }

    pub(crate) fn deadline(&self) -> u64 {
        self.state.budget.deadline
    }
    #[cfg(test)]
    pub(crate) fn clarify(&mut self, text: String) -> Result<()> {
        self.clarify_from(text, None, None)
    }

    pub(crate) fn clarify_from(
        &mut self,
        text: String,
        source: Option<String>,
        target: Option<String>,
    ) -> Result<()> {
        if let Some(index) = source
            .as_ref()
            .and_then(|id| self.state.clarification_sources.get(id))
        {
            return if self.state.clarifications.get(*index) == Some(&text)
                && self.state.clarification_targets.get(*index) == Some(&target)
            {
                Ok(())
            } else {
                Err("run_clarification")
            };
        }
        self.commit(Event::Clarification {
            text,
            source,
            target,
        })
    }

    pub(crate) fn next_clarification_target(&self) -> Option<&str> {
        self.state
            .clarification_targets
            .get(self.state.clarified)
            .and_then(Option::as_deref)
    }

    pub(crate) fn guidance(&self, step: &str, range: std::ops::Range<usize>) -> Vec<ChildResult> {
        self.state.decisions[range.clone()]
            .iter()
            .zip(&self.state.decision_targets[range])
            .filter(|(_, target)| target.as_deref().is_none_or(|target| target == step))
            .map(|(decision, _)| decision.clone())
            .collect()
    }

    pub(crate) fn clarification_rejection(&self) -> Option<&str> {
        self.state.clarification_rejection.as_deref()
    }
    pub(crate) fn pending_clarifications(&self) -> &[String] {
        &self.state.clarifications[self.state.clarified..]
    }
    pub(crate) fn clarifications(&self) -> &[String] {
        &self.state.clarifications
    }
    pub(crate) fn record_decision(&mut self, result: ChildResult) -> Result<()> {
        self.commit(Event::CoordinatorDecision {
            through: if self.state.shared_coordinator {
                self.state.clarified + 1
            } else {
                self.state.clarifications.len()
            },
            result,
        })
    }
    pub(crate) fn decisions(&self) -> &[ChildResult] {
        &self.state.decisions
    }

    pub(crate) fn seeded_decisions(&self, step: &str) -> Result<usize> {
        self.state
            .children
            .get(step)
            .map(|child| child.seeded_decisions)
            .ok_or("run_child_missing")
    }

    pub(crate) fn plus_results(&self) -> impl Iterator<Item = (&str, &str)> {
        self.state
            .plus_results
            .iter()
            .map(|(step, (session, _, _))| (step.as_str(), session.as_str()))
    }

    pub(crate) fn active_plus_tasks(&self) -> impl Iterator<Item = &str> {
        self.state.plus_active.keys().map(String::as_str)
    }

    /// Replaying PlusStarted recovers the immutable input to an already-started step.
    pub(crate) fn plus_decision_start(&self, step: &str) -> Result<usize> {
        self.state
            .plus_active
            .get(step)
            .copied()
            .ok_or("run_plus_step")
    }
    pub(crate) fn plus_replan(&self) -> Option<&ChildResult> {
        self.state.plus_replan.as_ref()
    }

    pub(crate) fn begin_plus_review(&mut self) -> Result<()> {
        if self.state.shared_coordinator && !self.state.plus_review_started {
            self.commit(Event::PlusReviewStarted)?;
        }
        Ok(())
    }

    pub(crate) fn plus_review_started(&self) -> bool {
        self.state.plus_review_started
    }

    pub(crate) fn begin_plus_task(&mut self, step: String) -> Result<()> {
        self.can_dispatch()?;
        self.commit(Event::PlusStarted { step })
    }

    pub(crate) fn record_plus_result(
        &mut self,
        step: String,
        session: String,
        result: ChildResult,
        replan: Option<ChildResult>,
        tool_evidence: Option<ChildToolEvidence>,
        acceptance: PlusAcceptance,
    ) -> Result<()> {
        self.can_dispatch()?;
        self.commit(Event::PlusResult {
            step,
            session,
            result,
            replan,
            tool_evidence,
            acceptance,
        })
    }

    pub(crate) fn may_continue(&self, now: u64) -> bool {
        self.state.can_dispatch().is_ok() && now < self.state.budget.deadline
    }

    pub(crate) fn may_resume(&self) -> bool {
        self.state.can_resume().is_ok()
    }

    pub(crate) fn renew_deadline(&mut self, deadline: u64) -> Result<()> {
        let previous = self.deadline();
        if deadline > previous {
            self.commit(Event::RenewDeadline { previous, deadline })?;
        }
        Ok(())
    }

    pub(crate) fn check_continuation(&self, now: u64) -> Result<()> {
        if now >= self.deadline() {
            return Err("orchestration_deadline");
        }
        if self.state.unresolved {
            return Err("orchestration_effect_unknown");
        }
        if self.state.cancelled {
            return Err("run_cancelled");
        }
        self.state.can_dispatch()
    }

    pub(crate) fn submissions_exhausted(&self) -> bool {
        self.state.posts >= self.state.budget.submissions
    }

    pub(crate) fn child_cancelled(&self, step: &str) -> bool {
        matches!(
            self.state
                .children
                .get(step)
                .and_then(|child| child.outcome.as_ref()),
            Some(Outcome::Cancelled)
        )
    }

    pub(crate) fn original_children(
        &self,
    ) -> impl Iterator<Item = (&str, &str, DirectoryIdentity)> {
        self.state.children.iter().map(|(step, child)| {
            let binding = &child.binding;
            (
                step.as_str(),
                binding.session.as_str(),
                DirectoryIdentity {
                    device: binding.device,
                    inode: binding.inode,
                },
            )
        })
    }

    pub fn plan_digest(&self) -> &str {
        &self.state.digest
    }

    pub fn approve(&mut self, displayed_digest: &str) -> Result<()> {
        if self.needs_reconciliation {
            return Err("run_reconciliation_required");
        }
        self.commit(Event::Approved {
            digest: displayed_digest.to_owned(),
        })
    }

    pub fn ready(&self) -> Result<Vec<&Step>> {
        self.can_dispatch()?;
        self.state.plan.ready(&self.state.progress())
    }

    pub fn bind(&mut self, step: &str, child: &ChildAttempt) -> Result<()> {
        self.can_dispatch()?;
        if !matches!(child.state(), ChildAttemptState::Missing) {
            return Err("run_child_not_fresh");
        }
        self.commit(Event::Bound {
            step: step.to_owned(),
            binding: Binding::from_receipt(child),
        })
    }

    /// The owner retains this run across the durable reservation and native
    /// enqueue. Cancellation cannot acquire the run between those decisions.
    pub async fn dispatch(
        &mut self,
        step: &str,
        child: &ChildAttempt,
        handle: &Handle,
        now: u64,
        stop: &Cancel,
    ) -> Result<PostStatus> {
        self.can_dispatch()?;
        self.check_binding(step, child)?;
        if handle.session() != child.session() || handle.incarnation() != child.incarnation() {
            return Err("run_child_binding");
        }
        stop.check()?;
        if now >= self.state.budget.deadline {
            self.commit(Event::Expired { at: now })?;
            return Err("orchestration_deadline");
        }
        if !matches!(child.state(), ChildAttemptState::Missing) {
            return Err("run_child_already_admitted");
        }
        self.commit(Event::Post {
            step: step.to_owned(),
            at: now,
        })?;
        if stop.cancelled() {
            self.cancel()?;
            return Err("run_cancelled");
        }
        let assignment = self
            .state
            .plan
            .steps()
            .iter()
            .find(|item| item.id == step)
            .ok_or("run_child_missing")?
            .assignment();
        handle
            .post(RuntimeCommand {
                schema_version: 1,
                session: child.session().clone(),
                incarnation: handle.incarnation().clone(),
                command: child.command().clone(),
                turn: child.turn().clone(),
                payload: CommandPayload::Submit(assignment),
            })
            .await
    }

    pub fn continue_run(&mut self, children: &[(&str, &ChildAttempt)]) -> Result<()> {
        if !self.needs_reconciliation {
            return Err("run_already_open");
        }
        let original = &self.state.children;
        if original.len() != children.len()
            || original
                .keys()
                .any(|id| children.iter().filter(|(step, _)| step == id).count() != 1)
        {
            return Err("run_child_reconciliation");
        }
        for (step, child) in children {
            if !matches!(
                child.state(),
                ChildAttemptState::Missing
                    | ChildAttemptState::Durable {
                        quiescent: true,
                        ..
                    }
            ) {
                return Err("run_child_reconciliation");
            }
            self.observe(step, child)?;
        }
        // An unapproved plan can be shown and approved after reopen.
        if self.state.can_dispatch().is_ok() {
            self.commit(Event::Continued)?;
        }
        self.needs_reconciliation = false;
        Ok(())
    }

    pub(crate) async fn resume_child(
        &mut self,
        step: &str,
        child: &ChildAttempt,
        handle: &Handle,
        now: u64,
        stop: &Cancel,
    ) -> Result<PostStatus> {
        self.can_dispatch()?;
        self.check_binding(step, child)?;
        if handle.session() != child.session() || handle.incarnation() != child.incarnation() {
            return Err("run_child_binding");
        }
        let ChildAttemptState::Durable {
            request,
            resume_required: true,
            recovery_required: false,
            quiescent: true,
            ..
        } = child.state()
        else {
            return Err("run_child_not_resumable");
        };
        stop.check()?;
        if now >= self.deadline() {
            self.commit(Event::Expired { at: now })?;
            return Err("orchestration_deadline");
        }
        self.commit(Event::ResumePost {
            step: step.to_owned(),
            request: request.0.clone(),
            at: now,
        })?;
        if stop.cancelled() {
            self.cancel()?;
            return Err("run_cancelled");
        }
        handle
            .post(RuntimeCommand {
                schema_version: 1,
                session: handle.session().clone(),
                incarnation: handle.incarnation().clone(),
                command: CommandId(format!("resume-assignment-{}", self.state.posts)),
                turn: child.turn().clone(),
                payload: CommandPayload::Resume(request.clone()),
            })
            .await
    }

    pub fn active(&self) -> impl Iterator<Item = &str> {
        self.state
            .children
            .iter()
            .filter(|(_, child)| child.outcome.is_none())
            .map(|(id, _)| id.as_str())
    }

    /// A settled native completion supplies the result to the parent runtime.
    pub fn result(&self, step: &str) -> Option<&ChildResult> {
        if self.needs_reconciliation || self.storage_failed {
            return None;
        }
        self.recorded_result(step)
    }

    /// Archived presentation of the result sealed by this ledger. Dispatch
    /// and continuation must still use `result` after child reconciliation.
    pub(crate) fn recorded_result(&self, step: &str) -> Option<&ChildResult> {
        if let Some((_, result, _)) = self.state.plus_results.get(step) {
            return Some(result);
        }
        match self.state.children.get(step)?.outcome.as_ref()? {
            Outcome::Result { value, .. } => Some(value),
            _ => None,
        }
    }

    pub(crate) fn recorded_tool_evidence(&self, step: &str) -> Option<&ChildToolEvidence> {
        if let Some((_, _, evidence)) = self.state.plus_results.get(step) {
            return evidence.as_ref();
        }
        match self.state.children.get(step)?.outcome.as_ref()? {
            Outcome::Result { tool_evidence, .. } => tool_evidence.as_ref(),
            _ => None,
        }
    }

    pub fn observe(&mut self, step: &str, receipt: &ChildAttempt) -> Result<()> {
        let known = self.check_binding(step, receipt)?;
        let ChildAttemptState::Durable {
            request,
            state,
            quiescent,
            recovery_required,
            final_response,
            ..
        } = receipt.state()
        else {
            if known.request.is_some() {
                return Err("run_child_receipt_missing");
            }
            return Ok(());
        };
        let step = step.to_owned();
        let outcome = if *quiescent && *recovery_required {
            Some(Outcome::Unresolved)
        } else if *quiescent && state == "cancelled" {
            Some(Outcome::Cancelled)
        } else if *quiescent && state == "completed" {
            let response = final_response.as_ref().ok_or("run_child_result_missing")?;
            Some(Outcome::Result {
                digest: sha256(native::save(response)?.dump().as_bytes()),
                value: response.child_result()?,
                tool_evidence: if self.header.phase_evidence {
                    Some(
                        receipt
                            .tool_evidence()
                            .ok_or("run_child_evidence_missing")?
                            .clone(),
                    )
                } else {
                    None
                },
            })
        } else {
            None
        };
        let admitted = known.request.as_deref();
        if let Some(previous) = admitted
            && previous != request.0
        {
            return Err("run_child_request_conflict");
        }
        if let Some(previous) = &known.outcome {
            return if Some(previous) == outcome.as_ref() {
                Ok(())
            } else {
                Err("run_child_outcome_conflict")
            };
        }
        if admitted.is_none() {
            self.commit(Event::Admitted {
                step: step.clone(),
                request: request.0.clone(),
            })?;
        }
        if let Some(outcome) = outcome {
            self.commit(Event::Finished {
                step,
                request: request.0.clone(),
                outcome,
            })?;
        }
        Ok(())
    }

    pub(crate) fn stop_plus(
        &mut self,
        step: String,
        phase: &str,
        report: ChildResult,
    ) -> Result<()> {
        self.commit(Event::PlusStopped {
            step,
            phase: phase.into(),
            report,
        })
    }

    pub(crate) fn stopped_report(&self) -> Option<(&str, &str, &ChildResult)> {
        let (step, phase, report) = self.state.plus_stop.as_ref()?;
        Some((step, phase, report))
    }

    pub fn cancel(&mut self) -> Result<()> {
        if !self.state.cancelled {
            self.commit(Event::Cancelled)?;
        }
        Ok(())
    }

    fn can_dispatch(&self) -> Result<()> {
        if self.needs_reconciliation || self.storage_failed {
            return Err("run_reconciliation_required");
        }
        self.state.can_dispatch()
    }

    fn check_binding(&self, step: &str, receipt: &ChildAttempt) -> Result<&Child> {
        let child = self.state.children.get(step).ok_or("run_child_missing")?;
        if child.binding != Binding::from_receipt(receipt) {
            return Err("run_child_binding");
        }
        Ok(child)
    }

    fn commit(&mut self, event: Event) -> Result<()> {
        if self.storage_failed {
            return Err("run_store_failed");
        }
        let mut next = self.state.clone();
        next.apply(&self.header.identity.parent_session, &event)?;
        if let Err(error) = self.journal.append(&event) {
            self.storage_failed = error != "store_record_size";
            return Err(error);
        }
        self.state = next;
        Ok(())
    }
}

fn valid_digest(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[cfg(test)]
#[test]
fn plus_reopen_preserves_completed_effects_active_task_and_saved_clarification() {
    use ring::rand::{SecureRandom, SystemRandom};

    struct Temporary(std::path::PathBuf);
    impl Drop for Temporary {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }

    let mut nonce = [0; 16];
    SystemRandom::new().fill(&mut nonce).unwrap();
    let root = std::env::temp_dir().join(sha256(&nonce));
    ansa_linux::fs::create_private_leaf(&root).unwrap();
    let root = Temporary(root);
    let path = root.0.join("run");
    let identity = RunId {
        parent_session: "parent".into(),
        run: "plus-example".into(),
    };
    let plan = Plan::parse(r#"{
        "schema_version": 1, "summary": "Write then verify",
        "steps": [
            {"id":"one","task":"Write output","access":"write","paths":["result"],"depends_on":[],"acceptance":"Output updated"},
            {"id":"two","task":"Check output","access":"read","paths":["result"],"depends_on":["one"],"acceptance":"Output verified"},
            {"id":"three","task":"Explain output","access":"read","paths":["result"],"depends_on":["two"],"acceptance":"Output explained"}
        ]
    }"#).unwrap();
    let context = RunContext {
        prompt: "Create a result and verify it".into(),
        configuration: "{}".into(),
        model_window: None,
        handoff_tokens: None,
        conversation_plan: false,
        shared_coordinator: false,
        host_checks_approved: false,
        plus_profile: Some(r#"{"version":1,"strong":{"model":"strong","effort":"high"},"medium":{"model":"medium","effort":null},"weak":{"model":"weak","effort":null}}"#.into()),
        check_timeout_ms: None,
    };
    let mut run = Run::create_with_context(
        &path,
        identity.clone(),
        plan,
        DispatchBudget {
            started_at: 1,
            deadline: 200,
            submissions: 2,
        },
        Some(context),
    )
    .unwrap();
    let inspected = Run::inspect(&path, &identity, &mut (64 * 1024)).unwrap();
    assert_eq!(inspected.plan, *run.plan());
    let completed = ChildResult {
        status: ChildStatus::Completed,
        summary: "Verified output".into(),
        findings: vec!["Output is present once".into()],
    };
    let replan = ChildResult {
        status: ChildStatus::Completed,
        summary: "Preserve the existing output while verifying".into(),
        findings: vec!["Use the output already written".into()],
    };
    let no_tools = ChildToolEvidence {
        command: "worker-operation".into(),
        request: "worker-request".into(),
        outcomes: 0,
        dispatched: 0,
        receipts: Vec::new(),
    };
    let acceptance = PlusAcceptance {
        session: "coordinator".into(),
        command: "verify-worker".into(),
        request: "verify-request".into(),
        result: completed.clone(),
    };
    let digest = run.plan_digest().to_owned();
    run.approve(&digest).unwrap();
    assert!(run.begin_plus_task("two".into()).is_err());
    run.begin_plus_task("one".into()).unwrap();
    run.record_plus_result(
        "one".into(),
        "worker-one".into(),
        completed.clone(),
        Some(replan.clone()),
        Some(no_tools.clone()),
        acceptance.clone(),
    )
    .unwrap();
    run.begin_plus_task("two".into()).unwrap();
    run.clarify("Also explain the output".into()).unwrap();
    run.record_decision(completed.clone()).unwrap();
    run.clarify("Keep both examples".into()).unwrap();
    drop(run);

    let mut run = Run::open(&path, &identity).unwrap();
    assert!(run.ready().is_err());
    assert_eq!(run.check_continuation(201), Err("orchestration_deadline"));
    assert!(run.may_resume());
    run.renew_deadline(400).unwrap();
    drop(run);
    let mut run = Run::open(&path, &identity).unwrap();
    assert_eq!(run.deadline(), 400);
    assert!(run.check_continuation(201).is_ok());
    run.continue_run(&[]).unwrap();
    assert_eq!(run.active_plus_tasks().collect::<Vec<_>>(), ["two"]);
    assert_eq!(
        run.ready()
            .unwrap()
            .iter()
            .map(|step| step.id.as_str())
            .collect::<Vec<_>>(),
        ["two"]
    );
    assert_eq!(run.result("one"), Some(&completed));
    assert_eq!(run.recorded_tool_evidence("one"), Some(&no_tools));
    assert_eq!(run.plus_replan(), Some(&replan));
    assert_eq!(run.plus_decision_start("two"), Ok(0));
    assert_eq!(run.decisions(), std::slice::from_ref(&completed));
    assert_eq!(run.pending_clarifications(), &["Keep both examples"]);
    assert!(
        run.record_plus_result(
            "one".into(),
            "worker-again".into(),
            completed.clone(),
            None,
            Some(no_tools.clone()),
            acceptance.clone(),
        )
        .is_err()
    );
    run.record_plus_result(
        "two".into(),
        "worker-two".into(),
        completed.clone(),
        None,
        Some(no_tools),
        acceptance,
    )
    .unwrap();
    assert!(run.begin_plus_task("three".into()).is_err());
    run.record_decision(completed).unwrap();
    run.begin_plus_task("three".into()).unwrap();
    assert_eq!(run.plus_replan(), Some(&replan));
}

#[cfg(test)]
#[test]
fn incomplete_phase_staging_does_not_publish_or_replace_a_phase() {
    use ring::rand::{SecureRandom, SystemRandom};

    let mut nonce = [0; 16];
    SystemRandom::new().fill(&mut nonce).unwrap();
    let root = std::env::temp_dir().join(sha256(&nonce));
    let directory = ansa_linux::fs::create_private_leaf(&root).unwrap();
    let identity = RunId {
        parent_session: "parent".into(),
        run: "test-phase".into(),
    };
    let staged = root.join(".phase-interrupted");
    ansa_linux::fs::create_private_leaf(&staged).unwrap();
    std::fs::write(staged.join("init.json.pending"), b"interrupted write").unwrap();
    assert!(!ansa_linux::local::entry_exists(&directory, &identity.run).unwrap());

    let plan = Plan::parse(r#"{"schema_version":1,"summary":"phase","steps":[]}"#).unwrap();
    let budget = DispatchBudget {
        started_at: 1,
        deadline: 100,
        submissions: 2,
    };
    let mut phase = Run::create_phase(&root, identity.clone(), plan.clone(), budget).unwrap();
    let digest = phase.plan_digest().to_owned();
    phase.approve(&digest).unwrap();
    drop(phase);
    assert!(Run::create_phase(&root, identity.clone(), plan, budget).is_err());
    let mut reopened = Run::open(&root.join(&identity.run), &identity).unwrap();
    reopened.continue_run(&[]).unwrap();
    assert!(reopened.may_continue(2));
    drop(reopened);
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(test)]
#[test]
fn workflow_replay_keeps_parallel_reads_and_deduplicates_targeted_chat() {
    struct Temporary(std::path::PathBuf);
    impl Drop for Temporary {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }

    let nonce = crate::auth::pkce::random_token(16).unwrap();
    let root = Temporary(std::env::temp_dir().join(format!("ansa-workflow-{nonce}")));
    ansa_linux::fs::create_private_leaf(&root.0).unwrap();
    let path = root.0.join("ledger");
    let identity = RunId {
        parent_session: "parent".into(),
        run: "workflow".into(),
    };
    let plan = Plan::parse(
        r#"{"schema_version":1,"summary":"Inspect two independent files","steps":[
          {"id":"a","task":"Inspect a","access":"read","paths":["a"],"depends_on":[],"acceptance":"a"},
          {"id":"b","task":"Inspect b","access":"read","paths":["b"],"depends_on":[],"acceptance":"b"},
          {"id":"c","task":"Inspect c","access":"read","paths":["c"],"depends_on":[],"acceptance":"c"}]}"#,
    )
    .unwrap();
    let context = RunContext {
        prompt: "Inspect both".into(),
        configuration: "{}".into(),
        model_window: None,
        handoff_tokens: None,
        conversation_plan: true,
        shared_coordinator: true,
        host_checks_approved: false,
        plus_profile: Some(r#"{"version":1,"strong":{"model":"strong","effort":null},"medium":{"model":"medium","effort":null},"weak":{"model":"weak","effort":null}}"#.into()),
        check_timeout_ms: None,
    };
    let mut run = Run::create_with_context(
        &path,
        identity.clone(),
        plan,
        DispatchBudget {
            started_at: 1,
            deadline: 120,
            submissions: 64,
        },
        Some(context),
    )
    .unwrap();
    run.begin_plus_task("a".into()).unwrap();
    run.begin_plus_task("b".into()).unwrap();
    assert_eq!(run.begin_plus_task("c".into()), Err("run_plus_step"));

    let source = Some("draft-chat-workflow-10".into());
    let target = Some("b".into());
    run.clarify_from(
        "Check the last line too".into(),
        source.clone(),
        target.clone(),
    )
    .unwrap();
    run.record_decision(ChildResult {
        status: ChildStatus::Completed,
        summary: "Check the last line of b".into(),
        findings: vec!["The existing read scope allows this".into()],
    })
    .unwrap();
    assert!(run.guidance("a", 0..1).is_empty());
    assert_eq!(
        run.guidance("b", 0..1)[0].summary,
        "Check the last line of b"
    );
    drop(run);

    let mut run = Run::open(&path, &identity).unwrap();
    run.continue_run(&[]).unwrap();
    assert_eq!(run.active_plus_tasks().collect::<Vec<_>>(), ["a", "b"]);
    assert_eq!(run.plus_decision_start("b"), Ok(0));
    run.clarify_from("Check the last line too".into(), source.clone(), target)
        .unwrap();
    assert_eq!(
        run.clarify_from("Different instruction".into(), source, Some("a".into())),
        Err("run_clarification")
    );
    assert_eq!(run.clarifications().len(), 1);
    assert!(run.guidance("a", 0..1).is_empty());
    assert_eq!(run.guidance("b", 0..1).len(), 1);
}
