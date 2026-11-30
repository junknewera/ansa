//! The fixture gates one provider response while the real child runtime queues a clarification.
use super::*;
use serde_json::{Value, json};
use std::{path::Path, time::Duration};

pub(super) fn items(request: &Request, stop: &Cancel) -> Result<Option<Vec<Json>>> {
    const PARENT: &str = "ASYNC_AGENT_FIXTURE";
    const CHILD: &str = "Read the steering fixture";
    let first = request.input.iter().find_map(|item| {
        (item.text_field("role") == Ok("user"))
            .then(|| item.text_field("content").ok())
            .flatten()
    });
    let parent = matches!(
        first,
        Some(PARENT | "ASYNC_AGENT_EARLY_FINAL" | "ASYNC_AGENT_FAILURE" | "ASYNC_AGENT_HOLD")
    );
    if !parent && first != Some(CHILD) {
        return Ok(None);
    }
    let id = sha256(request.save()?.dump().as_bytes());
    let item_id = &id[..20];
    let message = |text: &str| orchestration_message(&id, text);
    let call = |name: &str, args: Value| {
        Json::parse(&json!({
        "type":"function_call","id":format!("item_{item_id}"),"call_id":format!("call_{item_id}"),
        "namespace":"omh","name":name,"arguments":args.to_string(),"status":"completed"
    }).to_string())
    };
    let outputs: Vec<Value> = request
        .input
        .iter()
        .filter(|item| item.text_field("type") == Ok("function_call_output"))
        .map(|i| serde_json::from_str(i.text_field("output")?).map_err(|_| "fixture_output"))
        .collect::<Result<_>>()?;
    let mut epoch = &request.epoch.exact_state;
    while let Ok(base) = epoch.field("base_state") {
        epoch = base;
    }
    let cwd = Path::new(epoch.field("settings")?.text_field("cwd")?);
    let milestone = cwd.join("child-received-first-result");
    let wait_until = |predicate: &dyn Fn() -> bool| -> Result<()> {
        while !predicate() {
            stop.check()?;
            stop.wait(Duration::from_millis(15));
        }
        Ok(())
    };
    if parent {
        if request.epoch.exact_state.text_field("purpose") == Ok("orchestration_chat") {
            return Ok(Some(vec![message("WAIT_SIDE_REPLY")?]));
        }
        if request.input.iter().any(|item| {
            item.text_field("content").is_ok_and(|text| {
                text.starts_with("The following are host observations")
                    && text.contains("FINISHED_FIRST")
            })
        }) {
            return Ok(Some(vec![message("LEAD_INCORPORATED_FINISHED_FIRST")?]));
        }
        if let Some(id) = request
            .input
            .iter()
            .rev()
            .filter(|item| item.text_field("role") == Ok("user"))
            .find_map(|item| {
                item.text_field("content")
                    .ok()?
                    .strip_prefix("ASYNC_AGENT_REOPEN ")
            })
        {
            return Ok(Some(
                if request
                    .input
                    .last()
                    .is_some_and(|item| item.text_field("role") == Ok("user"))
                {
                    vec![call(
                        "agent_status",
                        json!({"agent_id":id,"cursor":0,"wait":true}),
                    )?]
                } else if outputs.last().is_some_and(|o| {
                    o["active"] == false && o["report"]["summary"] == "SECOND_CONTENT_CONFIRMED"
                }) {
                    vec![message("ARCHIVED_AGENT_CONFIRMED")?]
                } else {
                    return Err("fixture_archived_agent");
                },
            ));
        }
        let agent_id = outputs.first().and_then(|o| o["agent_id"].as_str());
        let items = match outputs.as_slice() {
            [] => vec![call(
                "start_agent",
                json!({"task":CHILD,"paths":[],"read_paths":["first.txt","second.txt"]}),
            )?],
            [_] => {
                wait_until(&|| milestone.exists())?;
                match first {
                    Some("ASYNC_AGENT_EARLY_FINAL") => {
                        return Ok(Some(vec![message("LEAD_EARLY_FINAL")?]));
                    }
                    Some("ASYNC_AGENT_FAILURE") if !cwd.join("finish-held-helper").exists() => {
                        return Err("fixture_parent_failure");
                    }
                    Some("ASYNC_AGENT_FAILURE") => {
                        return Ok(Some(vec![message("LEAD_EARLY_FINAL")?]));
                    }
                    Some("ASYNC_AGENT_HOLD") => {
                        wait_until(&|| !cwd.join("hold-parent-response").exists())?;
                    }
                    _ => {}
                }
                vec![call(
                    "agent_status",
                    json!({"agent_id":agent_id,"cursor":0,"wait":false}),
                )?]
            }
            [_, observation]
                if observation["active"] == true
                    && observation["updates"]
                        .to_string()
                        .contains("CHECKING_FIRST")
                    && observation["updates"].to_string().contains("FIRST_CONTENT") =>
            {
                vec![call(
                    "steer_agent",
                    json!({"agent_id":agent_id,"text":"Keep the first file unchanged."}),
                )?]
            }
            [_, _, sent] if sent["state"] == "queued" => {
                vec![
                    message("LEAD_SAW_FIRST_RESULT")?,
                    call(
                        "agent_status",
                        json!({"agent_id":agent_id,"cursor":0,"wait":true}),
                    )?,
                ]
            }
            [_, _, _, finished]
                if finished["active"] == false
                    && finished["report"]["summary"] == "SECOND_CONTENT_CONFIRMED" =>
            {
                vec![message("LEAD_CONFIRMED_STEERED_RESULT")?]
            }
            _ => return Err("fixture_agent_observation"),
        };
        return Ok(Some(items));
    }
    let token = sha256(epoch.field("instructions")?.dump().as_bytes());
    let read = |path| {
        call(
            "read_file",
            json!({"path":path,"offset":0,"max_bytes":256,"instruction_token":token}),
        )
    };
    let guided = request.input.iter().any(|i| {
        i.text_field("role") == Ok("user") && i.text_field("content") == Ok("Read second.txt now.")
    });
    let items =
        if outputs.is_empty() {
            vec![message("CHECKING_FIRST")?, read("first.txt")?]
        } else if !guided {
            std::fs::write(&milestone, b"ready").map_err(|_| "fixture_marker")?;
            wait_until(&|| !cwd.join("hold-child-response").exists())?;
            if cwd.join("finish-held-helper").exists() {
                return Ok(Some(vec![message(&json!({
                "status":"completed","summary":"FINISHED_FIRST","findings":["read first.txt"],
            }).to_string())?]));
            }
            // An admitted clarification must take effect before this proposed repeat read.
            vec![read("first.txt")?]
        } else if outputs
            .last()
            .is_some_and(|o| o["content"] == "SECOND_CONTENT\n")
        {
            vec![message(
                &json!({"status":"completed","summary":"SECOND_CONTENT_CONFIRMED","findings":[]})
                    .to_string(),
            )?]
        } else {
            vec![read("second.txt")?]
        };
    Ok(Some(items))
}
