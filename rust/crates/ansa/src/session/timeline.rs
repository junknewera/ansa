//! Read-only projection of acknowledged records, including public tool detail.
//! It never supplies provider context and never exposes encrypted reasoning.
use super::{
    Result, codec_v1,
    transcript::{Entry, Page, ToolDetail, ToolPhase, Transcript},
};
use crate::{
    protocol::json::Json,
    provider::contracts::{AgentMode, GetTranscript, RequestId, TurnId},
};
use std::collections::BTreeMap;

fn delegate_notice(
    task: &str,
    result: &crate::provider::replay::ToolResult,
) -> (&'static str, String) {
    use crate::provider::{
        contracts::valid_id,
        replay::{Effects, Execution},
        structured::{ChildResult, ChildStatus},
    };
    let output = result.output();
    if result.effects() == Effects::KnownResult
        && result.execution() == Execution::Succeeded
        && let Ok(report) = serde_json::from_str::<ChildResult>(output)
    {
        let status = match report.status {
            ChildStatus::Completed => "done",
            ChildStatus::Blocked => "blocked",
            ChildStatus::ChangesRequested => "needs changes",
        };
        let summary = report.summary.trim().lines().next().unwrap_or_default();
        return (
            "delegate",
            format!("Agent {status} · {task}\n{summary:.192}"),
        );
    }
    let status = match (result.effects(), result.execution()) {
        (Effects::Unknown, _) => "outcome unknown",
        (_, Execution::Cancelled) => "cancelled",
        (_, Execution::Failed) if output.starts_with("cancelled (session ") => "cancelled",
        (_, Execution::Denied) => "denied",
        (_, Execution::Failed) if output.contains(" (session ") => "paused",
        _ => "error",
    };
    let parsed = Json::parse(output).ok();
    let code = parsed
        .as_ref()
        .and_then(|value| value.text_field("error").ok())
        .unwrap_or_else(|| {
            output
                .split_once(" (session ")
                .map_or(output, |(code, _)| code)
        });
    let mut text = format!("Agent {status} · {task}");
    if valid_id(code) && code != status {
        text.push('\n');
        text.push_str(code);
    }
    ("delegate_error", text)
}

impl ToolDetail {
    fn save(&self) -> Result<Json> {
        let (execution, effects) = match self.phase {
            ToolPhase::Prepared => (4, 0),
            ToolPhase::Finished { execution, effects } => (execution as usize, effects as usize),
        };
        Json::object(vec![
            ("operation", Json::string(&self.operation)?),
            ("name", Json::string(&self.name)?),
            ("call", Json::string(&self.call)?),
            ("purpose", Json::string(&self.purpose)?),
            ("target", Json::string(&self.target)?),
            ("execution", super::num(execution)?),
            ("effects", super::num(effects)?),
            ("content_start", super::num(self.content_start)?),
            (
                "continued",
                Json::parse(if self.continued { "true" } else { "false" })?,
            ),
            (
                "last_chunk",
                Json::parse(if self.last_chunk { "true" } else { "false" })?,
            ),
        ])
    }
    fn load(value: &Json, text: &str) -> Result<Self> {
        use crate::provider::replay::{Effects, Execution};
        let operation = value.text_field("operation")?;
        let name = value.text_field("name")?;
        let call = value.text_field("call")?;
        let purpose = value.text_field("purpose")?;
        let target = value.text_field("target")?;
        let content_start = value.usize_field("content_start")?;
        if !text.is_char_boundary(content_start) {
            return Err("fork_timeline_tool");
        }
        let effects = match value.usize_field("effects")? {
            0 => Effects::NotStarted,
            1 => Effects::KnownResult,
            2 => Effects::Unknown,
            _ => return Err("fork_timeline_tool"),
        };
        let phase = match value.usize_field("execution")? {
            4 if effects == Effects::NotStarted => ToolPhase::Prepared,
            n => ToolPhase::Finished {
                execution: match n {
                    0 => Execution::Succeeded,
                    1 => Execution::Failed,
                    2 => Execution::Cancelled,
                    3 => Execution::Denied,
                    _ => return Err("fork_timeline_tool"),
                },
                effects,
            },
        };
        let result = Self {
            operation: operation.into(),
            name: name.into(),
            call: call.into(),
            purpose: purpose.into(),
            target: target.into(),
            phase,
            content_start,
            continued: value.field("continued")?.boolean()?,
            last_chunk: value.field("last_chunk")?.boolean()?,
        };
        if !result.display_valid() || result.display_bytes() + text.len() > 256 * 1024 {
            return Err("fork_timeline_tool_limit");
        }
        Ok(result)
    }
}

#[derive(Clone, Debug)]
pub struct Timeline {
    entries: Transcript,
    conversation: Transcript,
    latest_draft: Option<(TurnId, ring::digest::Digest)>,
    turn: TurnId,
    request: RequestId,
    mode: AgentMode,
    draft: bool,
    plan_only: bool,
    final_text: String,
    names: BTreeMap<String, ToolDetail>,
    purposes: BTreeMap<String, std::sync::Arc<str>>,
    pending: BTreeMap<String, String>,
}

