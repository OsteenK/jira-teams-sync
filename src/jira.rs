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
