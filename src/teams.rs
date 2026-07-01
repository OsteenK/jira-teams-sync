use anyhow::{anyhow, Context, Result};
use reqwest::Client;
use serde_json::{json, Value};

const GRAPH: &str = "https://graph.microsoft.com/v1.0";

pub async fn find_existing_task(client: &Client, token: &str, plan_id: &str, ticket_key: &str) -> Result<Option<(String, String)>> {
    let parts: Vec<&str> = ticket_key.rsplitn(2, '-').collect();
    if parts.len() != 2 { return Ok(None); }
    let (number, project) = (parts[0], parts[1]);

    let patterns = [
        format!("{}[{}]-", project, number),
        format!("[{}]", ticket_key),
        format!("{}[{}]", project, number),
    ];

    let url = format!("{}/planner/plans/{}/tasks?$select=id,title", GRAPH, plan_id);
    let tasks: Value = client
        .get(&url)
        .bearer_auth(token)
        .send().await?
        .error_for_status()?
        .json().await?;

    if let Some(arr) = tasks.get("value").and_then(Value::as_array) {
        for task in arr {
            let title = task.get("title").and_then(Value::as_str).unwrap_or("");
            if patterns.iter().any(|p| title.to_lowercase().contains(&p.to_lowercase())) {
                let id = task.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                return Ok(Some((id, title.to_string())));
            }
        }
    }
    Ok(None)
}

pub async fn create_task(
    client:      &Client,
    token:       &str,
    plan_id:     &str,
    bucket_id:   &str,
    title:       &str,
    priority:    u8,
    due_date:    Option<&str>,
    assignee_id: Option<&str>,
) -> Result<String> {
    let mut payload = json!({
        "planId":   plan_id,
        "bucketId": bucket_id,
        "title":    title,
        "priority": priority,
    });

    if let Some(due) = due_date {
        payload["dueDateTime"] = json!(format!("{}T00:00:00Z", due));
    }

    if let Some(uid) = assignee_id {
        payload["assignments"] = json!({
            uid: {
                "@odata.type": "#microsoft.graph.plannerAssignment",
                "orderHint": " !"
            }
        });
    }

    let task: Value = client
        .post(format!("{}/planner/tasks", GRAPH))
        .bearer_auth(token)
        .json(&payload)
        .send().await?
        .error_for_status()
        .context("failed to create Planner task")?
        .json().await?;

    task.get("id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| anyhow!("no task id in response"))
}

pub async fn patch_task_notes(client: &Client, token: &str, task_id: &str, notes: &str) -> Result<()> {
    // Fetch ETag from task details
    let det_url = format!("{}/planner/tasks/{}/details", GRAPH, task_id);
    let det_resp = client
        .get(&det_url)
        .bearer_auth(token)
        .send().await?
        .error_for_status()?;

    let etag = det_resp
        .headers()
        .get("ETag")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("*")
        .to_string();

    det_resp.json::<Value>().await?; // consume body

    client
        .patch(&det_url)
        .bearer_auth(token)
        .header("If-Match", etag)
        .json(&json!({ "description": notes }))
        .send().await?
        .error_for_status()
        .context("failed to patch task notes")?;

    Ok(())
}