pub(crate) fn draft_material(row: &Entry) -> bool {
    row.role == "assistant"
        && row.state != "plan_only"
        && (row.state == "plan_draft" || row.turn.0.starts_with("draft-"))
}

pub(crate) fn conversation_row(row: &Entry) -> bool {
    (matches!(row.role.as_str(), "user" | "assistant" | "reasoning")
        || (row.role == "notice" && matches!(row.state.as_str(), "delegate" | "delegate_error")))
        && !(row.role == "user" && row.turn.0.starts_with("draft-revise-"))
        && !draft_material(row)
}

fn conversation_tool(row: &Entry) -> bool {
    row.role == "tool_result"
        && !row.turn.0.starts_with("draft-")
        && row
            .tool
            .as_ref()
            .is_some_and(|tool| !tool.continued && tool.name != crate::tools::delegation::NAME)
}

fn compact_tool_result(detail: &mut ToolDetail, text: &str) -> String {
    let Some(output) = text
        .get(detail.content_start..)
        .and_then(|text| Json::parse_with_limits(text, 128 * 1024, 64, 131072).ok())
    else {
        return String::new();
    };
    if matches!(detail.name.as_str(), "read_skill" | "read_skill_page")
        && let Ok(name) = output.text_field("name")
    {
        detail.target = name.chars().take(64).collect();
    }
    let mut fields = Vec::new();
    for key in [
        "cleanup_unknown",
        "cleanup_complete",
        "timed_out",
        "cancelled",
        "truncated",
    ] {
        if let Ok(value) = output.field(key)
            && value.boolean().is_ok()
        {
            fields.push((key, value.clone()));
        }
    }
    if let Ok(code) = output.field("exit_code")
        && code.dump().parse::<i32>().is_ok()
    {
        fields.push(("exit_code", code.clone()));
        if detail.name == crate::terminal_host::tools::EXEC
            && code.dump() != "0"
            && let Ok(output) = output.text_field("output")
            && let Some(line) = output
                .lines()
                .map(str::trim)
                .find(|line| line.starts_with("error") || line.starts_with("fatal:"))
                .or_else(|| output.lines().map(str::trim).find(|line| !line.is_empty()))
        {
            let diagnostic: String = line.chars().take(72).collect();
            if let Ok(diagnostic) = Json::string(&diagnostic) {
                fields.push(("diagnostic", diagnostic));
            }
        }
    }
    if output.text_field("status") == Ok("instructions_required") {
        fields.push((
            "status",
            Json::string("instructions_required").expect("constant"),
        ));
    }
    if output.has("error") {
        let error = match output.text_field("error") {
            Ok("cancelled") => "cancelled",
            Ok(code @ ("terminal_read_lease" | "terminal_workspace_quarantined"))
                if detail.name == crate::terminal_host::tools::EXEC =>
            {
                code
            }
            _ => "error",
        };
        fields.push(("error", Json::string(error).expect("constant")));
    }
    Json::object(fields).map_or_else(|_| String::new(), |status| status.dump())
}

fn is_draft_question(role: &str, turn: &TurnId) -> bool {
    role == "user" && turn.0.starts_with("draft-") && !turn.0.starts_with("draft-revise-")
}

fn draft_question(row: &Entry) -> bool {
    is_draft_question(&row.role, &row.turn)
}

