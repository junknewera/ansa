//! Durable parent-side receipts for helpers which may modify the shared workspace.
use super::{Result, codec_v1::SavedResult};
use crate::{
    protocol::json::Json,
    provider::{
        contracts::valid_id,
        replay::{Effects, Execution},
    },
    tools::{delegation, invocation::Invocation, registry::Outcome},
};
use std::{collections::BTreeMap, sync::Arc};

#[derive(Clone, Debug, Default)]
pub(crate) struct AgentWrites(Arc<BTreeMap<String, Writer>>);

#[derive(Clone, Debug)]
pub(crate) struct Writer {
    pub origin: String,
    pub acknowledged: Option<String>,
}

pub(crate) fn writable_start(call: &Invocation) -> bool {
    call.name == delegation::START
        && call.revision == "ansa_start_agent_v1"
        && call
            .arguments
            .field("paths")
            .and_then(Json::elements)
            .is_ok_and(|paths| !paths.is_empty())
}

pub(crate) fn unknown_outcome(id: &str, origin: &str, operation: &str, started: bool) -> Outcome {
    Outcome::from_bytes(
        Execution::Failed,
        Effects::Unknown,
        serde_json::json!({
            "error":"delegate_effect_unknown", "agent_id":id, "origin_operation":origin,
            "unknown_operation":operation, "parent_tool_started":started
        })
        .to_string()
        .into_bytes(),
    )
}

pub(crate) fn unknown_writer(result: &SavedResult) -> Option<Json> {
    if !result.dispatched || result.result.effects() != Effects::Unknown {
        return None;
    }
    let value = Json::parse(result.result.output()).ok()?;
    (value.text_field("error") == Ok("delegate_effect_unknown")).then_some(value)
}

impl AgentWrites {
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&str, &Writer)> {
        self.0.iter().map(|(id, writer)| (id.as_str(), writer))
    }

    pub(crate) fn record(&mut self, call: &Invocation, result: &SavedResult) -> Result<()> {
        if !result.dispatched || result.result.execution() != Execution::Succeeded {
            return Ok(());
        }
        if writable_start(call) {
            let receipt = Json::parse(result.result.output())?;
            let id = receipt.text_field("agent_id")?;
            if receipt.text_field("status")? != "started"
                || !valid_id(id)
                || self.0.contains_key(id)
            {
                return Err("delegate_start_receipt");
            }
            Arc::make_mut(&mut self.0).insert(
                id.into(),
                Writer {
                    origin: call.operation.clone(),
                    acknowledged: None,
                },
            );
        } else if call.name == delegation::STATUS
            && call.revision == "ansa_agent_status_v1"
            && let Ok(view) = Json::parse(result.result.output())
            && view.text_field("state") == Ok("completed")
            && view.field("active").and_then(Json::boolean) == Ok(false)
            && view.text_field("agent_id")? == call.arguments.text_field("agent_id")?
        {
            Arc::make_mut(&mut self.0).remove(view.text_field("agent_id")?);
        }
        Ok(())
    }

    pub(crate) fn unresolved(&self, value: &Json) -> bool {
        let (Ok(id), Ok(origin), Ok(operation)) = (
            value.text_field("agent_id"),
            value.text_field("origin_operation"),
            value.text_field("unknown_operation"),
        ) else {
            return false;
        };
        value.text_field("error") == Ok("delegate_effect_unknown")
            && !operation.is_empty()
            && operation.len() <= 256
            && self.0.get(id).is_some_and(|writer| {
                writer.origin == origin && writer.acknowledged.as_deref() != Some(operation)
            })
    }

    pub(crate) fn acknowledge(&mut self, value: &Json) {
        if let (Ok(id), Ok(origin), Ok(operation)) = (
            value.text_field("agent_id"),
            value.text_field("origin_operation"),
            value.text_field("unknown_operation"),
        ) && !operation.is_empty()
            && operation.len() <= 256
            && self.0.get(id).is_some_and(|writer| writer.origin == origin)
        {
            Arc::make_mut(&mut self.0)
                .get_mut(id)
                .expect("matched writer")
                .acknowledged = Some(operation.into());
        }
    }
}
