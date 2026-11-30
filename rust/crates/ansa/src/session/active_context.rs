//! Rebuild the model view only at a completed tool boundary. Original
//! responses, arguments and executor receipts stay in the canonical journal.
use super::{Result, need, state::SavedTurn};
use crate::{
    context::{estimate_request_tokens, input_capacity, legacy_compact::CompactedContext},
    protocol::json::Json,
    provider::{replay::Effects, request::Request},
};

impl SavedTurn {
    pub(crate) fn active_summary_source(&self) -> Result<Option<(Request, usize)>> {
        let batch = self.tools_response.as_ref().ok_or("session_continuation")?;
        let source = batch.request();
        let mut input = source
            .input
            .get(self.start_item..)
            .ok_or("session_context_boundary")?
            .to_vec();
        if !input
            .iter()
            .any(|item| item.text_field("type") == Ok("function_call_output"))
        {
            return Ok(None);
        }
        // The summary API retains a suffix. Its sentinel never enters the
        // summarizer's request or the resumed conversation.
        let prefix = input.len();
        input.push(Json::parse(r#"{"role":"user","content":"Continue."}"#)?);
        Ok(Some((source.clone().with_input(input)?, prefix)))
    }

    pub(crate) fn reduce_active_context(
        &self,
        window: usize,
        summary: Option<&Json>,
    ) -> Result<Request> {
        let batch = self.tools_response.as_ref().ok_or("model_context_limit")?;
        need(
            self.stage == "generating"
                && self.intent.is_none()
                && self.results.len() == batch.calls().len()
                && self
                    .results
                    .iter()
                    .all(|item| item.dispatched && item.result.effects() == Effects::KnownResult),
            "session_context_boundary",
        )?;
        let full = super::codec_v1::next_request(batch, &self.results)?;
        let keep = self
            .start_item
            .checked_add(1)
            .ok_or("session_context_boundary")?;
        let mut next = if let Some(native) = summary {
            let (source, prefix) = self
                .active_summary_source()?
                .ok_or("session_context_boundary")?;
            let compacted = CompactedContext::admit(source, native.clone())?;
            need(
                compacted.summary_prefix()? == Some(prefix),
                "session_compaction_boundary",
            )?;
            let prior = &batch.request().input;
            let mut input = prior
                .get(..keep)
                .ok_or("session_context_boundary")?
                .to_vec();
            input.extend_from_slice(&compacted.output()?[..1]);
            input.extend(
                prior[keep..]
                    .iter()
                    .filter(|item| item.text_field("role") == Ok("user"))
                    .cloned(),
            );
            input.extend_from_slice(&full.input[prior.len()..]);
            full.clone().with_input(input)?
        } else {
            full.clone()
        };

        // Bound output in the model view when a single result exceeds the
        // window. Keep native call IDs, mutations and their real outcomes, and
        // prioritize as much of both ends of the original text as fits.
        let capacity = input_capacity(window);
        if estimate_request_tokens(&next) > capacity {
            let mut outputs = Vec::new();
            for (index, item) in next.input.iter().enumerate().skip(keep) {
                if item.text_field("type") == Ok("function_call_output") {
                    outputs.push((index, item.text_field("output")?.len()));
                }
            }
            outputs.sort_by_key(|(_, bytes)| std::cmp::Reverse(*bytes));
            let mut estimate = estimate_request_tokens(&next);
            for (index, _) in outputs {
                if estimate <= capacity {
                    break;
                }
                let item = &next.input[index];
                let output = item.text_field("output")?;
                let old_tokens = crate::context::estimate_text_tokens(output);
                let marker = "\n[Middle omitted to fit context. The full tool result is saved in the session journal.]\n";
                let marker_tokens = crate::context::estimate_text_tokens(marker);
                if old_tokens <= marker_tokens {
                    continue;
                }
                let remaining = old_tokens
                    .saturating_sub(estimate.saturating_sub(capacity))
                    .saturating_sub(marker_tokens + 2);
                let head = crate::context::token_prefix(output, remaining / 2);
                let tail_source: String = output[head.len()..].chars().rev().collect();
                let tail: String = crate::context::token_prefix(&tail_source, remaining / 2)
                    .chars()
                    .rev()
                    .collect();
                let excerpt = format!("{head}{marker}{tail}");
                let reduced = crate::context::estimate_text_tokens(&excerpt);
                if reduced >= old_tokens {
                    continue;
                }
                next.input[index] = item.with("output", Json::string(&excerpt)?)?;
                estimate = estimate.saturating_sub(old_tokens - reduced);
            }
        }
        need(
            next.input != full.input && estimate_request_tokens(&next) <= capacity,
            "model_context_limit",
        )?;
        next.with_input_bounds()
    }
}
