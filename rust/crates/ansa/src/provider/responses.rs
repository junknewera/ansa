//! Responses reducer/admission types. Constructors remain private to this module.
use crate::{
    protocol::{
        json::Json,
        sse::{Event, Limits, Parser},
    },
    provider::{
        native::{ContextBudget, NativeItem, ReportedUsage},
        request::Request,
    },
};
use std::collections::{BTreeMap, HashSet};
pub(crate) type TextPreview = Box<dyn FnMut(&str)>;
type PartKey = (usize, &'static str, usize);
#[derive(Default)]
struct ContentParts {
    added: BTreeMap<PartKey, Json>,
    done: BTreeMap<PartKey, Json>,
    delta: BTreeMap<PartKey, String>,
    text: BTreeMap<PartKey, String>,
}

#[derive(Default)]
struct StreamState {
    response_id: String,
    created_model: String,
    terminal: Option<Json>,
    seq: usize,
    added: BTreeMap<usize, Json>,
    done: BTreeMap<usize, Json>,
    arg_delta: BTreeMap<usize, String>,
    arg_final: BTreeMap<usize, String>,
    ids: HashSet<String>,
    call_ids: HashSet<String>,
    calls: Vec<FunctionCall>,
    progress: bool,
    parts: ContentParts,
}

struct ValidatedResponse {
    id: String,
    model: String,
    items: Vec<NativeItem>,
    calls: Vec<FunctionCall>,
    usage: Option<ReportedUsage>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionCall {
    pub item_id: String,
    pub call_id: String,
    pub name: String,
    pub arguments: String,
    pub output_index: usize,
}
#[derive(Debug)]
/// Admission cannot be manufactured by deserializing peer data or mutating a
/// completed response's private identity.
/// ```compile_fail,E0277
/// use ansa::provider::responses::AdmittedResponse;
/// fn needs_deserialize<T: for<'de> serde::Deserialize<'de>>() {}
/// needs_deserialize::<AdmittedResponse>();
/// ```
/// ```compile_fail,E0616
/// use ansa::provider::responses::AdmittedResponse;
/// fn change_identity(mut response: AdmittedResponse) {
///     response.id = String::from("forged");
/// }
/// ```
pub struct AdmittedResponse {
    pub(crate) request: Request,
    pub(crate) id: String,
    pub(crate) returned_model: String,
    pub(crate) items: Vec<NativeItem>,
    pub(crate) calls: Vec<FunctionCall>,
    pub(crate) receipt: super::replay::AdmissionReceipt,
    tokens: Option<usize>,
    context_window: Option<usize>,
    reported_usage: Option<ReportedUsage>,
}
impl AdmittedResponse {
    pub fn request(&self) -> &Request {
        &self.request
    }
    pub fn id(&self) -> &str {
        &self.id
    }
    pub fn returned_model(&self) -> &str {
        &self.returned_model
    }
    pub fn items(&self) -> &[NativeItem] {
        &self.items
    }
    pub fn calls(&self) -> &[FunctionCall] {
        &self.calls
    }
    pub(crate) fn context_budget(&self) -> Option<ContextBudget> {
        self.context_window.map(|window| ContextBudget {
            window,
            tokens: self.tokens,
        })
    }
    pub(crate) fn token_usage(&self) -> Option<usize> {
        self.tokens
    }
    pub(crate) fn with_token_usage(mut self, tokens: Option<usize>) -> Self {
        self.tokens = tokens.filter(|tokens| *tokens > 0);
        self
    }
    pub(crate) fn reported_usage(&self) -> Option<ReportedUsage> {
        self.reported_usage
    }
    pub(crate) fn with_reported_usage(mut self, usage: Option<ReportedUsage>) -> Self {
        self.tokens = usage.and_then(ReportedUsage::calibration_tokens);
        self.reported_usage = usage;
        self
    }
    pub(crate) fn with_context_estimate(mut self, tokens: usize) -> Self {
        self.request.set_context_estimate(tokens);
        self
    }
    pub(crate) fn with_context_window(mut self, window: Option<usize>) -> Self {
        self.context_window = window.filter(|window| *window >= 2);
        self
    }
    pub fn child_result(&self) -> Result<super::structured::ChildResult, &'static str> {
        if !self.calls.is_empty() {
            return Err("child_result_not_final");
        }
        self.request
            .final_format()
            .ok_or("child_result_format_required")?
            .child_result(&self.items)
    }
    pub fn orchestration_plan(&self) -> Result<crate::orchestration::plan::Plan, &'static str> {
        if !self.calls.is_empty() {
            return Err("plan_result_not_final");
        }
        self.request
            .final_format()
            .ok_or("plan_result_format_required")?
            .plan(&self.items)
    }
}
#[cfg_attr(not(feature = "protocol-test-adapter"), allow(dead_code))]
pub(crate) struct Reducer {
    request: Request,
    state: StreamState,
    deferred_error: Option<&'static str>,
    poisoned: bool,
    bytes: usize,
    limits: Limits,
    preview: Option<TextPreview>,
    preview_text: String,
    streaming_part: Option<PartKey>,
    public_summaries: bool,
    siwc: bool,
    on_unknown_event: Option<fn(&str)>,
}
#[cfg_attr(not(feature = "protocol-test-adapter"), allow(dead_code))]
impl Reducer {
    pub(crate) fn new(request: Request, limits: Limits, preview: Option<TextPreview>) -> Self {
        let preview = if request.final_format().is_none() {
            preview
        } else {
            None
        };
        Self {
            request,
            state: StreamState::default(),
            deferred_error: None,
            poisoned: false,
            bytes: 0,
            limits,
            preview,
            preview_text: String::new(),
            streaming_part: None,
            public_summaries: false,
            siwc: false,
            on_unknown_event: None,
        }
    }
    pub(crate) fn event(&mut self, event: Event) -> Result<(), &'static str> {
        if self.poisoned {
            return Err("reducer_poisoned");
        }
        if event.data.len() > self.limits.event {
            return Err("response_event_limit");
        };
        self.bytes = self
            .bytes
            .checked_add(event.data.len())
            .ok_or("response_body_limit")?;
        if self.bytes > self.limits.body {
            self.poisoned = true;
            return Err("response_body_limit");
        };
        if self.deferred_error.is_none()
            && let Err(code) = self.consume(event)
        {
            if self.preview.is_some() {
                self.poisoned = true;
                return Err(code);
            }
            // Non-preview callers finish transport framing before observing semantic rejection.
            self.deferred_error = Some(code);
        }
        Ok(())
    }
    pub(crate) fn finish(&mut self) -> Result<AdmittedResponse, &'static str> {
        if self.poisoned {
            return Err("reducer_poisoned");
        };
        let result = self.finish_inner();
        if result.is_err() {
            self.poisoned = true
        };
        result
    }
    fn finish_inner(&mut self) -> Result<AdmittedResponse, &'static str> {
        if let Some(code) = self.deferred_error {
            return Err(code);
        }
        let value = self.final_value()?;
        if let Some(format) = self.request.final_format() {
            if value.calls.is_empty() {
                format.validate(&value.items)?;
            } else {
                super::structured::reject_refusal(&value.items)?;
            }
        }
        Ok(AdmittedResponse {
            request: self.request.clone(),
            id: value.id,
            returned_model: value.model,
            items: value.items,
            calls: value.calls,
            receipt: super::replay::receipt(&self.request)?,
            tokens: value.usage.and_then(ReportedUsage::calibration_tokens),
            reported_usage: value.usage,
            context_window: None,
        })
    }
    fn consume(&mut self, event: Event) -> Result<(), &'static str> {
        let value = Json::parse_with_limits(
            &event.data,
            self.limits.event,
            self.limits.json_depth,
            self.limits.json_nodes,
        )?;
        let ty = value.text_field("type")?;
        if event.name != "message" && event.name != ty {
            return Err("sse_event_name");
        };
        let current = value.usize_field("sequence_number")?;
        if current != self.state.seq {
            return Err("sequence_mismatch");
        };
        self.state.seq += 1;
        if ty == "error" && self.state.terminal.is_none() {
            return Err("response_stream_error");
        }
        if ty != "response.created" && self.state.response_id.is_empty() {
            return Err("response_created_order");
        }
        if value.has("response_id")
            && (self.state.response_id.is_empty()
                || value.text_field("response_id")? != self.state.response_id)
        {
            return Err("event_response_identity");
        }
        if value.has("item_id") {
            let index = value.usize_field("output_index")?;
            let prior = self.state.added.get(&index).ok_or("orphan_item_id")?;
            if prior.text_field("id")? != value.text_field("item_id")?
                || self.state.done.contains_key(&index)
            {
                return Err("item_event_identity");
            }
            for field in ["call_id", "name", "namespace"] {
                if value.has(field)
                    && (!prior.has(field) || value.field(field)? != prior.field(field)?)
                {
                    return Err("event_call_identity_conflict");
                }
            }
        }
        if self.state.terminal.is_some() {
            return Err("event_after_terminal");
        }
        match ty {
            "response.created" => {
                if !self.state.response_id.is_empty() || self.state.seq != 1 {
                    return Err("response_created_order");
                };
                let response = value.field("response")?;
                self.state.response_id = response.text_field("id")?.to_owned();
                self.state.created_model = response.text_field("model")?.to_owned();
                if !nonempty(&self.state.response_id)
                    || self.state.created_model != self.request.binding.returned_model
                    || response.text_field("status")? != "in_progress"
                    || !response.field("output")?.elements()?.is_empty()
                {
                    return Err("created_binding");
                }
            }
            "response.in_progress" => {
                if self.state.progress {
                    return Err("duplicate_in_progress");
                };
                self.state.progress = true;
                let r = value.field("response")?;
                if r.text_field("id")? != self.state.response_id
                    || r.text_field("model")? != self.state.created_model
                    || r.text_field("status")? != "in_progress"
                    || !r.field("output")?.elements()?.is_empty()
                {
                    return Err("progress_status");
                }
            }
            "response.output_item.added" => {
                let i = value.usize_field("output_index")?;
                if i != self.state.added.len() || i >= self.limits.items {
                    return Err("item_order_or_limit");
                };
                let item = value.field("item")?.clone();
                validate_item(&self.request, &item, false, &self.limits)?;
                if item.text_field("type")? == "function_call"
                    && (!self
                        .state
                        .call_ids
                        .insert(item.text_field("call_id")?.to_owned())
                        || self
                            .limits
                            .calls
                            .is_some_and(|max| self.state.call_ids.len() > max))
                {
                    return Err("duplicate_call_id");
                }
                if self.state.added.insert(i, item.clone()).is_some()
                    || !self.state.ids.insert(item.text_field("id")?.to_owned())
                {
                    return Err("duplicate_item");
                }
            }
            "response.function_call_arguments.delta" | "response.function_call_arguments.done" => {
                let i = value.usize_field("output_index")?;
                let item_id = value.text_field("item_id")?;
                let prior = self.state.added.get(&i).ok_or("orphan_argument_target")?;
                if prior.text_field("id")? != item_id
                    || prior.text_field("type")? != "function_call"
                    || self.state.done.contains_key(&i)
                    || self.state.arg_final.contains_key(&i)
                {
                    return Err("argument_target_or_lifecycle");
                };
                if ty.ends_with(".delta") {
                    let delta = value.text_field("delta")?;
                    let slot = self.state.arg_delta.entry(i).or_default();
                    if slot.len().saturating_add(delta.len()) > self.limits.arguments {
                        return Err("arguments_limit");
                    };
                    slot.push_str(delta);
                } else {
                    let final_value = value.text_field("arguments")?.to_owned();
                    if final_value.len() > self.limits.arguments {
                        return Err("arguments_limit");
                    };
                    if self
                        .state
                        .arg_delta
                        .get(&i)
                        .is_some_and(|d| d != &final_value)
                    {
                        return Err("arguments_delta_conflict");
                    }
                    self.state.arg_final.insert(i, final_value);
                }
            }
            "response.output_item.done" => {
                let i = value.usize_field("output_index")?;
                let item = value.field("item")?.clone();
                let prior = self.state.added.get(&i).ok_or("orphan_item_done")?;
                validate_item(&self.request, &item, true, &self.limits)?;
                compatible_added(prior, &item)?;
                if prior.text_field("id")? != item.text_field("id")?
                    || prior.text_field("type")? != item.text_field("type")?
                    || self.state.done.insert(i, item.clone()).is_some()
                {
                    return Err("item_done_identity");
                };
                if item.text_field("type")? == "function_call" {
                    for k in ["id", "call_id", "name", "namespace"] {
                        if prior.has(k) != item.has(k)
                            || prior.has(k) && prior.field(k)? != item.field(k)?
                        {
                            return Err("added_metadata_conflict");
                        }
                    }
                    let args = item.text_field("arguments")?;
                    let initial = prior.text_field("arguments")?;
                    if (!initial.is_empty() && initial != args)
                        || self.state.arg_final.get(&i).is_some_and(|a| a != args)
                        || self.state.arg_delta.get(&i).is_some_and(|a| a != args)
                    {
                        return Err("arguments_final_conflict");
                    };
                    if !Json::parse_with_limits(
                        args,
                        self.limits.arguments,
                        self.limits.json_depth,
                        self.limits.json_nodes,
                    )?
                    .is_object()
                    {
                        return Err("arguments_object");
                    };
                    let name = item.text_field("name")?;
                    self.state.calls.push(FunctionCall {
                        item_id: item.text_field("id")?.to_owned(),
                        call_id: item.text_field("call_id")?.to_owned(),
                        name: name.to_owned(),
                        arguments: args.to_owned(),
                        output_index: i,
                    });
                    if self
                        .limits
                        .calls
                        .is_some_and(|max| self.state.calls.len() > max)
                    {
                        return Err("call_count_limit");
                    };
                } else {
                    let reasoning = item.text_field("type")? == "reasoning";
                    let fields: &[&str] = if reasoning {
                        &["summary", "content"]
                    } else {
                        &["content"]
                    };
                    for &field in fields {
                        let optional = reasoning && field == "content";
                        let initial = item_parts(prior, field, optional)?;
                        let finals = item_parts(&item, field, optional)?;
                        if initial.is_some_and(|p| !p.is_empty() && Some(p) != finals) {
                            return Err("added_content_conflict");
                        }
                        let range = (i, field, 0)..=(i, field, usize::MAX);
                        let observed = self.state.parts.added.range(range.clone());
                        let count = observed.clone().count();
                        if count != 0 && finals.is_some_and(|p| p.len() != count) {
                            return Err("content_part_count");
                        }
                        for (key, _) in observed {
                            let closed = self
                                .state
                                .parts
                                .done
                                .get(key)
                                .ok_or("content_part_final_conflict")?;
                            if finals.is_some_and(|p| p.get(key.2) != Some(closed)) {
                                return Err("content_part_final_conflict");
                            }
                        }
                        if optional {
                            if self
                                .state
                                .parts
                                .delta
                                .range(range.clone())
                                .any(|(key, _)| !self.state.parts.text.contains_key(key))
                            {
                                return Err("reasoning_text_incomplete");
                            }
                            if let Some(finals) = finals {
                                for (&(_, _, j), text) in self.state.parts.text.range(range) {
                                    if finals.get(j).and_then(|part| part.text_field("text").ok())
                                        != Some(text.as_str())
                                    {
                                        return Err("content_part_final_conflict");
                                    }
                                }
                            }
                        }
                    }
                }
            }
            "response.metadata" => {
                if value.text_field("response_id")? != self.state.response_id {
                    return Err("metadata_response_identity");
                };
                if !value.field("metadata")?.is_object() {
                    return Err("metadata_shape");
                }
            }
            "response.content_part.added"
            | "response.content_part.done"
            | "response.output_text.delta"
            | "response.output_text.done"
            | "response.reasoning_text.delta"
            | "response.reasoning_text.done"
            | "response.refusal.delta"
            | "response.refusal.done"
            | "response.reasoning_summary_part.added"
            | "response.reasoning_summary_part.done"
            | "response.reasoning_summary_text.delta"
            | "response.reasoning_summary_text.done" => {
                let i = value.usize_field("output_index")?;
                let prior = self.state.added.get(&i).ok_or("orphan_content_event")?;
                let summary = ty.starts_with("response.reasoning_summary_");
                let raw_text = ty.starts_with("response.reasoning_text.")
                    || ty.starts_with("response.content_part.")
                        && value.field("part")?.text_field("type")? == "reasoning_text";
                let expected = if summary || raw_text {
                    "reasoning"
                } else {
                    "message"
                };
                if prior.text_field("type")? != expected
                    || prior.text_field("id")? != value.text_field("item_id")?
                {
                    return Err("content_item_identity");
                }
                let j = value.usize_field(if summary {
                    "summary_index"
                } else {
                    "content_index"
                })?;
                if j >= self.limits.items {
                    return Err("content_part_order");
                }
                // A reasoning item can have both summary[0] and content[0].
                let group = if summary { "summary" } else { "content" };
                let key = (i, group, j);
                let is_part = ty.contains("part.");
                if is_part && ty.ends_with(".added") {
                    if j != self
                        .state
                        .parts
                        .added
                        .range((i, group, 0)..=(i, group, usize::MAX))
                        .count()
                        || self.state.parts.delta.contains_key(&key)
                        || self.state.parts.text.contains_key(&key)
                    {
                        return Err("content_part_order");
                    }
                    let p = value.field("part")?.clone();
                    let kind = p.text_field("type")?;
                    if (summary && kind != "summary_text")
                        || !["summary_text", "output_text", "refusal", "reasoning_text"]
                            .contains(&kind)
                        || !p
                            .text_field(if kind == "refusal" { "refusal" } else { "text" })?
                            .is_empty()
                        || self.state.parts.added.insert(key, p).is_some()
                    {
                        return Err("content_part_added");
                    }
                } else {
                    let kind = match self.state.parts.added.get(&key) {
                        Some(part) => part.text_field("type")?,
                        // Reasoning text can stream without optional content-part envelopes.
                        None if raw_text && !is_part => "reasoning_text",
                        None => return Err("orphan_content_part"),
                    };
                    let field = if kind == "refusal" { "refusal" } else { "text" };
                    if is_part {
                        let p = value.field("part")?.clone();
                        if p.text_field("type")? != kind
                            || self
                                .state
                                .parts
                                .text
                                .get(&key)
                                .is_none_or(|t| p.text_field(field).ok() != Some(t.as_str()))
                            || self.state.parts.done.insert(key, p).is_some()
                        {
                            return Err("content_part_final");
                        }
                    } else {
                        if self.state.parts.text.contains_key(&key) {
                            return Err("text_after_done");
                        };
                        let wanted = if ty.starts_with("response.refusal.") {
                            "refusal"
                        } else if raw_text {
                            "reasoning_text"
                        } else if summary {
                            "summary_text"
                        } else {
                            "output_text"
                        };
                        if kind != wanted {
                            return Err("text_kind_conflict");
                        };
                        if ty.ends_with(".delta") {
                            let text = value.text_field("delta")?;
                            let slot = self.state.parts.delta.entry(key).or_default();
                            if slot.len().saturating_add(text.len()) > self.limits.body {
                                return Err("text_limit");
                            };
                            slot.push_str(text);
                            // The preceding projection established that this part is the
                            // visible tail. Its next delta only appends to that prefix.
                            if self.streaming_part == Some(key) {
                                if self.preview_text.len().saturating_add(text.len()) > 64 * 1024 {
                                    self.streaming_part = None;
                                } else if !text.is_empty() {
                                    self.preview_text.push_str(text);
                                    if let Some(callback) = &mut self.preview {
                                        callback(&self.preview_text);
                                    }
                                }
                                return Ok(());
                            }
                        } else {
                            let text = value.text_field(field)?.to_owned();
                            if self.state.parts.delta.get(&key).is_some_and(|d| d != &text) {
                                return Err("text_delta_conflict");
                            };
                            self.state.parts.text.insert(key, text);
                        }
                    }
                }
            }
            "response.completed" => self.state.terminal = Some(value.field("response")?.clone()),
            "response.failed" => return Err("response_failed"),
            "response.incomplete" => {
                let details = value
                    .field("response")
                    .and_then(|r| r.field("incomplete_details"));
                return Err(match details.and_then(|d| d.text_field("reason")) {
                    Ok("max_output_tokens") => "response_output_token_limit",
                    Ok("content_filter") => "response_content_filter",
                    _ => "response_incomplete",
                });
            }
            _ => {
                if let Some(report) = self.on_unknown_event {
                    report(ty);
                }
                return Err("unknown_response_event");
            }
        }
        if self.state.terminal.is_none()
            && let Some(callback) = &mut self.preview
        {
            let mut text = String::new();
            let streaming_part = self.state.parts.public_prefix(
                &self.state.added,
                &self.state.done,
                self.public_summaries,
                &mut text,
            )?;
            self.streaming_part = None;
            if text.len() >= self.preview_text.len() && text.starts_with(&self.preview_text) {
                self.streaming_part = streaming_part;
                if text.len() > self.preview_text.len() {
                    self.preview_text = text;
                    callback(&self.preview_text);
                }
            }
        }
        Ok(())
    }

    fn final_value(&mut self) -> Result<ValidatedResponse, &'static str> {
        let StreamState {
            seq,
            response_id,
            created_model,
            terminal,
            added,
            done,
            mut calls,
            ..
        } = std::mem::take(&mut self.state);
        if seq == 0 {
            return Err("response_empty");
        }
        let terminal = terminal.ok_or("response_premature_eof")?;
        if terminal.text_field("id")? != response_id
            || terminal.text_field("model")? != created_model
            || terminal.text_field("model")? != self.request.binding.returned_model
            || terminal.text_field("status")? != "completed"
        {
            return Err("terminal_identity_or_status");
        };
        if terminal.has("error") && terminal.field("error")?.dump() != "null"
            || terminal.has("incomplete_details")
                && terminal.field("incomplete_details")?.dump() != "null"
        {
            return Err("terminal_error_metadata");
        };
        if self.siwc
            && let Some(format) = self.request.final_format()
        {
            let expected = format.format()?;
            let actual = terminal.field("text").and_then(|text| text.field("format"));
            if !actual.is_ok_and(|actual| {
                ["type", "name", "strict", "schema"].iter().all(|key| {
                    actual
                        .field(key)
                        .is_ok_and(|value| expected.field(key) == Ok(value))
                })
            }) {
                return Err("siwc_structured_format_unconfirmed");
            }
        }
        let mut items = Vec::new();
        let output = terminal.field("output")?.elements()?;
        if self.siwc
            && output.is_empty()
            && done.len() == added.len()
            && calls.is_empty()
            && done
                .values()
                .rev()
                .find(|item| item.text_field("type") == Ok("message"))
                .is_some_and(has_final_text)
        {
            // A sparse SIWC terminal is usable for a completed text-only reply.
            for item in done.into_values() {
                items.push(NativeItem::new(item)?);
            }
        } else {
            if output.len() != added.len() || output.len() != done.len() {
                return Err("terminal_item_count");
            }
            for (i, item) in output.iter().enumerate() {
                if done.get(&i) != Some(item) {
                    return Err("terminal_item_mismatch");
                }
                items.push(NativeItem::new(item.clone())?);
            }
        }
        if calls.iter().any(|c| c.call_id.is_empty())
            || calls
                .iter()
                .map(|c| &c.call_id)
                .collect::<HashSet<_>>()
                .len()
                != calls.len()
        {
            return Err("duplicate_call_id");
        };
        // Completion events may arrive in a different order. Executable views
        // follow the ordered native output, as the C++ production builder does.
        calls.sort_by_key(|call| call.output_index);
        let usage = terminal.field("usage").ok().and_then(|usage| {
            let input = usage.usize_field("input_tokens").ok()?;
            let output = usage.usize_field("output_tokens").ok()?;
            let cached = usage
                .field("input_tokens_details")
                .and_then(|details| details.usize_field("cached_tokens"))
                .ok();
            ReportedUsage::new(input, cached, output)
        });
        Ok(ValidatedResponse {
            id: response_id,
            model: created_model,
            items,
            calls,
            usage,
        })
    }
}

