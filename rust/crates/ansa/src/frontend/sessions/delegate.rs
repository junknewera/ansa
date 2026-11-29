use super::*;
use crate::{
    orchestration::plan::{Access, Step},
    runtime::{ChildAttemptState, CommandId, CommandPayload, PostStatus, RuntimeCommand},
    tools::{delegation, registry::Outcome},
};

use std::thread::{self, JoinHandle};

struct BackgroundJob {
    access: Step,
    stop: Cancel,
    thread: JoinHandle<Outcome>,
}
#[derive(Default)]
struct Background(Vec<BackgroundJob>);

impl Background {
    fn admit(&mut self, step: &Step) -> Result<()> {
        let mut i = 0;
        while i < self.0.len() {
            if self.0[i].thread.is_finished() {
                self.0
                    .swap_remove(i)
                    .thread
                    .join()
                    .map_err(|_| "agent_worker_failed")?;
            } else {
                i += 1;
            }
        }
        // Direct helpers share the workspace and use the plan scheduler's existing worker
        // budget and path exclusions. An occupied slot can be released with agent_status(wait=true).
        if self.0.len() >= crate::orchestration::plan::ACTIVE_CHILDREN
            || self
                .0
                .iter()
                .any(|job| !crate::orchestration::plan::compatible(&job.access, step))
        {
            return Err("agent_slots_busy_wait_for_helper");
        }
        Ok(())
    }
}
impl Drop for Background {
    fn drop(&mut self) {
        for job in &self.0 {
            job.stop.cancel();
        }
        for job in self.0.drain(..) {
            let _ = job.thread.join();
        }
    }
}

/// Leaves the active set on every return path, including unwinding and failed starts.
struct PublishedAgent {
    id: String,
    live: tokio::sync::watch::Sender<LiveDelegates>,
    active: Option<tokio::sync::watch::Sender<usize>>,
}
impl Drop for PublishedAgent {
    fn drop(&mut self) {
        self.live.send_modify(|live| {
            live.agents.remove(&self.id);
            live.completed += 1;
        });
        if let Some(active) = &self.active { active.send_modify(|n| *n -= 1); }
    }
}

