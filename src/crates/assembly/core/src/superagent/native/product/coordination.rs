//! Only a fresh request from the owner may inspect private Worker history
//! or operate on other tickets. Delivery addresses never come from tool input.
use super::*;
use schemars::JsonSchema;
use serde_json::json;

pub(super) const OWNER: &str = "device:owner";

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Read {
    resource: Resource,
    ticket: Option<Id>,
    generation: Option<u64>,
    before: Option<usize>,
    offset: Option<usize>,
    limit: Option<usize>,
}
#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Resource {
    Tasks,
    Task,
    Inputs,
    Reports,
    Attempts,
    Transcript,
    Ignored,
    Failures,
}
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Ack {
    delivery: String,
    text: String,
}

pub(super) fn extra_tools() -> Vec<Arc<dyn ProductTool>> {
    let new = |name, description, mut schema: Value, worker| {
        schema["type"] = json!("object");
        Arc::new(ProtocolTool {
            name,
            description,
            schema,
            role: Some(Role { worker }),
        }) as Arc<dyn ProductTool>
    };
    vec![
        new(
            "OrchestratorRead",
            "Owner only. Read ticket data. For transcript turns, supply ticket and optional generation. Follow next_offset within the page and next_before for older turns.",
            schemars::schema_for!(Read).to_value(),
            false,
        ),
        new(
            "OrchestratorManage",
            "Owner only. Use the current ticket revision. Retry resumes the workspace unless fresh is true. Request status only for a missing report. Requeue a failed effect or reassess an ignored delivery.",
            schemars::schema_for!(engine::Management).to_value(),
            false,
        ),
        new(
            "AssignmentAck",
            "Acknowledge a human request in this assignment once. Supply its delivery ID and a concise message.",
            schemars::schema_for!(Ack).to_value(),
            true,
        ),
    ]
}
pub(super) fn extend_schema(name: &str, s: &mut Value) {
    match name {
        "OrchestratorDecide" => {
            for key in ["oneOf", "anyOf"] {
                if let Some(branches) = s.get_mut(key).and_then(Value::as_array_mut) {
                    for branch in branches {
                        let action = branch["properties"]["action"].to_string();
                        if action.contains("dispatch") || action.contains("attach") {
                            branch["properties"]["acknowledgement"] = json!({"type":"string","description":"Immediate acknowledgement in the sender's language."});
                        }
                    }
                }
            }
        }
        "OrchestratorReply" => {
            s["properties"]["purpose"] = json!({"type":"string","enum":["answer","attention","result"],"description":"Result returns to the original request. Answer or attention uses the current verified delivery."})
        }
        "AssignmentReport" => {
            for (field, description) in [
                (
                    "reply_to_delivery",
                    "Answer a specific human request on this ticket",
                ),
                (
                    "question_for_delivery",
                    "Ask the person who sent this ticket input",
                ),
                (
                    "human_action",
                    "Concrete question for a person. On progress it is posted immediately.",
                ),
            ] {
                s["properties"][field] = json!({"type":"string","description":description});
            }
            s["properties"]["clear_question"] = json!({"type":"boolean"});
        }
        _ => {}
    }
}
fn take(args: &mut Value, k: &str) -> Option<Value> {
    args.as_object_mut()?.remove(k).filter(|v| !v.is_null())
}
pub(super) fn report_route(args: &mut Value) -> Result<engine::ReportRoute> {
    let mut fields = json!({});
    for k in [
        "reply_to_delivery",
        "question_for_delivery",
        "human_action",
        "clear_question",
    ] {
        if let Some(v) = take(args, k) {
            fields[k] = v;
        }
    }
    Ok(serde_json::from_value(fields)?)
}
pub(super) fn command(
    id: &Identity,
    name: &str,
    args: &mut Value,
) -> Result<Option<(Authority, Command)>> {
    let cmd = match name {
        "OrchestratorManage" => {
            let Authority::Main(lease) = &id.authority else {
                anyhow::bail!("main session required")
            };
            return Ok(Some((
                Authority::Operator,
                Command::Manage {
                    lease: lease.clone(),
                    owner: OWNER.into(),
                    action: serde_json::from_value(args.clone())?,
                },
            )));
        }
        "OrchestratorDecide" => {
            let Some(ack) = take(args, "acknowledgement") else {
                return Ok(None);
            };
            Command::DecideAck {
                decision: serde_json::from_value(args.clone())?,
                text: serde_json::from_value(ack)?,
            }
        }
        "AssignmentAck" => {
            let Ack { delivery, text } = serde_json::from_value(args.clone())?;
            Command::Acknowledge { delivery, text }
        }
        "OrchestratorReply" => {
            let Some(purpose) = take(args, "purpose") else {
                return Ok(None);
            };
            ensure!(
                args.as_object().is_some_and(|o| o.len() == 1),
                "expected only text and purpose"
            );
            Command::ReplyTo {
                purpose: serde_json::from_value(purpose)?,
                text: serde_json::from_value(args["text"].clone())?,
            }
        }
        _ => return Ok(None),
    };
    Ok(Some((id.authority.clone(), cmd)))
}
pub(super) fn handle(
    id: &Identity,
    auth: Authority,
    command: Command,
    request: &str,
) -> Result<Value> {
    let receipt = id.host.engine()?.handle(request, auth, command, now())?;
    id.host.0.notify.notify_one();
    Ok(serde_json::to_value(receipt)?)
}