impl ContentParts {
    /// Project only public fields from the validated prefix. A reasoning item's
    /// content[0] and summary[0] have separate lifecycles and visibility.
    fn public_prefix(
        &self,
        added: &BTreeMap<usize, Json>,
        done: &BTreeMap<usize, Json>,
        summaries: bool,
        text: &mut String,
    ) -> Result<Option<PartKey>, &'static str> {
        let mut previous_summary = false;
        for (&index, item) in added {
            let complete = done.get(&index);
            let field = match item.text_field("type")? {
                "message" => Some("content"),
                "reasoning" if summaries => Some("summary"),
                _ => None,
            };
            if let Some(field) = field {
                let is_summary = field == "summary";
                let mut first = true;
                let mut append = |value: &str| {
                    if value.is_empty() {
                        return true;
                    }
                    let separator = if first && !text.is_empty() && (previous_summary || is_summary)
                    {
                        "\n\n"
                    } else if is_summary && !first {
                        "\n"
                    } else {
                        ""
                    };
                    let label = if first && is_summary {
                        "Reasoning summary · "
                    } else {
                        ""
                    };
                    if text.len() + separator.len() + label.len() + value.len() > 64 * 1024 {
                        return false;
                    }
                    text.push_str(separator);
                    text.push_str(label);
                    text.push_str(value);
                    first = false;
                    true
                };
                // Some providers supply an already populated public item on
                // output_item.added instead of streaming its individual parts.
                let filled = if let Some(item) = complete {
                    Some(item)
                } else if summaries && !item.field(field)?.elements()?.is_empty() {
                    Some(item)
                } else {
                    None
                };
                if let Some(item) = filled {
                    for part in item.field(field)?.elements()? {
                        let key = match (field, part.text_field("type")?) {
                            ("summary", "summary_text") | ("content", "output_text") => "text",
                            ("content", "refusal") => "refusal",
                            _ => continue,
                        };
                        if !append(part.text_field(key)?) {
                            return Ok(None);
                        }
                    }
                } else {
                    for (key, part) in self
                        .added
                        .range((index, field, 0)..=(index, field, usize::MAX))
                    {
                        if matches!(
                            (field, part.text_field("type")?),
                            ("summary", "summary_text") | ("content", "output_text" | "refusal")
                        ) && let Some(value) = self.text.get(key).or_else(|| self.delta.get(key))
                        {
                            if !append(value) {
                                return Ok(None);
                            }
                            if !value.is_empty()
                                && !self.done.contains_key(key)
                                && !self.text.contains_key(key)
                            {
                                return Ok(Some(*key));
                            }
                        }
                        if !self.done.contains_key(key) {
                            break;
                        }
                    }
                }
                if !first {
                    previous_summary = is_summary;
                }
            }
            // A later item must not displace text from an unfinished one.
            if complete.is_none() {
                break;
            }
        }
        Ok(None)
    }
}