impl Factory {
    pub(in crate::frontend) fn enable_delegation(
        &self,
        options: &mut Options,
        parent: &str,
        shared_writer: Option<WorkspaceWriter>,
    ) {
        if self.orchestration_route().is_ok() {
            let factory = self.clone();
            let parent = parent.to_owned();
            let jobs = Arc::new(Mutex::new(Background::default()));
            let (active, receiver) = tokio::sync::watch::channel(0);
            let scope = jobs.clone();
            options.delegate_scope = Some(crate::runtime::DelegateScope {
                active: receiver,
                cancel: Arc::new(move || {
                    // The tool executor holds this lock only for admission and publication.
                    // If publication is in progress, its worker/registry update wakes the owner.
                    if let Ok(jobs) = scope.try_lock() {
                        for job in &jobs.0 { job.stop.cancel(); }
                    }
                }),
            });
            options.delegate = Some(Arc::new(move |source, roles, invocation, stop| {
                if matches!(
                    invocation.name.as_str(),
                    delegation::STATUS | delegation::STEER
                ) {
                    return factory
                        .control_agent(&parent, invocation, stop)
                        .map(|v| Outcome::succeeded(v.to_string()))
                        .unwrap_or_else(|e| Outcome::failed_known(e.into()));
                }
                factory.delegate(
                    &parent,
                    source,
                    roles,
                    invocation,
                    stop,
                    shared_writer.clone(),
                    &jobs,
                    &active,
                )
            }));
        }
    }
    #[allow(clippy::too_many_arguments)]
    fn delegate(
        &self,
        parent: &str,
        source: &Request,
        roles: Option<&crate::orchestration::profile::RoleProfile>,
        invocation: &crate::tools::invocation::Invocation,
        stop: &Cancel,
        shared_writer: Option<WorkspaceWriter>,
        jobs: &Mutex<Background>,
        active: &tokio::sync::watch::Sender<usize>,
    ) -> Outcome {
        let background = invocation.name == delegation::START;
        let stop = Cancel::linked(stop);
        let start = || -> Result<_> {
            stop.check()?;
            let scope = delegation::assignment(
                &invocation.arguments,
                &source.tools,
                delegation::Revision::advertised(&source.tools)?,
            )?;
            let read = scope.writes.is_empty();
            let step = Step {
                id: "delegate".into(),
                task: scope.task.into(),
                access: if read { Access::Read } else { Access::Write },
                paths: scope.writes,
                depends_on: vec![],
                acceptance: String::new(),
            };
            let mut access = step.clone();
            access.paths.clone_from(&scope.reads);
            access.task.clear();
            // A parent runtime dispatches one tool at a time, including launches.
            jobs.lock().map_err(|_| "agent_registry")?.admit(&access)?;
            let selected = roles
                .map(|roles| if read { &roles.weak } else { &roles.medium })
                .map(|generation| self.role_request(source, generation))
                .transpose()?;
            let source = selected.as_ref().unwrap_or(source);
            self.require_orchestration_route(source, &stop)?;
            let reactor = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .map_err(|_| "delegation_runtime")?;
            let child = self.create_orchestration_child(
                parent,
                &self.settings.cwd,
                &step,
                source,
                None,
                &[],
                ChildKind::Direct {
                    writer: shared_writer,
                    reads: scope.reads,
                },
                &stop,
            )?;
            let line = super::super::carbon::AgentLine {
                id: child.selected.id.clone(),
                title: step
                    .task
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .chars()
                    .take(96)
                    .collect(),
                state: "Running".into(),
                role: super::super::carbon::AgentRole::worker(step.access),
                model: source.binding.requested_model.clone(),
                activity: String::new(),
                step: None,
                tool_calls: None,
            };
            Ok((reactor, child, step, access, line))
        };
        let (reactor, child, step, access, line) = match start() {
            Ok(value) => value,
            Err(code) => return Outcome::failed_known(code.to_owned()),
        };
        let id = child.selected.id.clone();
        let worker_id = id.clone();
        let live = self.live_delegates.clone();
        let parent = parent.to_owned();
        let operation = invocation.operation.clone();
        let control = child.runtime.handle();
        let worker_stop = stop.clone();
        let worker_count = background.then(|| active.clone());
        let run = move |mut started: Option<std::sync::mpsc::SyncSender<()>>| {
            live.send_modify(|live| {
                live.agents.insert(
                    worker_id.clone(),
                    LiveDelegate {
                        parent,
                        operation,
                        background,
                        line,
                        control: None,
                    },
                );
            });
            if let Some(count) = &worker_count { count.send_modify(|n| *n += 1); }
            let _published = PublishedAgent { id: worker_id.clone(), live: live.clone(), active: worker_count };
            reactor.block_on(run_child(child, step, &worker_stop, |receipt| {
                let action =
                    super::super::orchestration::latest_action(receipt).unwrap_or_default();
                let ChildAttemptState::Durable { request, .. } = receipt.state() else {
                    return;
                };
                live.send_if_modified(|live| {
                    let Some(agent) = live.agents.get_mut(&worker_id) else {
                        return false;
                    };
                    let newly_ready = agent.control.is_none();
                    if newly_ready {
                        agent.control = Some((control.clone(), request.clone()));
                    }
                    if !newly_ready && agent.line.activity == action {
                        return false;
                    }
                    agent.line.activity = action;
                    true
                });
                if let Some(sender) = started.take() {
                    let _ = sender.send(());
                }
            }))
        };
        if !background {
            return run(None);
        }
        let (started, accepted) = std::sync::mpsc::sync_channel(1);
        let Ok(thread) = thread::Builder::new()
            .name("ansa-direct-agent".into())
            .spawn(move || run(Some(started)))
        else {
            return Outcome::failed_known("agent_spawn".into());
        };
        if accepted.recv().is_err() {
            return thread.join().unwrap_or_else(|_| Outcome::failed_unknown());
        }
        let mut jobs = jobs.lock().unwrap_or_else(|e| e.into_inner());
        jobs.0.push(BackgroundJob {
            access,
            stop,
            thread,
        });
        drop(jobs);
        active.send_modify(|_| {});
        Outcome::succeeded(serde_json::json!({"agent_id":id,"status":"started"}).to_string())
    }

    fn control_agent(
        &self,
        parent: &str,
        invocation: &crate::tools::invocation::Invocation,
        stop: &Cancel,
    ) -> Result<serde_json::Value> {
        let id = invocation.arguments.text_field("agent_id")?;
        stop.check()?;
        if invocation.name == delegation::STEER {
            let command = CommandId(format!(
                "steer-{}",
                &crate::protocol::legacy_json_v1::sha256(invocation.operation.as_bytes())[..32]
            ));
            tokio::runtime::Builder::new_current_thread()
                .build()
                .map_err(|_| "delegation_runtime")?
                .block_on(self.steer_agent(
                    parent,
                    id,
                    command.clone(),
                    invocation.arguments.text_field("text")?,
                ))?;
            return Ok(serde_json::json!({"agent_id":id,"command":command.0,"state":"queued"}));
        }
        let active = || {
            self.live_delegates
                .borrow()
                .agents
                .get(id)
                .is_some_and(|agent| agent.parent == parent)
        };
        if invocation.arguments.field("wait")?.boolean()? {
            while active() {
                stop.check()?;
                stop.wait(Duration::from_millis(40));
            }
        }
        self.agent_archive(id, parent, None, stop)?
            .ok_or("missing_agent_archive")?
            .observation(id, invocation.arguments.usize_field("cursor")?, active())
    }

