use anyhow::{anyhow, Context, Result};
use reqwest::Client;
use serde_json::{json, Value};
use std::time::Duration;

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

/// Paginated fetch of all tasks in a plan, following @odata.nextLink.
pub async fn fetch_all_plan_tasks(client: &Client, token: &str, plan_id: &str) -> Result<Vec<Value>> {
    let mut all:      Vec<Value> = Vec::new();
    let mut next_url: Option<String> = Some(
        format!("{}/planner/plans/{}/tasks?$select=id,title,percentComplete", GRAPH, plan_id)
    );

    while let Some(url) = next_url {
        let resp: Value = client
            .get(&url)
            .bearer_auth(token)
            .send()
            .await
            .context("fetch plan tasks request failed")?
            .error_for_status()
            .context("fetch plan tasks returned error")?
            .json()
            .await
            .context("failed to parse plan tasks response")?;

        if let Some(arr) = resp.get("value").and_then(Value::as_array) {
            all.extend(arr.iter().cloned());
        }

        next_url = resp
            .get("@odata.nextLink")
            .and_then(Value::as_str)
            .map(str::to_string);
    }

    Ok(all)
}

/// Complete a task as the delegated user (sets percentComplete = 100).
/// If already 100, re-opens first (0), waits 500 ms, then closes again so completedBy is refreshed.
/// Returns "completed" | "re-completed".
pub async fn complete_task_as_user(client: &Client, token: &str, task_id: &str) -> Result<String> {
    // Fetch current task state + ETag
    let task_url = format!("{}/planner/tasks/{}", GRAPH, task_id);
    let task_resp = client
        .get(&task_url)
        .bearer_auth(token)
        .send()
        .await
        .context("fetch task for complete failed")?
        .error_for_status()
        .context("fetch task for complete returned error")?;

    let etag = task_resp
        .headers()
        .get("ETag")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("*")
        .to_string();

    let task: Value = task_resp.json().await.context("failed to parse task response")?;
    let pct = task.get("percentComplete").and_then(Value::as_u64).unwrap_or(0);

    if pct == 100 {
        // Re-open first
        let etag2 = patch_percent_complete(client, token, &task_url, &etag, 0).await?;
        tokio::time::sleep(Duration::from_millis(500)).await;
        patch_percent_complete(client, token, &task_url, &etag2, 100).await?;
        Ok("re-completed".to_string())
    } else {
        patch_percent_complete(client, token, &task_url, &etag, 100).await?;
        Ok("completed".to_string())
    }
}

/// Helper: PATCH percentComplete on a task; returns the new ETag.
async fn patch_percent_complete(
    client:   &Client,
    token:    &str,
    task_url: &str,
    etag:     &str,
    pct:      u8,
) -> Result<String> {
    let patch_resp = client
        .patch(task_url)
        .bearer_auth(token)
        .header("If-Match", etag)
        .json(&json!({ "percentComplete": pct }))
        .send()
        .await
        .context("patch percentComplete failed")?
        .error_for_status()
        .context("patch percentComplete returned error")?;

    // Re-fetch the task to get the new ETag for any follow-up calls
    let new_etag = patch_resp
        .headers()
        .get("ETag")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("*")
        .to_string();

    // Consume body
    patch_resp.bytes().await.ok();

    // If ETag was not in PATCH response headers, do a fresh GET
    if new_etag == "*" {
        let get_resp = client
            .get(task_url)
            .bearer_auth(token)
            .send()
            .await?
            .error_for_status()?;
        let fresh_etag = get_resp
            .headers()
            .get("ETag")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("*")
            .to_string();
        get_resp.bytes().await.ok();
        return Ok(fresh_etag);
    }

    Ok(new_etag)
}

/// Assign multiple user IDs to a task via PATCH on assignments.
pub async fn assign_users(client: &Client, token: &str, task_id: &str, user_ids: &[&str]) -> Result<()> {
    let task_url = format!("{}/planner/tasks/{}", GRAPH, task_id);

    // Fetch ETag
    let get_resp = client
        .get(&task_url)
        .bearer_auth(token)
        .send()
        .await
        .context("fetch task for assign failed")?
        .error_for_status()
        .context("fetch task for assign returned error")?;

    let etag = get_resp
        .headers()
        .get("ETag")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("*")
        .to_string();

    get_resp.bytes().await.ok();

    let mut assignments = serde_json::Map::new();
    for uid in user_ids {
        assignments.insert(
            uid.to_string(),
            json!({
                "@odata.type": "#microsoft.graph.plannerAssignment",
                "orderHint":   " !"
            }),
        );
    }

    client
        .patch(&task_url)
        .bearer_auth(token)
        .header("If-Match", etag)
        .json(&json!({ "assignments": assignments }))
        .send()
        .await
        .context("assign users PATCH failed")?
        .error_for_status()
        .context("assign users returned error")?;

    Ok(())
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