fn has_final_text(item: &Json) -> bool {
    item.field("phase")
        .ok()
        .is_none_or(|phase| phase.is_null() || phase.text() == Ok("final_answer"))
        && item
            .field("content")
            .and_then(Json::elements)
            .is_ok_and(|parts| {
                parts.iter().any(|part| {
                    let field = if part.text_field("type") == Ok("refusal") {
                        "refusal"
                    } else {
                        "text"
                    };
                    part.text_field(field)
                        .is_ok_and(|text| !text.trim().is_empty())
                })
            })
}

#[cfg_attr(not(feature = "protocol-test-adapter"), allow(dead_code))]
fn item_parts<'a>(
    item: &'a Json,
    field: &str,
    optional: bool,
) -> Result<Option<&'a [Json]>, &'static str> {
    if optional && (!item.has(field) || item.field(field)?.is_null()) {
        return Ok(None);
    }
    item.field(field)?.elements().map(Some)
}

fn compatible_added(added: &Json, final_item: &Json) -> Result<(), &'static str> {
    for key in added.keys()? {
        if [
            "status",
            "arguments",
            "content",
            "summary",
            "encrypted_content",
        ]
        .contains(&key)
        {
            continue;
        };
        if !final_item.has(key) || added.field(key)? != final_item.field(key)? {
            return Err("added_metadata_conflict");
        }
    }
    // A reasoning item's added encrypted_content may be incomplete. Only the
    // done item, checked against terminal output, is admitted and replayed.
    // https://developers.openai.com/api/reference/resources/responses/methods/retrieve
    Ok(())
}