pub(super) async fn read(id: &Identity, r: Read) -> Result<Value> {
    let Authority::Main(key) = &id.authority else {
        anyhow::bail!("main session required")
    };
    id.host.engine()?.owner_request(key, OWNER, now())?;
    let ticket = || r.ticket.context("ticket required");
    let current = || -> Result<engine::TicketView> {
        let ticket = ticket()?;
        id.host
            .engine()?
            .owner_tasks(key, OWNER, now())?
            .into_iter()
            .find(|t| t.assignment.ticket == ticket)
            .context("unknown ticket")
    };
    let items = match r.resource {
        Resource::Tasks => {
            serde_json::to_value(id.host.engine()?.owner_tasks(key, OWNER, now())?)?
        }
        Resource::Failures => serde_json::to_value(id.host.snapshot()?.failed_effects)?,
        Resource::Ignored => {
            serde_json::to_value(id.host.engine()?.ignored_inputs(key, OWNER, now())?)?
        }
        Resource::Task => {
            let t = current()?;
            let (inputs, reports) =
                id.host
                    .engine()?
                    .history(key, OWNER, t.assignment.ticket, now())?;
            let mut task = json!(t);
            task["input_count"] = json!(inputs.len());
            task["report_count"] = json!(reports.len());
            task["latest_input"] = json!(inputs.last());
            task["latest_report"] = json!(reports.last());
            return Ok(task);
        }
        Resource::Inputs | Resource::Reports => {
            let (inputs, reports) = id.host.engine()?.history(key, OWNER, ticket()?, now())?;
            if matches!(r.resource, Resource::Inputs) {
                json!(inputs)
            } else {
                json!(reports)
            }
        }
        Resource::Attempts | Resource::Transcript => {
            let attempts = id.host.attempts(current()?.assignment.ticket)?;
            if matches!(r.resource, Resource::Transcript) {
                let a = attempts
                    .iter()
                    .rev()
                    .find(|a| r.generation.is_none_or(|g| g == a.assignment.generation))
                    .context("unknown generation")?;
                let page = id
                    .host
                    .0
                    .io
                    .transcript_page(id.host.instance_id(), a, r.before)
                    .await?;
                id.host.engine()?.owner_request(key, OWNER, now())?;
                return page_items(page, r.offset, r.limit);
            }
            Value::Array(attempts.iter().map(|a|json!({"generation":a.assignment.generation,"phase":a.phase,"report":a.report,"consumed":a.consumed_through})).collect())
        }
    };
    let Value::Array(mut rows) = items else {
        anyhow::bail!("not a list")
    };
    rows.reverse();
    page_items(json!({"items":rows}), r.offset, r.limit)
}
fn page_items(mut page: Value, offset: Option<usize>, limit: Option<usize>) -> Result<Value> {
    let start = offset.unwrap_or(0);
    let n = limit.unwrap_or(10).clamp(1, 30);
    let transcript = page.get("turn").is_some();
    let field = if transcript {
        &mut page["turn"]["items"]
    } else {
        &mut page["items"]
    };
    let rows = field.as_array_mut().context("invalid resource")?;
    let len = rows.len();
    ensure!(start <= len, "invalid offset");
    *rows = rows.drain(start..).take(n).collect();
    page["next_offset"] = json!((start + n < len).then_some(start + n));
    Ok(page)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transcript_pagination_keeps_the_turn_cursor_and_bounds() {
        let page = json!({"turn":{"turnIndex":8,"items":[1,2,3]},"next_before":8});
        let first = page_items(page.clone(), None, Some(2)).unwrap();
        assert_eq!(first["turn"]["items"], json!([1, 2]));
        assert_eq!(first["next_offset"], 2);
        let last = page_items(page.clone(), Some(2), Some(2)).unwrap();
        assert_eq!(last["turn"]["items"], json!([3]));
        assert!(last["next_offset"].is_null());
        assert_eq!(last["next_before"], 8);
        assert!(page_items(page, Some(4), None).is_err());
    }

    #[test]
    fn management_arguments_cannot_override_the_request_owner() {
        let args = json!({"action":"stop","ticket":7,"revision":8,"owner":"device:owner"});
        assert!(serde_json::from_value::<engine::Management>(args).is_err());
    }
}
