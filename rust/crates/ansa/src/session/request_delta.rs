//! Disk-only representation for requests sharing an earlier input prefix. Both
//! journal readers expand it before handing events to the session reducer.
use super::{Result, need, num};
use crate::protocol::json::Json;

#[derive(Default)]
pub(super) struct RequestHistory {
    prior: Option<(u64, Json)>,
}

#[derive(Clone, Copy)]
enum Slot {
    Next,
    Response,
}

impl Slot {
    fn locate(event: &Json) -> Option<(Self, &Json)> {
        match event.text_field("kind").ok()? {
            "accepted" => Some((Self::Next, event.field("next").ok()?)),
            "response" => Some((
                Self::Response,
                event.field("response").ok()?.field("request").ok()?,
            )),
            _ => None,
        }
    }

    fn replace(self, event: &Json, request: Json) -> Result<Json> {
        match self {
            Self::Next => event.with_limits("next", request, Json::JOURNAL_RECORD_BYTES),
            Self::Response => {
                let response = event.field("response")?.with_limits(
                    "request",
                    request,
                    Json::JOURNAL_RECORD_BYTES,
                )?;
                event.with_limits("response", response, Json::JOURNAL_RECORD_BYTES)
            }
        }
    }
}

impl RequestHistory {
    pub(super) fn remember(&mut self, sequence: u64, event: &Json) {
        if let Some((_, request)) = Slot::locate(event) {
            self.prior = Some((sequence, request.clone()));
        }
    }

    pub(super) fn encode(&self, event: &Json) -> Result<Option<Json>> {
        let (Some((sequence, base)), Some((slot, request))) = (&self.prior, Slot::locate(event))
        else {
            return Ok(None);
        };
        let (Ok(previous), Ok(input)) = (
            base.field("input").and_then(Json::elements),
            request.field("input").and_then(Json::elements),
        ) else {
            return Ok(None);
        };
        if !base
            .with("input", Json::array(vec![])?)?
            .wire_eq(&request.with("input", Json::array(vec![])?)?)
        {
            return Ok(None);
        }
        let prefix = previous
            .iter()
            .zip(input)
            .take_while(|(a, b)| a.wire_eq(b))
            .count();
        let delta = Json::object(vec![
            ("base_sequence", Json::parse(&sequence.to_string())?),
            ("prefix", num(prefix)?),
            ("suffix", Json::array(input[prefix..].to_vec())?),
        ])?;
        if delta.encoded_bytes() >= request.encoded_bytes() {
            return Ok(None);
        }
        Ok(Some(slot.replace(event, delta)?))
    }

    pub(super) fn decode(&mut self, version: usize, sequence: u64, event: &Json) -> Result<Json> {
        let event = match version {
            1 => event.clone(),
            2 => {
                let (slot, delta) = Slot::locate(event).ok_or("journal_request_delta")?;
                let (previous, base) = self.prior.as_ref().ok_or("journal_request_delta")?;
                need(
                    delta.keys()?.len() == 3
                        && delta.field("base_sequence")?.index()? as u64 == *previous,
                    "journal_request_delta",
                )?;
                let prefix = delta.usize_field("prefix")?;
                let mut input = base
                    .field("input")?
                    .elements()?
                    .get(..prefix)
                    .ok_or("journal_request_delta")?
                    .to_vec();
                input.extend_from_slice(delta.field("suffix")?.elements()?);
                let full = base.with("input", Json::array(input)?)?;
                slot.replace(event, full)?
            }
            _ => return Err("journal_sequence"),
        };
        self.remember(sequence, &event);
        Ok(event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::journal_v1::{Journal, inspect_read_only};
    use std::{fs, os::unix::fs::PermissionsExt};

    #[test]
    fn growing_requests_roundtrip_in_order_through_both_journal_readers() {
        let root = std::env::temp_dir().join(format!(
            "ansa-delta-{}",
            crate::auth::pkce::random_token(16).unwrap()
        ));
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let mut journal = Journal::open(&root, |_| Ok(()), None).unwrap();
        let mut request = Json::parse(r#"{"model":"test","input":[]}"#).unwrap();
        let mut expected = Vec::new();
        let block = Json::string(&"x".repeat(8192)).unwrap();
        for round in 0..=32 {
            let mut input = request.field("input").unwrap().elements().unwrap().to_vec();
            input.push(if round == 0 {
                Json::parse(r#"{"a":1,"b":2}"#).unwrap()
            } else {
                block.clone()
            });
            if round == 16 {
                // Equal under ordinary JSON comparison, distinct provider-native bytes.
                input[0] = Json::parse(r#"{"b":2,"a":1}"#).unwrap();
            }
            request = request.with("input", Json::array(input).unwrap()).unwrap();
            let event = if round == 0 {
                Json::object(vec![
                    ("kind", Json::string("accepted").unwrap()),
                    ("next", request.clone()),
                ])
                .unwrap()
            } else {
                let response = Json::object(vec![
                    ("id", num(round).unwrap()),
                    ("request", request.clone()),
                ])
                .unwrap();
                Json::object(vec![
                    ("kind", Json::string("response").unwrap()),
                    ("response", response),
                ])
                .unwrap()
            };
            journal.append(&event).unwrap();
            expected.push(event.dump());
        }
        drop(journal);
        let bytes = fs::metadata(root.join("part-00000000000000000000.log"))
            .unwrap()
            .len();
        assert!(bytes < 2 * 32 * 8192, "journal grew to {bytes} bytes");
        let mut events = Vec::new();
        let writer = Journal::open(
            &root,
            |e| {
                events.push(e.dump());
                Ok(())
            },
            None,
        )
        .unwrap();
        assert_eq!(writer.diagnostic(), "");
        assert_eq!(events, expected);
        events.clear();
        let mut budget = bytes as usize;
        inspect_read_only(
            &root,
            &mut budget,
            || Ok(()),
            |e| {
                events.push(e.dump());
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(events, expected);
        drop(writer);
        fs::remove_dir_all(root).unwrap();
    }
}
