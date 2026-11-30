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
        if let Some(active) = &self.active {
            active.send_modify(|n| *n -= 1);
        }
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
            let inspector = self.clone();
            let inspected_parent = parent.clone();
            let observer = self.clone();
            let observed_parent = parent.clone();
            options.delegate_scope =
                Some(crate::runtime::DelegateScope {
                    active: receiver,
                    report: Arc::new(move |id, stop| {
                        let (view, live) = observer.assignment_view(&observed_parent, id, stop)?;
                        if live {
                            return Err("agent_still_running");
                        }
                        let report = view.report.as_ref().map(|report| {
                            serde_json::json!({
                                "status": report.status,
                                "summary": crate::context::token_prefix(&report.summary, 500),
                                "findings": super::super::orchestration::report_excerpts(report),
                            })
                        });
                        Json::parse(&serde_json::json!({
                        "agent_id": id, "state": view.state, "active": false, "report": report,
                            "unknown_operation": view.unknown_operation,
                    }).to_string())
                    }),
                    inspect_writer: Arc::new(move |id, origin, stop| {
                        inspector.inspect_agent_writer(&inspected_parent, id, origin, stop)
                    }),
                    cancel: Arc::new(move || {
                        // The tool executor holds this lock only for admission and publication.
                        // If publication is in progress, its worker/registry update wakes the owner.
                        if let Ok(jobs) = scope.try_lock() {
                            for job in &jobs.0 {
                                job.stop.cancel();
                            }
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
                    origin: background.then(|| invocation.operation.clone()),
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
            if let Some(count) = &worker_count {
                count.send_modify(|n| *n += 1);
            }
            let _published = PublishedAgent {
                id: worker_id.clone(),
                live: live.clone(),
                active: worker_count,
            };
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
    ) -> Result<Outcome> {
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
            return Ok(Outcome::succeeded(
                serde_json::json!({"agent_id":id,"command":command.0,"state":"queued"}).to_string(),
            ));
        }
        if invocation.arguments.field("wait")?.boolean()? {
            while self.assignment_is_live(parent, id) {
                stop.check()?;
                stop.wait(Duration::from_millis(40));
            }
        }
        let (view, live) = self.assignment_view(parent, id, stop)?;
        view.status_outcome(id, invocation.arguments.usize_field("cursor")?, live)
    }

    fn assignment_is_live(&self, parent: &str, id: &str) -> bool {
        self.live_delegates
            .borrow()
            .agents
            .get(id)
            .is_some_and(|agent| agent.parent == parent)
    }

    fn inspect_agent_writer(
        &self,
        parent: &str,
        id: &str,
        origin: &str,
        stop: &Cancel,
    ) -> Result<(bool, Option<String>)> {
        let observed = self
            .assignment_view(parent, id, stop)
            .and_then(|(view, live)| {
                if view
                    .origin_operation
                    .as_deref()
                    .is_some_and(|saved| saved != origin)
                {
                    return Err("agent_origin_mismatch");
                }
                Ok((live, view.unknown_operation.clone()))
            });
        // A child with a failed journal can still be finishing a dispatched write.
        // Keep the live fence until its worker has shut down and left the active set.
        if observed.is_err() && self.assignment_is_live(parent, id) {
            return Ok((true, Some(origin.into())));
        }
        observed
    }

    pub(super) fn assignment_view(
        &self,
        parent: &str,
        id: &str,
        stop: &Cancel,
    ) -> Result<(Arc<crate::runtime::AssignmentView>, bool)> {
        loop {
            stop.check()?;
            let member = self
                .live_delegates
                .borrow()
                .agents
                .get(id)
                .filter(|helper| helper.parent == parent)
                .map(|helper| helper.control.clone());
            let Some(control) = member else {
                break;
            };
            let Some((handle, target)) = control else {
                // Admission has published the id, but the child has not accepted its assignment.
                stop.wait(Duration::from_millis(10));
                continue;
            };
            let reactor = tokio::runtime::Builder::new_current_thread()
                .build()
                .map_err(|_| "delegation_runtime")?;
            match reactor.block_on(handle.assignment_view(target)) {
                Ok(view) => return Ok((Arc::new(view), true)),
                Err("runtime_closed") => stop.wait(Duration::from_millis(10)),
                Err(code) => return Err(code),
            }
        }
        // A settled assignment has no active writer. Cache one frozen projection per worker slot
        // so moving its read cursor need only validate the captured journal part identities.
        let previous = self
            .assignment_cache
            .lock()
            .map_err(|_| "agent_registry")?
            .iter()
            .find(|(p, c, _)| p == parent && c == id)
            .map(|(_, _, archived)| archived.clone());
        let archived = match self.agent_archive(id, parent, previous.as_ref(), stop)? {
            Some(archived) => {
                let mut cache = self.assignment_cache.lock().map_err(|_| "agent_registry")?;
                cache.retain(|(p, c, _)| p != parent || c != id);
                if cache.len() >= crate::orchestration::plan::ACTIVE_CHILDREN {
                    cache.pop_front();
                }
                cache.push_back((parent.into(), id.into(), archived.clone()));
                archived
            }
            None => previous.ok_or("missing_agent_archive")?,
        };
        Ok((
            archived.assignment.ok_or("agent_assignment_not_found")?,
            false,
        ))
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
        require_sent: bool,
        stop: &Cancel,
    ) -> Result<()> {
        loop {
            let (view, live) = self.assignment_view(parent, id, stop)?;
            match view.delivery(command) {
                Some("delivered") => return Ok(()),
                Some("included") if !require_sent => return Ok(()),
                Some("included") if !live => return Err("provider_send_unconfirmed"),
                // Admission may have replied before its journal append reaches the projection.
                None | Some("queued" | "included") if live => stop.wait(Duration::from_millis(100)),
                _ => return Err("agent_message_undelivered"),
            }
        }
    }
}

#[cfg(test)]
#[test]
fn unavailable_live_assignment_keeps_writer_fenced() {
    let root = std::env::temp_dir().join(format!(
        "ansa-unavailable-assignment-{}",
        crate::auth::pkce::random_token(16).unwrap()
    ));
    ansa_linux::fs::create_private(&root).unwrap();
    let settings = crate::config::load_agent_settings(&root, &root).unwrap();
    let binding = app::binding();
    let epoch = agent_epoch(&settings).unwrap();
    let factory = Factory::new(
        settings,
        root.join("auth"),
        true,
        binding.account.clone(),
        None,
    );
    let tools = crate::tools::registry::Registry::new().snapshot();
    let request = Request::new(binding, epoch, tools.advertisement().clone(), vec![]).unwrap();
    let mut child = Runtime::new(
        "helper".into(),
        request,
        tools,
        Arc::new(|_, _, _| Err("unexpected_generation")),
        Limits::default(),
        Options::default(),
    )
    .unwrap();
    let reactor = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    reactor.block_on(child.ready()).unwrap();
    let id = "helper";
    let parent = "parent";
    let origin = "run:op:1";
    factory.live_delegates.send_modify(|live| {
        live.agents.insert(
            id.into(),
            LiveDelegate {
                parent: parent.into(),
                operation: origin.into(),
                background: true,
                line: super::super::carbon::AgentLine {
                    id: id.into(),
                    title: String::new(),
                    state: String::new(),
                    role: super::super::carbon::AgentRole::Implementation,
                    model: String::new(),
                    activity: String::new(),
                    step: None,
                    tool_calls: None,
                },
                control: Some((child.handle(), "unavailable".into())),
            },
        );
    });
    let stop = Cancel::default();
    assert!(matches!(
        factory.assignment_view(parent, id, &stop),
        Err("agent_assignment_unavailable")
    ));
    assert_eq!(
        factory.inspect_agent_writer(parent, id, origin, &stop),
        Ok((true, Some(origin.into())))
    );
    reactor.block_on(child.shutdown()).unwrap();
    factory.live_delegates.send_modify(|live| {
        live.agents.remove(id);
    });
    assert!(
        factory
            .inspect_agent_writer(parent, id, origin, &stop)
            .is_err()
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(test)]
#[test]
fn archived_assignment_over_64_mib_keeps_its_report_across_cursors() {
    struct TestDirectory(PathBuf);
    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let root = TestDirectory(std::env::temp_dir().join(format!(
        "ansa-large-assignment-{}",
        crate::auth::pkce::random_token(16).unwrap()
    )));
    ansa_linux::fs::create_private(&root.0).unwrap();
    let settings = crate::config::load_agent_settings(&root.0, &root.0).unwrap();
    let binding = app::binding();
    let factory = Factory::new(
        settings,
        root.0.join("auth"),
        true,
        binding.account.clone(),
        None,
    );
    let catalog = factory.settings.catalog(factory.profile()).unwrap();
    let parent = catalog.create_kind("main", None).unwrap();
    let source = Request::new(
        binding,
        agent_epoch(&factory.settings).unwrap(),
        crate::tools::registry::Registry::new()
            .snapshot()
            .advertisement()
            .clone(),
        vec![],
    )
    .unwrap();
    let stop = Cancel::default();
    let step = Step {
        id: "delegate".into(),
        task: "Direct fixture physical task".into(),
        access: Access::Read,
        paths: vec![],
        depends_on: vec![],
        acceptance: String::new(),
    };
    let child = factory
        .create_orchestration_child(
            &parent.id,
            &factory.settings.cwd,
            &step,
            &source,
            None,
            &[],
            ChildKind::Direct {
                writer: None,
                reads: vec![],
                origin: Some("fixture-origin".into()),
            },
            &stop,
        )
        .unwrap();
    let id = child.selected.id.clone();
    let directory = child.selected.directory.clone();
    let outcome = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
        .block_on(run_child(child, step, &stop, |_| {}));
    assert_eq!(
        outcome.execution(),
        crate::provider::replay::Execution::Succeeded
    );
    let mut writer = Journal::open(&directory, |_| Ok(()), None).unwrap();
    let padding = Json::string(&"x".repeat(1024 * 1024)).unwrap();
    for n in 0..65 {
        writer
            .append(
                &Json::object(vec![
                    ("kind", Json::string("autocompact_selected").unwrap()),
                    ("command", Json::string(&format!("padding-{n}")).unwrap()),
                    ("autocompact_percent", Json::parse("50").unwrap()),
                    ("padding", padding.clone()),
                ])
                .unwrap(),
            )
            .unwrap();
    }
    drop(writer);
    let (first, live) = factory.assignment_view(&parent.id, &id, &stop).unwrap();
    assert!(!live);
    let (next, live) = factory.assignment_view(&parent.id, &id, &stop).unwrap();
    assert!(!live && Arc::ptr_eq(&first, &next));
    let end = first.observation(&id, 0, false).unwrap()["next_cursor"]
        .as_u64()
        .unwrap() as usize;
    assert_eq!(
        next.observation(&id, end, live).unwrap()["report"]["summary"],
        "A person needs to be present."
    );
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
