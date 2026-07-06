use anyhow::{Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use reqwest::Client;
use serde::Deserialize;
use serde_json::Value;

#[derive(Debug)]
pub struct JiraTicket {
    #[allow(dead_code)]
    pub key:      String,
    pub summary:  String,
    pub desc:     String,
    pub priority: String,
    pub status:   String,
    pub assignee: String,
    pub issue_type: String,
    pub due:      Option<String>,
    pub url:      String,
}

#[derive(Deserialize)]
struct IssueResponse {
    fields: Fields,
}

#[derive(Deserialize)]
struct Fields {
    summary:     String,
    description: Option<Value>,
    priority:    Option<NamedField>,
    status:      Option<NamedField>,
    assignee:    Option<DisplayNameField>,
    issuetype:   Option<NamedField>,
    duedate:     Option<String>,
}

#[derive(Deserialize)]
struct NamedField {
    name: String,
}

#[derive(Deserialize)]
struct DisplayNameField {
    #[serde(rename = "displayName")]
    display_name: String,
}

pub async fn fetch_ticket(client: &Client, base_url: &str, email: &str, token: &str, key: &str) -> Result<JiraTicket> {
    let creds  = STANDARD.encode(format!("{}:{}", email, token));
    let url    = format!(
        "{}/rest/api/3/issue/{}?fields=summary,description,priority,status,assignee,issuetype,duedate",
        base_url, key
    );

    let issue: IssueResponse = client
        .get(&url)
        .header("Authorization", format!("Basic {}", creds))
        .header("Content-Type", "application/json")
        .send()
        .await
        .context("Jira request failed")?
        .error_for_status()
        .with_context(|| format!("Jira ticket {} not found", key))?
        .json()
        .await
        .context("failed to parse Jira response")?;

    let f = issue.fields;

    Ok(JiraTicket {
        key:        key.to_string(),
        summary:    f.summary,
        desc:       f.description.as_ref().map(extract_adf_text).unwrap_or_default(),
        priority:   f.priority.map(|p| p.name).unwrap_or_else(|| "Medium".to_string()),
        status:     f.status.map(|s| s.name).unwrap_or_default(),
        assignee:   f.assignee.map(|a| a.display_name).unwrap_or_default(),
        issue_type: f.issuetype.map(|i| i.name).unwrap_or_default(),
        due:        f.duedate,
        url:        format!("{}/browse/{}", base_url, key),
    })
}

/// Fetch all non-Done tickets for a market via paginated JQL search.
/// Uses /rest/api/3/search/jql (v3 endpoint).
pub async fn fetch_all_open_tickets(
    client:   &Client,
    base_url: &str,
    email:    &str,
    token:    &str,
    market:   &str,
) -> Result<Vec<JiraTicket>> {
    let creds = STANDARD.encode(format!("{}:{}", email, token));
    let jql   = format!("project = \"{}\" AND statusCategory != Done ORDER BY created ASC", market);

    let mut tickets:    Vec<JiraTicket> = Vec::new();
    let mut start_at:   u32             = 0;
    let     page_size:  u32             = 50;

    loop {
        let url = format!(
            "{}/rest/api/3/search/jql?jql={}&fields=summary,description,priority,status,assignee,issuetype,duedate&startAt={}&maxResults={}",
            base_url,
            urlencoding_encode(&jql),
            start_at,
            page_size,
        );

        let resp: Value = client
            .get(&url)
            .header("Authorization", format!("Basic {}", creds))
            .header("Content-Type", "application/json")
            .send()
            .await
            .context("Jira JQL search request failed")?
            .error_for_status()
            .context("Jira JQL search returned error")?
            .json()
            .await
            .context("failed to parse Jira JQL response")?;

        let issues = resp
            .get("issues")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        let total = resp.get("total").and_then(Value::as_u64).unwrap_or(0) as u32;

        for issue in &issues {
            let key = issue.get("key").and_then(Value::as_str).unwrap_or("").to_string();
            let f   = match issue.get("fields") {
                Some(v) => v,
                None    => continue,
            };

            let summary    = f.get("summary").and_then(Value::as_str).unwrap_or("").to_string();
            let desc       = f.get("description").map(extract_adf_text).unwrap_or_default();
            let priority   = f.get("priority").and_then(|p| p.get("name")).and_then(Value::as_str).unwrap_or("Medium").to_string();
            let status     = f.get("status").and_then(|s| s.get("name")).and_then(Value::as_str).unwrap_or("").to_string();
            let assignee   = f.get("assignee").and_then(|a| a.get("displayName")).and_then(Value::as_str).unwrap_or("").to_string();
            let issue_type = f.get("issuetype").and_then(|i| i.get("name")).and_then(Value::as_str).unwrap_or("").to_string();
            let due        = f.get("duedate").and_then(Value::as_str).map(str::to_string);
            let url_val    = format!("{}/browse/{}", base_url, key);

            tickets.push(JiraTicket {
                key,
                summary,
                desc,
                priority,
                status,
                assignee,
                issue_type,
                due,
                url: url_val,
            });
        }

        start_at += issues.len() as u32;
        if start_at >= total || issues.is_empty() {
            break;
        }
    }

    Ok(tickets)
}

/// Close a Jira ticket by finding and executing the first matching "done/close/resolve" transition.
/// Returns `"already Done"` if the ticket is already in a Done status category,
/// or `"closed via '<transition name>'"` on success.
pub async fn close_ticket(
    client:   &Client,
    base_url: &str,
    email:    &str,
    token:    &str,
    key:      &str,
) -> Result<String> {
    let creds = STANDARD.encode(format!("{}:{}", email, token));

    // Check current status category
    let issue_url = format!("{}/rest/api/3/issue/{}?fields=status", base_url, key);
    let issue: Value = client
        .get(&issue_url)
        .header("Authorization", format!("Basic {}", creds))
        .header("Content-Type", "application/json")
        .send()
        .await
        .context("Jira issue fetch failed")?
        .error_for_status()
        .with_context(|| format!("Jira ticket {} not found", key))?
        .json()
        .await
        .context("failed to parse issue response")?;

    let status_cat = issue
        .pointer("/fields/status/statusCategory/key")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_lowercase();

    if status_cat == "done" {
        return Ok("already Done".to_string());
    }

    // Fetch available transitions
    let trans_url = format!("{}/rest/api/3/issue/{}/transitions", base_url, key);
    let trans_resp: Value = client
        .get(&trans_url)
        .header("Authorization", format!("Basic {}", creds))
        .header("Content-Type", "application/json")
        .send()
        .await
        .context("Jira transitions request failed")?
        .error_for_status()
        .context("Jira transitions returned error")?
        .json()
        .await
        .context("failed to parse transitions response")?;

    let done_keywords = [
        "done", "closed", "resolved",
        "mark as done", "close issue", "resolve this issue",
    ];

    let transitions = trans_resp.get("transitions").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut chosen_id:   Option<String> = None;
    let mut chosen_name: Option<String> = None;

    'outer: for keyword in &done_keywords {
        for t in &transitions {
            let name = t.get("name").and_then(Value::as_str).unwrap_or("");
            if name.to_lowercase().contains(keyword) {
                chosen_id   = t.get("id").and_then(Value::as_str).map(str::to_string);
                chosen_name = Some(name.to_string());
                break 'outer;
            }
        }
    }

    let transition_id   = chosen_id.ok_or_else(|| anyhow::anyhow!("no done/close transition found for {}", key))?;
    let transition_name = chosen_name.unwrap_or_else(|| transition_id.clone());

    client
        .post(&trans_url)
        .header("Authorization", format!("Basic {}", creds))
        .header("Content-Type", "application/json")
        .json(&serde_json::json!({ "transition": { "id": transition_id } }))
        .send()
        .await
        .context("Jira transition POST failed")?
        .error_for_status()
        .context("Jira transition returned error")?;

    Ok(format!("closed via '{}'", transition_name))
}

/// Simple percent-encode helper for JQL strings in URLs.
fn urlencoding_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9'
            | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            b' ' => out.push('+'),
            _ => {
                out.push('%');
                out.push_str(&format!("{:02X}", b));
            }
        }
    }
    out
}

fn extract_adf_text(node: &Value) -> String {
    extract_adf_inner(node, 0)
}

fn extract_adf_inner(node: &Value, depth: u8) -> String {
    if depth > 10 { return String::new(); }
    match node {
        Value::String(s) => s.clone(),
        Value::Object(obj) => {
            if obj.get("type").and_then(Value::as_str) == Some("text") {
                return obj.get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
            }
            obj.get("content")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .map(|c| extract_adf_inner(c, depth + 1))
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .unwrap_or_default()
        }
        Value::Array(arr) => arr
            .iter()
            .map(|c| extract_adf_inner(c, depth + 1))
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
}
