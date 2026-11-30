use super::registry::Outcome;
use crate::{
    auth::Cancel,
    orchestration::profile::RoleProfile,
    protocol::{json::Json, legacy_json_v1::sha256},
    provider::request::{Advertisement, Descriptor, Request},
};
use std::sync::{Arc, OnceLock};

pub(crate) const NAME: &str = "delegate_task";
pub(crate) const START: &str = "start_agent";
pub(crate) const STATUS: &str = "agent_status";
pub(crate) const STEER: &str = "steer_agent";
pub(crate) type Delegate = Arc<
    dyn Fn(&Request, Option<&RoleProfile>, &super::invocation::Invocation, &Cancel) -> Outcome
        + Send
        + Sync,
>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Revision {
    V1,
    V2,
    V3,
    V4,
}

impl Revision {
    pub(crate) fn parse(value: &str) -> Result<Self, &'static str> {
        match value {
            "ansa_delegate_v1" => Ok(Self::V1),
            "ansa_delegate_v2" => Ok(Self::V2),
            "ansa_delegate_v3" => Ok(Self::V3),
            "ansa_delegate_v4" => Ok(Self::V4),
            _ => Err("delegate_revision"),
        }
    }

    pub(crate) fn for_new_lead(base: &Advertisement) -> Result<Self, &'static str> {
        if base.descriptors.iter().any(|d| d.name == NAME) {
            return Err("delegate_catalog_conflict");
        }
        Ok(
            if base
                .descriptors
                .iter()
                .any(|d| matches!(d.name.as_str(), START | STATUS | STEER))
            {
                Self::V2
            } else {
                Self::V4
            },
        )
    }

    pub(crate) fn advertised(tools: &Advertisement) -> Result<Self, &'static str> {
        let descriptor = tools
            .descriptors
            .last()
            .filter(|tool| tool.name == NAME)
            .ok_or("delegate_catalog_conflict")?;
        Self::parse(&descriptor.revision)
    }
}

fn descriptor(revision: Revision) -> Descriptor {
    match revision {
        Revision::V1 => Descriptor {
            name: NAME.into(),
            revision: "ansa_delegate_v1".into(),
            description: "Give one independent task to a helper and receive its final status, summary and findings. Include the context the helper needs. Empty paths allow workspace research. For file changes specify the relative files or directories the helper may read and edit. The lead can run tests itself.".into(),
            schema: Json::parse(r#"{"type":"object","properties":{"task":{"type":"string"},"paths":{"type":"array","items":{"type":"string"}}},"required":["task","paths"],"additionalProperties":false}"#).expect("delegate tool schema"),
        },
        Revision::V2 | Revision::V3 | Revision::V4 => Descriptor {
            name: NAME.into(),
            revision: match revision { Revision::V4 => "ansa_delegate_v4", Revision::V3 => "ansa_delegate_v3", _ => "ansa_delegate_v2" }.into(),
            description: "Give one independent task to a helper and receive its final status, summary and findings. Include the context the helper needs. Use paths for relative files or directories the helper may read and edit. Use read_paths for additional relative files or directories the helper may only read. Pass [] for an unused list. With both lists empty, the helper can research the workspace without editing. The lead can run tests itself.".into(),
            schema: Json::parse(r#"{"type":"object","properties":{"task":{"type":"string"},"paths":{"type":"array","items":{"type":"string"}},"read_paths":{"type":"array","items":{"type":"string"}}},"required":["task","paths","read_paths"],"additionalProperties":false}"#).expect("delegate tool schema"),
        },
    }
}

pub(crate) struct Assignment<'a> {
    pub(crate) task: &'a str,
    pub(crate) writes: Vec<String>,
    pub(crate) reads: Vec<String>,
}

pub(crate) fn assignment<'a>(
    args: &'a Json,
    parent: &Advertisement,
    revision: Revision,
) -> Result<Assignment<'a>, &'static str> {
    let task = args.text_field("task")?;
    if task.trim().is_empty() || !Json::text_fits_frame(task) {
        return Err("delegate_task_text");
    }
    let paths = |field| -> Result<Vec<_>, _> {
        args.field(field)?
            .elements()?
            .iter()
            .map(|p| p.text().map(str::to_owned))
            .collect()
    };
    let writes = paths("paths")?;
    let has = |name: &str| parent.descriptors.iter().any(|tool| tool.name == name);
    if !["list_directory", "read_file", "search_files"]
        .into_iter()
        .all(has)
        || !writes.is_empty() && !has("edit_file")
    {
        return Err("delegate_parent_access");
    }
    super::files::TaskScope::validate_paths(&writes)?;
    let mut reads = writes.clone();
    if !matches!(revision, Revision::V1) {
        let extra = paths("read_paths")?;
        super::files::TaskScope::validate_paths(&extra)?;
        reads.extend(extra);
    }
    Ok(Assignment {
        task,
        writes,
        reads,
    })
}