#[cfg_attr(not(feature = "protocol-test-adapter"), allow(dead_code))]
fn nonempty(value: &str) -> bool {
    !value.is_empty() && value.len() <= 256
}
#[cfg_attr(not(feature = "protocol-test-adapter"), allow(dead_code))]
fn validate_item(
    request: &Request,
    item: &Json,
    final_item: bool,
    limits: &Limits,
) -> Result<(), &'static str> {
    if !item.is_object() || !nonempty(item.text_field("id")?) {
        return Err("item_object_or_id");
    };
    let ty = item.text_field("type")?;
    if !["function_call", "reasoning", "message"].contains(&ty) {
        return Err("unsupported_output_item");
    };
    if item.has("status") {
        let status = item.text_field("status")?;
        if final_item && status != "completed"
            || !final_item && status != "in_progress" && status != "completed"
        {
            return Err("item_status");
        }
    }
    match ty {
        "function_call" => {
            let call_id = item.text_field("call_id")?;
            let name = item.text_field("name")?;
            if !nonempty(call_id)
                || !nonempty(name)
                || item.text_field("namespace")? != "omh"
                || !request.tools.descriptors.iter().any(|d| d.name == name)
            {
                return Err("unadvertised_function");
            };
            let args = item.text_field("arguments")?;
            if args.len() > limits.arguments {
                return Err("arguments_limit");
            };
            if final_item
                && (!item.has("status")
                    || item.text_field("status")? != "completed"
                    || !Json::parse_with_limits(
                        args,
                        limits.arguments,
                        limits.json_depth,
                        limits.json_nodes,
                    )?
                    .is_object())
            {
                return Err("function_call_final");
            }
        }
        "reasoning" => {
            if item.has("encrypted_content")
                && (final_item || !item.field("encrypted_content")?.is_null())
            {
                item.text_field("encrypted_content")?;
            }
            if let Some(content) = item_parts(item, "content", true)? {
                for part in content {
                    if part.text_field("type")? != "reasoning_text" {
                        return Err("reasoning_content_type");
                    }
                    part.text_field("text")?;
                }
            }
            for p in item.field("summary")?.elements()? {
                if p.text_field("type")? != "summary_text" {
                    return Err("reasoning_summary_type");
                };
                p.text_field("text")?;
            }
            if final_item
                && (!item.has("encrypted_content")
                    || item.text_field("encrypted_content")?.is_empty())
            {
                return Err("reasoning_opaque_missing");
            }
        }
        _ => {
            if item.text_field("role")? != "assistant"
                || !item.field("content")?.is_array()
                || final_item && (!item.has("status") || item.text_field("status")? != "completed")
            {
                return Err("message_shape");
            };
            for p in item.field("content")?.elements()? {
                if !["output_text", "refusal"].contains(&p.text_field("type")?) {
                    return Err("unsupported_content");
                };
                p.text_field(if p.text_field("type") == Ok("refusal") {
                    "refusal"
                } else {
                    "text"
                })?;
            }
        }
    }
    Ok(())
}