impl Default for Timeline {
    fn default() -> Self {
        Self {
            entries: Transcript::default(),
            conversation: Transcript::default(),
            latest_draft: None,
            turn: "idle".into(),
            request: "idle".into(),
            mode: AgentMode::Basic,
            draft: false,
            plan_only: false,
            final_text: String::new(),
            names: BTreeMap::new(),
            purposes: BTreeMap::new(),
            pending: BTreeMap::new(),
        }
    }
}
impl Timeline {
    pub(crate) fn current_tool(
        &self,
        turn: &TurnId,
        request: &RequestId,
        operation: &str,
    ) -> Option<&ToolDetail> {
        if &self.turn != turn || &self.request != request {
            return None;
        }
        self.names.get(operation)
    }
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    pub fn page(&self, query: GetTranscript) -> Page {
        self.entries.page(query)
    }
    pub(crate) fn conversation_len(&self) -> usize {
        self.conversation.len()
    }
    pub(crate) fn conversation_page(&self, query: GetTranscript) -> Page {
        self.conversation.page(query)
    }
    pub fn save(&self) -> Result<Json> {
        let mut entries = Vec::new();
        let mut offset = 0;
        let mut bytes = 0;
        while offset < self.len() {
            let page = self.page(GetTranscript {
                before: offset,
                limit: 64,
                forward: true,
            });
            for entry in page.entries {
                bytes += entry.text.len();
                if bytes > 8 * 1024 * 1024 || entries.len() >= 65536 {
                    return Err("fork_timeline_limit");
                }
                let mut fields = vec![
                    ("turn", Json::string(&entry.turn.0)?),
                    ("request", Json::string(&entry.request.0)?),
                    ("role", Json::string(&entry.role)?),
                    ("text", Json::string(&entry.text)?),
                    ("state", Json::string(&entry.state)?),
                    (
                        "mode",
                        Json::string(if entry.mode.read_only() {
                            "plan"
                        } else {
                            "basic"
                        })?,
                    ),
                ];
                if let Some(tool) = &entry.tool {
                    fields.push(("tool", tool.save()?));
                    bytes += tool.display_bytes();
                    if bytes > 8 * 1024 * 1024 {
                        return Err("fork_timeline_limit");
                    }
                }
                entries.push(Json::object(fields)?);
            }
            if page.end <= offset {
                return Err("fork_timeline_page");
            }
            offset = page.end;
        }
        Json::array(entries)
    }
    pub fn load(value: &Json) -> Result<Self> {
        use crate::provider::contracts::valid_id;
        let entries = value.elements()?;
        if entries.len() > 65536 {
            return Err("fork_timeline_limit");
        }
        let mut result = Self::default();
        let mut bytes = 0;
        let mut decoded = Vec::new();
        for entry in entries {
            let turn = entry.text_field("turn")?;
            let request = entry.text_field("request")?;
            let role = entry.text_field("role")?;
            let text = entry.text_field("text")?;
            let state = entry.text_field("state")?;
            bytes += text.len();
            if !valid_id(turn)
                || !valid_id(request)
                || !matches!(
                    role,
                    "user" | "assistant" | "tool" | "tool_result" | "reasoning" | "notice"
                )
                || text.len() > 128 * 1024
                || bytes > 8 * 1024 * 1024
                || state.len() > 64
            {
                return Err("fork_timeline_entry");
            }
            let mode = match entry.text_field("mode")? {
                "basic" => AgentMode::Basic,
                "plan" => AgentMode::Plan,
                _ => return Err("session_mode"),
            };
            let tool = if entry.has("tool") {
                let tool = ToolDetail::load(entry.field("tool")?, text)?;
                if !matches!(role, "tool" | "tool_result")
                    || (role == "tool") != matches!(tool.phase, ToolPhase::Prepared)
                {
                    return Err("fork_timeline_tool");
                }
                bytes += tool.display_bytes();
                if bytes > 8 * 1024 * 1024 {
                    return Err("fork_timeline_limit");
                }
                Some(std::sync::Arc::new(tool))
            } else {
                None
            };
            decoded.push(Entry {
                turn: turn.into(),
                request: request.into(),
                role: role.into(),
                text: text.into(),
                state: state.into(),
                mode,
                tool,
            });
        }
        let mut entries = decoded.into_iter().peekable();
        while let Some(entry) = entries.next() {
            if draft_question(&entry) {
                let turn = entry.turn.clone();
                let mut chunks = vec![entry];
                while entries
                    .peek()
                    .is_some_and(|next| next.turn == turn && draft_question(next))
                {
                    chunks.extend(entries.next());
                }
                let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
                for chunk in &chunks {
                    hash.update(chunk.text.as_bytes());
                }
                let visible = result.record_draft(&turn, hash.finish());
                for chunk in chunks {
                    result.append_entry(chunk, visible, None);
                }
            } else if conversation_tool(&entry)
                && let Some(tool) = &entry.tool
                && !tool.last_chunk
            {
                let mut chunks = vec![entry];
                while let Some(previous) = chunks.last()
                    && let Some(tool) = &previous.tool
                    && !tool.last_chunk
                    && entries.peek().is_some_and(|next| {
                        next.request == previous.request
                            && next.role == previous.role
                            && next.tool.as_ref().is_some_and(|next_tool| {
                                next_tool.continued && next_tool.operation == tool.operation
                            })
                    })
                {
                    chunks.extend(entries.next());
                }
                let text = chunks
                    .iter()
                    .map(|chunk| chunk.text.as_str())
                    .collect::<String>();
                for chunk in chunks {
                    result.append_entry(chunk, true, Some(&text));
                }
            } else {
                result.append_entry(entry, true, None);
            }
        }
        Ok(result)
    }
    fn record_draft(&mut self, turn: &TurnId, digest: ring::digest::Digest) -> bool {
        let fresh = self
            .latest_draft
            .as_ref()
            .is_none_or(|(previous, hash)| previous == turn || hash.as_ref() != digest.as_ref());
        self.latest_draft = Some((turn.clone(), digest));
        fresh
    }
    fn append_entry(&mut self, entry: Entry, visible: bool, full_text: Option<&str>) {
        let entry = std::sync::Arc::new(entry);
        if visible && conversation_row(&entry) {
            if !draft_question(&entry) && matches!(entry.role.as_str(), "assistant" | "user") {
                self.latest_draft = None;
            }
            self.conversation.append_shared(entry.clone());
        } else if visible
            && conversation_tool(&entry)
            && let Some(detail) = &entry.tool
        {
            let mut detail = (**detail).clone();
            let text = compact_tool_result(&mut detail, full_text.unwrap_or(&entry.text));
            if detail.name.starts_with("terminal_")
                && detail.name != crate::terminal_host::tools::EXEC
            {
                detail.target.clear();
            }
            self.conversation.append(Entry {
                turn: entry.turn.clone(),
                request: entry.request.clone(),
                role: entry.role.clone(),
                state: entry.state.clone(),
                mode: entry.mode,
                text,
                tool: Some(std::sync::Arc::new(ToolDetail {
                    purpose: "".into(),
                    content_start: 0,
                    last_chunk: true,
                    ..detail
                })),
            });
        }
        self.entries.append_shared(entry);
    }
    fn append(&mut self, role: &str, text: String, state: &str) {
        self.append_tool(role, text, state, None);
    }
    fn append_tool(&mut self, role: &str, text: String, state: &str, tool: Option<ToolDetail>) {
        // An oversized custom descriptor keeps its lossless plain projection.
        // Typed display metadata must fit alongside at least one UTF-8 scalar.
        let tool = tool.filter(ToolDetail::display_valid);
        let chunk_limit =
            (128 * 1024).min(256 * 1024 - tool.as_ref().map_or(0, ToolDetail::display_bytes));
        let visible = if is_draft_question(role, &self.turn) {
            let turn = self.turn.clone();
            self.record_draft(
                &turn,
                ring::digest::digest(&ring::digest::SHA256, text.as_bytes()),
            )
        } else {
            true
        };
        // Arguments and summaries may exceed a page entry, and tool output
        // may fill its whole native limit before the display prefix is added.
        // Split the projection losslessly; provider-native history is untouched.
        let mut remaining = text.as_str();
        let mut offset = 0;
        loop {
            let mut end = remaining.len().min(chunk_limit);
            while !remaining.is_char_boundary(end) {
                end -= 1;
            }
            self.append_entry(
                Entry {
                    turn: self.turn.clone(),
                    request: self.request.clone(),
                    role: role.into(),
                    text: remaining[..end].into(),
                    state: state.into(),
                    mode: self.mode,
                    tool: tool.as_ref().map(|tool| {
                        let mut detail = tool.clone();
                        detail.content_start = detail.content_start.saturating_sub(offset).min(end);
                        detail.continued = offset > 0;
                        detail.last_chunk = offset + end == text.len();
                        std::sync::Arc::new(detail)
                    }),
                },
                visible,
                Some(&text),
            );
            remaining = &remaining[end..];
            offset += end;
            if remaining.is_empty() {
                break;
            }
        }
    }
    /// Called only after the canonical reducer accepts this record.
    pub fn observe(&mut self, event: &Json) -> Result<()> {
        match event.text_field("kind")? {
            "queued" => {
                self.pending.insert(
                    event.text_field("command")?.into(),
                    event.text_field("text")?.into(),
                );
            }
            "side_reply" | "terminal_status" => {
                let question = self
                    .pending
                    .remove(event.text_field("command")?)
                    .ok_or("session_side_reply")?;
                self.append("user", question, "delivered");
                let answer = if event.text_field("kind")? == "terminal_status" {
                    event.text_field("text")?.to_owned()
                } else {
                    codec_v1::response_text(&codec_v1::load_response(event.field("response")?)?)?
                };
                self.append("assistant", answer, "delivered");
            }
            kind @ ("steered" | "steer_rejected") => {
                for command in event.field("commands")?.elements()? {
                    if let Some(text) = self.pending.remove(command.text()?) {
                        self.append(
                            "user",
                            text,
                            if kind == "steered" {
                                "delivered"
                            } else {
                                "rejected"
                            },
                        );
                    }
                }
                if kind == "steered" {
                    self.final_text.clear();
                }
            }
            "accepted" => {
                self.turn = event.text_field("turn")?.into();
                self.request = event.text_field("request")?.into();
                self.draft = event.has("draft");
                self.plan_only = false;
                self.mode = if event.has("mode") && event.text_field("mode")? == "plan" {
                    AgentMode::Plan
                } else {
                    AgentMode::Basic
                };
                self.final_text.clear();
                self.names.clear();
                self.purposes.clear();
                let text = event.text_field("text")?;
                let displayed = if event.has("handoff") {
                    if let Ok(report) = Json::parse(text)
                        && report.text_field("orchestration_outcome") == Ok("stopped")
                        && let (Ok(step), Ok(reason)) =
                            (report.text_field("task_id"), report.text_field("reason"))
                    {
                        self.append("notice", format!("Stopped at {step} · {reason}"), "blocked");
                    }
                    super::state::displayed_handoff_question(text)
                } else {
                    Some(text.to_owned())
                };
                if let Some(displayed) = displayed {
                    self.append("user", displayed, "accepted");
                }
            }
            "response" => {
                let response = codec_v1::load_response(event.field("response")?)?;
                self.plan_only = self.draft
                    && response
                        .orchestration_plan()
                        .is_ok_and(|plan| plan.is_plan_only());
                self.purposes = response
                    .request()
                    .tools
                    .descriptors
                    .iter()
                    .map(|tool| {
                        (
                            tool.name.clone(),
                            std::sync::Arc::from(tool.description.as_str()),
                        )
                    })
                    .collect();
                self.final_text = if response.calls().is_empty()
                    && response.request().final_format()
                        == Some(crate::provider::structured::FinalFormat::ChildResult)
                {
                    let result = response.child_result()?;
                    let mut text = result.summary;
                    for finding in result.findings {
                        text.push_str("\n- ");
                        text.push_str(&finding);
                    }
                    text
                } else {
                    super::state::display_response(&response)?
                };
                for item in response.items() {
                    let item = item.value();
                    if item.text_field("type")? == "reasoning" && item.has("summary") {
                        let mut text = String::new();
                        for part in item.field("summary")?.elements()? {
                            if part.text_field("type")? == "summary_text" {
                                if !text.is_empty() {
                                    text.push('\n');
                                }
                                text.push_str(part.text_field("text")?);
                            }
                        }
                        if !text.is_empty() {
                            self.append("reasoning", text, "confirmed");
                        }
                    }
                }
                if !response.calls().is_empty()
                    && !self.draft
                    && matches!(
                        response.request().final_format(),
                        None | Some(crate::provider::structured::FinalFormat::ChildResult)
                    )
                    && !self.final_text.trim().is_empty()
                {
                    let text = std::mem::take(&mut self.final_text);
                    self.append("assistant", text, "confirmed");
                }
            }
            "intent" => {
                let invocation = codec_v1::Invocation::load(event.field("invocation")?)?;
                let purpose = self
                    .purposes
                    .get(&invocation.name)
                    .cloned()
                    .unwrap_or_default();
                let prefix = format!(
                    "{} (prepared)\n{}\n{}\n",
                    invocation.name, purpose, invocation.operation
                );
                let mut target = ["command", "path", "query"]
                    .iter()
                    .filter_map(|field| invocation.arguments.text_field(field).ok())
                    .map(|value| value.chars().take(160).collect::<String>())
                    .collect::<Vec<_>>()
                    .join(" · ");
                if target.is_empty()
                    && let Ok(argv) = invocation.arguments.field("argv").and_then(Json::elements)
                {
                    target = argv
                        .iter()
                        .take(16)
                        .filter_map(|arg| arg.text().ok())
                        .map(|arg| {
                            let arg: String = arg.chars().take(160).collect();
                            if arg.chars().any(char::is_whitespace) {
                                Json::string(&arg).map_or(arg.clone(), |value| value.dump())
                            } else {
                                arg
                            }
                        })
                        .collect::<Vec<_>>()
                        .join(" ");
                    if let Ok(cwd) = invocation.arguments.text_field("cwd") {
                        target.push_str(" · ");
                        target.extend(cwd.chars().take(80));
                    }
                }
                let target: String = target.chars().take(480).collect();
                let target = if invocation.name == crate::tools::delegation::NAME {
                    invocation
                        .arguments
                        .text_field("task")
                        .unwrap_or_default()
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .chars()
                        .take(96)
                        .collect()
                } else {
                    target
                };
                let detail = ToolDetail {
                    operation: invocation.operation.clone(),
                    name: invocation.name,
                    call: invocation.call,
                    purpose,
                    target,
                    phase: ToolPhase::Prepared,
                    content_start: prefix.len(),
                    continued: false,
                    last_chunk: true,
                };
                self.names.insert(invocation.operation, detail.clone());
                self.append_tool(
                    "tool",
                    format!("{prefix}{}", invocation.arguments.dump()),
                    "intent",
                    Some(detail),
                );
            }
            "outcome" => {
                let result = codec_v1::SavedResult::load(event.field("result")?)?;
                let mut detail = self
                    .names
                    .get(result.result.operation_id())
                    .cloned()
                    .unwrap_or_else(|| ToolDetail {
                        operation: result.result.operation_id().into(),
                        name: "tool".into(),
                        call: result.result.call_id().into(),
                        purpose: "".into(),
                        target: String::new(),
                        phase: ToolPhase::Prepared,
                        content_start: 0,
                        continued: false,
                        last_chunk: true,
                    });
                let prefix = format!(
                    "{} {:?} {:?}\n",
                    detail.name,
                    result.result.execution(),
                    result.result.effects()
                );
                detail.phase = ToolPhase::Finished {
                    execution: result.result.execution(),
                    effects: result.result.effects(),
                };
                detail.content_start = prefix.len();
                self.names.insert(detail.operation.clone(), detail.clone());
                if detail.name == crate::tools::delegation::NAME && result.dispatched {
                    let (state, text) = delegate_notice(&detail.target, &result.result);
                    self.append("notice", text, state);
                }
                self.append_tool(
                    "tool_result",
                    format!("{prefix}{}", result.result.output()),
                    "finished",
                    Some(detail),
                );
            }
            "pause" if event.has("agent_write") => {
                let writer = event.field("agent_write")?;
                self.append(
                    "notice",
                    format!(
                        "Agent {} stopped with an unknown write outcome ({})",
                        writer.text_field("agent_id")?,
                        writer.text_field("unknown_operation")?
                    ),
                    "paused",
                );
            }
            "resume" if event.has("unknown_operation") => {
                let operation = event.text_field("unknown_operation")?;
                if let Some(detail) = self.names.get_mut(operation)
                    && detail.phase == ToolPhase::Prepared
                {
                    use crate::provider::replay::{Effects, Execution};
                    let prefix = format!("{} Failed Unknown\n", detail.name);
                    detail.phase = ToolPhase::Finished {
                        execution: Execution::Failed,
                        effects: Effects::Unknown,
                    };
                    detail.content_start = prefix.len();
                    let detail = detail.clone();
                    self.append_tool(
                        "tool_result",
                        format!("{prefix}{}", codec_v1::UNRESOLVED_TOOL_OUTPUT),
                        "finished",
                        Some(detail),
                    );
                }
            }
            "done" => {
                let text = std::mem::take(&mut self.final_text);
                let state = if self.plan_only {
                    "plan_only"
                } else if self.draft {
                    "plan_draft"
                } else {
                    "completed"
                };
                self.append("assistant", text, state);
            }
            "cancel" => {
                if event.has("dismissed") {
                    for command in event.field("dismissed")?.elements()? {
                        if let Some(text) = self.pending.remove(command.text()?) {
                            self.append("user", text, "cancelled");
                        }
                    }
                }
                self.append("notice", "Current step stopped".into(), "cancelled");
            }
            _ => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        frontend::app,
        provider::request::{Epoch, Request},
    };
    #[test]
    fn delegate_errors_keep_effects_and_hide_raw_executor_output() {
        use crate::provider::replay::{Effects, Execution, ToolResult};
        for (execution, effects, output, expected) in [
            (
                Execution::Failed,
                Effects::KnownResult,
                "cancelled (session abc)",
                "Agent cancelled · test",
            ),
            (
                Execution::Failed,
                Effects::Unknown,
                r#"{"error":"executor_failure","detail":"private data"}"#,
                "Agent outcome unknown · test\nexecutor_failure",
            ),
            (
                Execution::Failed,
                Effects::KnownResult,
                "terminal_workspace_quarantined (session test-session)",
                "Agent paused · test\nterminal_workspace_quarantined",
            ),
            (
                Execution::Cancelled,
                Effects::NotStarted,
                "arbitrary output",
                "Agent cancelled · test",
            ),
        ] {
            let result = ToolResult::new(
                "op".into(),
                "call".into(),
                output.into(),
                execution,
                effects,
            );
            assert_eq!(
                delegate_notice("test", &result),
                ("delegate_error", expected.into())
            );
        }
    }

    #[test]
    fn command_target_uses_the_production_argv_and_cwd_contract() {
        let mut timeline = Timeline::default();
        timeline.observe(&Json::parse(r#"{"kind":"intent","invocation":{"operation":"run:op:1","call":"call","name":"run_command","revision":"1","arguments":{"argv":["sh","-c","printf hello"],"cwd":"src"}}}"#).unwrap()).unwrap();
        let page = timeline.page(GetTranscript {
            before: 0,
            limit: 1,
            forward: true,
        });
        let target = &page.entries[0].tool.as_ref().unwrap().target;
        assert!(
            target.contains("sh -c \"printf hello\"") && target.contains("src"),
            "{target}"
        );
    }
    #[test]
    fn tool_metadata_roundtrips_chunked_unicode_and_accepts_legacy_fork_rows() {
        let mut timeline = Timeline::default();
        let payload = "界".repeat(100_000);
        let detail = ToolDetail {
            operation: "run:op:1".into(),
            name: "read_file".into(),
            call: "call".into(),
            purpose: "Read file purpose".into(),
            target: "src/界.rs".into(),
            phase: ToolPhase::Prepared,
            content_start: 4,
            continued: false,
            last_chunk: true,
        };
        timeline.append_tool("tool", format!("raw\n{payload}"), "intent", Some(detail));
        let restored = Timeline::load(&timeline.save().unwrap()).unwrap();
        let mut offset = 0;
        let mut seen = String::new();
        while offset < restored.len() {
            let page = restored.page(GetTranscript {
                before: offset,
                limit: 64,
                forward: true,
            });
            assert!(
                page.entries
                    .iter()
                    .map(|entry| entry.text.len() + entry.tool.as_ref().unwrap().display_bytes())
                    .sum::<usize>()
                    <= 256 * 1024
            );
            for (index, entry) in page.entries.iter().enumerate() {
                let tool = entry.tool.as_ref().unwrap();
                assert_eq!(tool.continued, offset + index > 0);
                assert_eq!(tool.operation, "run:op:1");
                seen.push_str(&entry.text[tool.content_start..]);
            }
            offset = page.end;
        }
        assert_eq!(seen, payload);
        let old = Json::parse(r#"[{"turn":"idle","request":"idle","role":"tool","text":"legacy args","state":"intent","mode":"basic"}]"#).unwrap();
        let old = Timeline::load(&old).unwrap();
        assert!(
            old.page(GetTranscript {
                before: 0,
                limit: 1,
                forward: true
            })
            .entries[0]
                .tool
                .is_none()
        );
        let detail = timeline
            .page(GetTranscript {
                before: 0,
                limit: 1,
                forward: true,
            })
            .entries[0]
            .tool
            .clone()
            .unwrap();
        let bad = Json::parse(
            &detail
                .save()
                .unwrap()
                .dump()
                .replace("\"content_start\":4", "\"content_start\":999999"),
        )
        .unwrap();
        assert!(ToolDetail::load(&bad, "raw\n{}").is_err());
        for long_purpose in [false, true] {
            let mut metadata = (*detail).clone();
            if long_purpose {
                metadata.purpose = "p".repeat(160 * 1024).into();
            } else {
                metadata.call = "c".repeat(5000);
            }
            let mut plain = Timeline::default();
            plain.append_tool(
                "tool",
                "tool (prepared)\nraw args".into(),
                "intent",
                Some(metadata),
            );
            let restored = Timeline::load(&plain.save().unwrap()).unwrap();
            let page = restored.page(GetTranscript {
                before: 0,
                limit: 64,
                forward: true,
            });
            assert!(page.entries.iter().all(|entry| entry.tool.is_none()));
            assert_eq!(
                page.entries
                    .iter()
                    .map(|entry| entry.text.as_str())
                    .collect::<String>(),
                "tool (prepared)\nraw args"
            );
        }
    }
    #[test]
    fn prepared_tool_purpose_comes_from_admitted_descriptor() {
        let tools = app::pure_tools().unwrap();
        let request = Request::new(
            app::binding(),
            Epoch {
                id: "epoch".into(),
                instructions: "fixture".into(),
                exact_state: Json::parse("{}").unwrap(),
            },
            tools.advertisement().clone(),
            vec![],
        )
        .unwrap();
        let response =
            crate::frontend::offline::generate(&request, &crate::auth::Cancel::default()).unwrap();
        let call = &response.calls()[0];
        let invocation = codec_v1::Invocation {
            operation: "run:op:1".into(),
            call: call.call_id.clone(),
            name: call.name.clone(),
            revision: "1".into(),
            arguments: Json::parse(&call.arguments).unwrap(),
        };
        let mut timeline = Timeline::default();
        timeline
            .observe(
                &Json::object(vec![
                    ("kind", Json::string("response").unwrap()),
                    ("response", codec_v1::save_response(&response).unwrap()),
                ])
                .unwrap(),
            )
            .unwrap();
        timeline
            .observe(
                &Json::object(vec![
                    ("kind", Json::string("intent").unwrap()),
                    ("invocation", invocation.save().unwrap()),
                ])
                .unwrap(),
            )
            .unwrap();
        let page = timeline.page(GetTranscript {
            before: 0,
            limit: 64,
            forward: false,
        });
        let tool = page.entries.iter().find(|e| e.role == "tool").unwrap();
        assert_eq!(tool.state, "intent");
        assert!(
            tool.text
                .contains(&tools.advertisement().descriptors[0].description)
        );
        assert!(tool.text.ends_with("{}"));
    }
    #[test]
    fn large_tool_and_summary_projection_roundtrips_without_oversized_pages() {
        let mut timeline = Timeline::default();
        let text = format!(
            "run_command succeeded known_result\n{}",
            "界".repeat(100_000)
        );
        timeline.append("tool_result", text.clone(), "finished");
        let restored = Timeline::load(&timeline.save().unwrap()).unwrap();
        let mut seen = String::new();
        let mut offset = 0;
        while offset < restored.len() {
            let page = restored.page(GetTranscript {
                before: offset,
                limit: 64,
                forward: true,
            });
            assert!(page.end > offset);
            assert!(page.entries.iter().map(|e| e.text.len()).sum::<usize>() <= 256 * 1024);
            for entry in page.entries {
                seen.push_str(&entry.text);
            }
            offset = page.end;
        }
        assert_eq!(seen, text);

        // Distinct requests can share the entire first chunk. Only an exact
        // retry disappears from chat, both live and after restoring a fork.
        let mut timeline = Timeline::default();
        let prompt = "界".repeat(44_000);
        for (turn, suffix) in [("draft-1", "A"), ("draft-2", "A"), ("draft-3", "B")] {
            timeline.turn = turn.into();
            timeline.append("user", format!("{prompt}{suffix}"), "accepted");
        }
        let restored = Timeline::load(&timeline.save().unwrap()).unwrap();
        for timeline in [timeline, restored] {
            assert_eq!(timeline.len(), 6);
            assert_eq!(timeline.conversation_len(), 4);
        }
    }
    #[test]
    fn conversation_pages_anchor_to_messages_across_tool_heavy_history() {
        let mut timeline = Timeline::default();
        timeline.append("user", "First question".into(), "accepted");
        timeline.append("assistant", "First answer".into(), "completed");
        timeline.append("user", "Current question".into(), "accepted");
        timeline.append("reasoning", "Public reasoning".into(), "confirmed");
        timeline.turn = "draft-revise-fixture".into();
        timeline.append("user", "Synthetic repair request".into(), "accepted");
        timeline.append("assistant", "Structured plan".into(), "plan_draft");
        for index in 0..96 {
            timeline.append("tool_result", format!("Tool {index}"), "finished");
        }
        let query = GetTranscript {
            before: 0,
            limit: 2,
            forward: false,
        };
        let restored = Timeline::load(&timeline.save().unwrap()).unwrap();
        for timeline in [timeline, restored] {
            let raw = timeline.page(GetTranscript {
                limit: 64,
                ..query.clone()
            });
            assert_eq!(raw.entries.len(), 64);
            assert!(raw.entries.iter().all(|entry| entry.role == "tool_result"));
            let latest = timeline.conversation_page(query.clone());
            assert_eq!((latest.begin, latest.end, latest.total), (2, 4, 4));
            assert_eq!(latest.entries[0].text, "Current question");
            assert_eq!(latest.entries[1].text, "Public reasoning");
            let older = timeline.conversation_page(GetTranscript {
                before: latest.begin,
                ..query.clone()
            });
            assert_eq!((older.begin, older.end, older.total), (0, 2, 4));
            assert_eq!(older.entries[0].text, "First question");
            assert_eq!(older.entries[1].text, "First answer");
            let forward = timeline.conversation_page(GetTranscript {
                before: older.end,
                forward: true,
                ..query.clone()
            });
            assert_eq!(forward.entries, latest.entries);
        }
    }
    #[test]
    fn conversation_keeps_one_compact_result_across_large_tool_output_and_fork() {
        use crate::provider::replay::{Effects, Execution};
        let mut timeline = Timeline::default();
        timeline.append("user", "Question".into(), "accepted");
        let mut detail = ToolDetail {
            operation: "tool-1".into(),
            name: "run_command".into(),
            call: "call-1".into(),
            purpose: "PURPOSE_CANARY".into(),
            target: "example".into(),
            phase: ToolPhase::Prepared,
            content_start: 0,
            continued: false,
            last_chunk: true,
        };
        timeline.append_tool(
            "tool",
            "ARGUMENT_CANARY".into(),
            "intent",
            Some(detail.clone()),
        );
        detail.phase = ToolPhase::Finished {
            execution: Execution::Succeeded,
            effects: Effects::KnownResult,
        };
        let output = format!(
            r#"{{"stdout":"OUTPUT_CANARY{}","exit_code":2}}"#,
            "x".repeat(131_000)
        );
        let prefix = "p".repeat(128);
        detail.content_start = prefix.len();
        timeline.append_tool(
            "tool_result",
            format!("{prefix}{output}"),
            "finished",
            Some(detail),
        );
        timeline.append("assistant", "Answer".into(), "completed");
        assert_eq!(timeline.len(), 5);
        let restored = Timeline::load(&timeline.save().unwrap()).unwrap();
        let query = GetTranscript {
            before: 1,
            limit: 1,
            forward: true,
        };
        for timeline in [timeline, restored] {
            let page = timeline.conversation_page(query.clone());
            assert_eq!((page.begin, page.end, page.total), (1, 2, 3));
            assert_eq!(page.entries[0].text, r#"{"exit_code":2}"#);
            let detail = page.entries[0].tool.as_ref().unwrap();
            assert_eq!(detail.operation, "tool-1");
            assert!(detail.purpose.is_empty() && !detail.continued && detail.last_chunk);
        }
    }
    #[test]
    fn projection_keeps_public_summary_and_never_serializes_opaque_reasoning() {
        let configuration = Request::new(
            app::binding(),
            Epoch {
                id: "epoch".into(),
                instructions: "fixture".into(),
                exact_state: Json::parse("{}").unwrap(),
            },
            app::pure_tools().unwrap().advertisement().clone(),
            vec![],
        )
        .unwrap();
        let saved = Json::object(vec![
            ("request", configuration.save().unwrap()),
            ("id", Json::string("response").unwrap()),
            ("model", Json::string(&configuration.binding.returned_model).unwrap()),
            ("items", Json::parse(r#"[{"type":"reasoning","id":"reasoning","summary":[{"type":"summary_text","text":"Check cancellation before dispatch"}],"encrypted_content":"OPAQUE_MUST_NEVER_APPEAR_IN_TIMELINE"}]"#).unwrap()),
        ]).unwrap();
        let mut timeline = Timeline::default();
        timeline.observe(&Json::parse(r#"{"kind":"accepted","turn":"turn","request":"request","text":"hello","mode":"basic"}"#).unwrap()).unwrap();
        timeline
            .observe(
                &Json::object(vec![
                    ("kind", Json::string("response").unwrap()),
                    ("response", saved),
                ])
                .unwrap(),
            )
            .unwrap();
        let encoded = timeline.save().unwrap();
        assert!(
            encoded
                .dump()
                .contains("Check cancellation before dispatch")
        );
        assert!(
            !encoded
                .dump()
                .contains("OPAQUE_MUST_NEVER_APPEAR_IN_TIMELINE")
        );
        let restored = Timeline::load(&encoded).unwrap();
        let page = restored.page(GetTranscript {
            before: 0,
            limit: 64,
            forward: false,
        });
        assert_eq!(page.entries.len(), 2);
        assert_eq!(page.entries[1].role, "reasoning");
    }
}