fn extension(revision: Revision) -> &'static [Descriptor] {
    static V1: OnceLock<Vec<Descriptor>> = OnceLock::new();
    static V2: OnceLock<Vec<Descriptor>> = OnceLock::new();
    static V3: OnceLock<Vec<Descriptor>> = OnceLock::new();
    static V4: OnceLock<Vec<Descriptor>> = OnceLock::new();
    let slot = match revision {
        Revision::V1 => &V1,
        Revision::V2 => &V2,
        Revision::V3 => &V3,
        Revision::V4 => &V4,
    };
    slot.get_or_init(|| build_extension(revision))
}

fn build_extension(revision: Revision) -> Vec<Descriptor> {
    let tool = descriptor(revision);
    let mut extra = Vec::new();
    if matches!(revision, Revision::V3 | Revision::V4) {
        extra.push(Descriptor {
            name: START.into(), revision: "ansa_start_agent_v1".into(),
            description: "Start an independent helper. Returns agent_id as soon as the assignment is saved. Use agent_status to read its public messages, tool results and final report. Paths and read_paths have the same scope as delegate_task.".into(),
            schema: tool.schema.clone(),
        });
        extra.push(Descriptor {
            name: STATUS.into(), revision: "ansa_agent_status_v1".into(),
            description: "Read this helper's public updates and final report. Start at cursor 0 and continue with next_cursor. Set wait=true to wait for completion.".into(),
            schema: Json::parse(r#"{"type":"object","properties":{"agent_id":{"type":"string"},"cursor":{"type":"integer"},"wait":{"type":"boolean"}},"required":["agent_id","cursor","wait"],"additionalProperties":false}"#).expect("agent status schema"),
        });
        extra.push(Descriptor {
            name: STEER.into(), revision: "ansa_steer_agent_v1".into(),
            description: "Queue a clarification for this running helper's existing assignment. The helper receives it at its next action boundary. The assignment's file access remains fixed.".into(),
            schema: Json::parse(r#"{"type":"object","properties":{"agent_id":{"type":"string"},"text":{"type":"string"}},"required":["agent_id","text"],"additionalProperties":false}"#).expect("agent steer schema"),
        });
    }
    extra.push(tool);
    extra
}

/// Only the compiled lead tools may extend a full base catalogue.
pub(crate) fn fits_lead_catalogue(tools: &Advertisement) -> bool {
    let Ok(revision) = Revision::advertised(tools) else {
        return false;
    };
    let Some(base) = tools.descriptors.strip_suffix(extension(revision)) else {
        return false;
    };
    base.len() <= Advertisement::MAX_BASE_TOOLS
        && !base
            .iter()
            .any(|d| extension(revision).iter().any(|extra| extra.name == d.name))
}

/// The journal keeps the base catalogue unchanged across lead and ordinary turns.
pub(crate) fn advertise(
    base: &Advertisement,
    revision: Revision,
) -> Result<Advertisement, &'static str> {
    let extra = extension(revision);
    if base.descriptors.len() > Advertisement::MAX_BASE_TOOLS
        || base
            .descriptors
            .iter()
            .any(|d| extra.iter().any(|e| e.name == d.name))
    {
        return Err("delegate_catalog_conflict");
    }
    let mut result = base.clone();
    let revisions = extra
        .iter()
        .map(|d| d.revision.as_str())
        .collect::<Vec<_>>()
        .join("/");
    result.revision = sha256(format!("{}/{revisions}", base.revision).as_bytes());
    result.descriptors.extend_from_slice(extra);
    Ok(result)
}

#[cfg(test)]
#[test]
fn full_catalogues_keep_their_base_tools_and_only_accept_compiled_lead_extensions() {
    use crate::provider::request::{Binding, Epoch};

    let binding = Binding {
        provider: "openai-siwc".into(),
        account: "offline-fixture".into(),
        requested_model: "gpt-6.1-sol".into(),
        returned_model: "gpt-6.1-sol".into(),
    };
    let base_epoch = Epoch {
        id: "full-catalogue".into(),
        instructions: "Check the registered tools".into(),
        exact_state: Json::parse("{}").unwrap(),
    };
    let catalogue = |count: usize| Advertisement {
        revision: "registered".into(),
        descriptors: (0..count)
            .map(|i| Descriptor {
                name: format!("registered_{i}"),
                ..descriptor(Revision::V1)
            })
            .collect(),
    };
    for count in [60, 61, 63, 64] {
        let base = catalogue(count);
        let tools = advertise(&base, Revision::for_new_lead(&base).unwrap()).unwrap();
        assert_eq!(&tools.descriptors[..count], &base.descriptors);
        assert_eq!(tools.descriptors.len(), count + 4);
        let epoch = Epoch {
            exact_state: Json::object(vec![
                ("purpose", Json::string("orchestration_lead").unwrap()),
                ("tools_revision", Json::string(&tools.revision).unwrap()),
            ])
            .unwrap(),
            ..base_epoch.clone()
        };
        let request = Request::new(binding.clone(), epoch.clone(), tools.clone(), vec![]).unwrap();
        assert_eq!(Request::load(&request.save().unwrap()).unwrap(), request);
        if count + 4 > Advertisement::MAX_BASE_TOOLS {
            assert!(
                Request::new(binding.clone(), base_epoch.clone(), tools.clone(), vec![]).is_err()
            );
            let mut altered = tools;
            altered.descriptors[count].description.push('!');
            assert!(Request::new(binding.clone(), epoch, altered, vec![]).is_err());
        }
    }
    let mut reserved = catalogue(64);
    reserved.descriptors[0].name = STATUS.into();
    assert_eq!(Revision::for_new_lead(&reserved), Ok(Revision::V2));
    assert!(fits_lead_catalogue(
        &advertise(&reserved, Revision::V2).unwrap()
    ));
    reserved.descriptors[1].name = NAME.into();
    assert_eq!(
        Revision::for_new_lead(&reserved),
        Err("delegate_catalog_conflict")
    );
    assert!(advertise(&catalogue(65), Revision::V3).is_err());
}

#[cfg(test)]
#[test]
fn delegated_read_path_stays_read_only_in_the_compiled_tools() {
    use super::{
        files::{TaskScope, local_task_tools, local_tools},
        invocation::Invocation,
    };
    use crate::{
        config::{agent_epoch, load_agent_settings},
        provider::replay::{Effects, Execution},
    };

    let root = std::env::temp_dir().join(format!(
        "ansa-delegate-scope-{}",
        crate::auth::pkce::random_token(16).unwrap()
    ));
    ansa_linux::fs::create_private_leaf(&root).unwrap();
    let cwd = root.join("work");
    std::fs::create_dir(&cwd).unwrap();
    std::fs::write(cwd.join("report.txt"), "current\n").unwrap();
    std::fs::write(cwd.join("check.sh"), "test fixture\n").unwrap();
    let settings = load_agent_settings(&cwd, &root).unwrap();
    let epoch = agent_epoch(&settings).unwrap();
    let token = sha256(
        epoch
            .exact_state
            .field("instructions")
            .unwrap()
            .dump()
            .as_bytes(),
    );
    let auth = root.join("auth");
    let worker = std::env::current_exe().unwrap();
    let base = local_tools(
        settings.clone(),
        epoch.clone(),
        &root.join("parent"),
        &auth,
        &worker,
    )
    .unwrap();
    let arguments = Json::parse(
        r#"{"task":"Fix the report","paths":["report.txt"],"read_paths":["check.sh"]}"#,
    )
    .unwrap();
    let assigned = assignment(&arguments, base.advertisement(), Revision::V2).unwrap();
    let scope = TaskScope::new(&cwd, &assigned.writes)
        .unwrap()
        .restrict_reads(&assigned.reads)
        .unwrap();
    let tools =
        local_task_tools(settings, epoch, &root.join("child"), &auth, &worker, scope).unwrap();
    for (path, expected) in [("report.txt", "current\n"), ("check.sh", "test fixture\n")] {
        let args = Json::parse(
            &serde_json::json!({"path":path,"offset":0,"max_bytes":128,"instruction_token":token})
                .to_string(),
        )
        .unwrap();
        let outcome = (tools.definition("read_file").unwrap().executor)(&args);
        let output = Json::parse(std::str::from_utf8(outcome.output()).unwrap()).unwrap();
        assert_eq!(output.text_field("content"), Ok(expected));
    }
    let edit = tools.definition("edit_file").unwrap();
    let refused = (tools.policy("edit_file").unwrap().invoke.as_ref().unwrap())(&Invocation {
        operation: "scope:op:1".into(),
        call: "scope-call".into(),
        name: edit.descriptor.name.clone(),
        revision: edit.descriptor.revision.clone(),
        arguments: Json::parse(&serde_json::json!({"path":"check.sh","old_text":"test fixture","new_text":"changed","instruction_token":token}).to_string()).unwrap(),
    }, &Cancel::default());
    assert_eq!(
        (refused.execution(), refused.effects()),
        (Execution::Failed, Effects::KnownResult)
    );
    let output = Json::parse(std::str::from_utf8(refused.output()).unwrap()).unwrap();
    assert_eq!(output.text_field("error"), Ok("task_path_scope"));
    assert!(!output.field("applied").unwrap().boolean().unwrap());
    assert_eq!(
        std::fs::read_to_string(cwd.join("check.sh")).unwrap(),
        "test fixture\n"
    );
    assert!(tools.definition("git_snapshot").is_none());
    std::fs::remove_dir_all(root).unwrap();
}