#[cfg_attr(not(feature = "protocol-test-adapter"), allow(dead_code))]
pub struct ResponseStream {
    parser: Parser,
    reducer: Reducer,
    event_clock: Option<crate::auth::Cancel>,
    closed: bool,
    cancelled: Option<Box<dyn Fn() -> bool>>,
}
#[cfg_attr(not(feature = "protocol-test-adapter"), allow(dead_code))]
impl ResponseStream {
    pub(crate) fn new(request: Request, limits: Limits) -> Self {
        Self::new_with_callbacks(request, limits, None, None)
    }
    pub(crate) fn new_with_callbacks(
        request: Request,
        limits: Limits,
        preview: Option<TextPreview>,
        cancelled: Option<Box<dyn Fn() -> bool>>,
    ) -> Self {
        let reducer = Reducer::new(request, limits, preview);
        Self {
            parser: Parser::new(limits),
            reducer,
            event_clock: None,
            closed: false,
            cancelled,
        }
    }
    pub(crate) fn for_siwc(
        request: Request,
        limits: Limits,
        preview: Option<TextPreview>,
        cancelled: Option<Box<dyn Fn() -> bool>>,
        on_unknown_event: fn(&str),
    ) -> Self {
        let mut stream = Self::new_with_callbacks(request, limits, preview, cancelled);
        stream.reducer.siwc = true;
        stream.reducer.on_unknown_event = Some(on_unknown_event);
        stream
    }
    pub(crate) fn with_event_clock(mut self, clock: &crate::auth::Cancel) -> Self {
        self.event_clock = Some(clock.clone());
        self
    }
    pub(crate) fn with_public_summaries(mut self, enabled: bool) -> Self {
        self.reducer.public_summaries = enabled;
        self
    }
    #[cfg(feature = "protocol-test-adapter")]
    #[allow(dead_code)]
    pub fn new_for_adapter(
        request: Request,
        limits: Limits,
        preview: Option<TextPreview>,
        cancelled: Option<Box<dyn Fn() -> bool>>,
    ) -> Self {
        Self::new_with_callbacks(request, limits, preview, cancelled)
    }
    #[cfg(feature = "protocol-test-adapter")]
    pub fn feed_for_adapter(&mut self, bytes: &[u8]) -> Result<(), &'static str> {
        self.feed(bytes)
    }
    #[cfg(feature = "protocol-test-adapter")]
    pub fn finish_for_adapter(self) -> Result<AdmittedResponse, &'static str> {
        self.finish()
    }
    pub(crate) fn feed(&mut self, bytes: &[u8]) -> Result<(), &'static str> {
        if self.closed {
            return Err("response_stream_closed");
        };
        if self.cancelled.as_ref().is_some_and(|cancelled| cancelled()) {
            self.closed = true;
            return Err("stream_cancelled");
        }
        if let Err(e) = self.parser.feed(bytes) {
            self.closed = true;
            return Err(e);
        }
        for event in self.parser.take() {
            if let Err(e) = self.reducer.event(event) {
                self.closed = true;
                return Err(e);
            }
            if let Some(clock) = &self.event_clock {
                clock.request_event();
            }
            if self.cancelled.as_ref().is_some_and(|cancelled| cancelled()) {
                self.closed = true;
                return Err("stream_cancelled");
            }
        }
        Ok(())
    }
    pub(crate) fn finish(mut self) -> Result<AdmittedResponse, &'static str> {
        if self.closed {
            return Err("response_stream_closed");
        };
        if self.cancelled.as_ref().is_some_and(|cancelled| cancelled()) {
            return Err("stream_cancelled");
        }
        let events = self.parser.finish()?;
        for event in events {
            self.reducer.event(event)?;
            if let Some(clock) = &self.event_clock {
                clock.request_event();
            }
            if self.cancelled.as_ref().is_some_and(|cancelled| cancelled()) {
                return Err("stream_cancelled");
            }
        }
        self.closed = true;
        self.reducer.finish()
    }
}

/// Closed offline adapter: it still uses the production framer and reducer.
#[cfg_attr(not(feature = "protocol-test-adapter"), allow(dead_code))]
pub(crate) fn decode_synthetic(
    request: Request,
    head_status: u16,
    mime: &str,
    chunks: &[&[u8]],
    limits: Limits,
) -> Result<AdmittedResponse, &'static str> {
    // Callers must first admit the HTTP head. Saved-response loading enters
    // through the same decoder with this fixed synthetic media type.
    let _ = (head_status, mime);
    let mut stream = ResponseStream::new(request, limits);
    for chunk in chunks {
        stream.feed(chunk)?
    }
    stream.finish()
}