    pub(in crate::frontend) async fn steer_agent(
        &self,
        parent: &str,
        id: &str,
        command: CommandId,
        text: &str,
    ) -> Result<()> {
        let (handle, target) = self
            .live_delegates
            .borrow()
            .agents
            .get(id)
            .filter(|agent| agent.parent == parent)
            .and_then(|agent| agent.control.clone())
            .ok_or("agent_not_running")?;
        let result = handle
            .steer_assignment(RuntimeCommand {
                schema_version: 1,
                session: handle.session().clone(),
                incarnation: handle.incarnation().clone(),
                command,
                turn: "task".into(),
                payload: CommandPayload::Steer(crate::provider::contracts::Steer {
                    target,
                    text: text.into(),
                }),
            })
            .await?;
        match result {
            PostStatus::Accepted | PostStatus::Duplicate => Ok(()),
            PostStatus::QueueFull => Err("agent_inbox_full"),
            PostStatus::CommandIdLimit => Err("agent_inbox_limit"),
            _ => Err("agent_not_running"),
        }
    }

    pub(in crate::frontend) fn wait_agent_delivery(
        &self,
        parent: &str,
        id: &str,
        command: &CommandId,
        stop: &Cancel,
    ) -> Result<()> {
        let mut archive = None;
        loop {
            stop.check()?;
            let live = self.live_delegates.borrow().agents.contains_key(id);
            if let Some(current) = self.agent_archive(id, parent, archive.as_ref(), stop)? {
                archive = Some(current);
            }
            match archive.as_ref().and_then(|a| a.delivery(command)) {
                Some("delivered") => return Ok(()),
                Some("queued") if live => stop.wait(Duration::from_millis(100)),
                _ => return Err("agent_message_undelivered"),
            }
        }
    }
}

async fn run_child(
    mut child: Created,
    step: Step,
    stop: &Cancel,
    mut progress: impl FnMut(&crate::runtime::ChildAttempt),
) -> Outcome {
    let handle = child.runtime.handle();
    let submit = crate::runtime::Submit {
        text: step.task,
        mode: if step.access == Access::Read {
            crate::runtime::AgentMode::Plan
        } else {
            crate::runtime::AgentMode::Basic
        },
    };
    let command = RuntimeCommand {
        schema_version: 1,
        session: handle.session().clone(),
        incarnation: handle.incarnation().clone(),
        command: "assignment".into(),
        turn: "task".into(),
        payload: CommandPayload::Submit(submit.clone()),
    };
    let ready = child.runtime.ready().await.and_then(|()| stop.check());
    if let Err(code) = ready {
        return Outcome::failed_known(code.to_owned());
    }
    let mut cancel_sent = false;
    let result = match child.runtime.post(command.clone()).await {
        Ok(PostStatus::Accepted) => loop {
            let receipt = match handle
                .child_attempt(
                    command.command.clone(),
                    command.turn.clone(),
                    submit.clone(),
                )
                .await
            {
                Ok(receipt) => receipt,
                Err(code) => break Err(code),
            };
            if matches!(receipt.state(), ChildAttemptState::Missing) {
                return Outcome::failed_known("delegate_submit_rejected".into());
            }
            progress(&receipt);
            if stop.cancelled()
                && !cancel_sent
                && let ChildAttemptState::Durable { request, state, .. } = receipt.state()
                && !matches!(state.as_str(), "completed" | "paused" | "cancelled")
            {
                let cancel = RuntimeCommand {
                    command: "stop-assignment".into(),
                    payload: CommandPayload::Cancel(request.clone()),
                    ..command.clone()
                };
                match handle.post(cancel).await {
                    Ok(PostStatus::Accepted | PostStatus::Duplicate) => cancel_sent = true,
                    Ok(PostStatus::StaleTarget | PostStatus::QueueFull) => {}
                    _ => break Err("delegate_cancel_failed"),
                }
            }
            if let ChildAttemptState::Durable {
                state,
                quiescent: true,
                recovery_required,
                resume_required,
                final_response,
                ..
            } = receipt.state()
            {
                if *recovery_required {
                    break Err("delegate_effect_unknown");
                }
                if state == "completed" {
                    break final_response
                        .as_ref()
                        .ok_or("delegate_result_missing")
                        .and_then(|response| response.child_result())
                        .and_then(|report| {
                            serde_json::to_string(&report).map_err(|_| "delegate_result")
                        });
                }
                if *resume_required || state == "paused" || state == "cancelled" {
                    let diagnostic = receipt.pause_diagnostic().unwrap_or(state);
                    child.runtime.close_input();
                    if child.runtime.join().await.is_err() {
                        break Err("delegate_join");
                    }
                    return Outcome::failed_known(format!(
                        "{diagnostic} (session {})",
                        child.selected.id
                    ));
                }
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        },
        Ok(_) => return Outcome::failed_known("delegate_submit_rejected".into()),
        Err(code) => Err(code),
    };
    let joined = child.runtime.shutdown().await;
    match result.and_then(|report| joined.map(|()| report)) {
        Ok(report) => Outcome::succeeded(report),
        Err(code) if step.access == Access::Read => Outcome::failed_known(code.into()),
        Err(code) => Outcome::from_bytes(
            crate::provider::replay::Execution::Failed,
            crate::provider::replay::Effects::Unknown,
            format!("{code} (session {})", child.selected.id).into_bytes(),
        ),
    }
}
