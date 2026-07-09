/// task-notifier — Find a Planner task, create its Jira ticket, rename the task,
/// and DM the creator with the ticket number + a direct Teams Planner link.
///
/// Usage:
///   task-notifier --task-id <id>     --market OFMLES
///   task-notifier --search "keyword" --market OFMTZ
///   task-notifier --list-assigned                     # show tasks assigned to me by others
use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use clap::Parser;
use reqwest::Client;
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::PathBuf;

// ── shared helpers (inlined — no workspace crate yet) ────────────────────────

fn home() -> PathBuf {
    dirs_home().unwrap_or_else(|| PathBuf::from("/home/x"))
}

fn dirs_home() -> Option<PathBuf> {
    std::env::var("HOME").ok().map(PathBuf::from)
}

fn load_env(path: &PathBuf) -> Result<std::collections::HashMap<String, String>> {
    let mut map = std::collections::HashMap::new();
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read {}", path.display()))?;
    for line in text.lines() {
        let line = line.trim().strip_prefix("export ").unwrap_or(line).trim();
        if line.starts_with('#') || !line.contains('=') { continue; }
        let (k, v) = line.split_once('=').unwrap();
        map.insert(
            k.trim().to_string(),
            v.trim().trim_matches('"').trim_matches('\'').to_string(),
        );
    }
    Ok(map)
}

fn save_refresh_token(path: &PathBuf, token: &str) -> Result<()> {
    let content = std::fs::read_to_string(path)?;
    let new_line = format!("PLANNER_REFRESH_TOKEN={}", token);
    let mut found = false;
    let lines: Vec<String> = content.lines().map(|l| {
        let stripped = l.strip_prefix("export ").unwrap_or(l);
        if stripped.starts_with("PLANNER_REFRESH_TOKEN=") {
            found = true;
            if l.starts_with("export ") { format!("export {}", new_line) } else { new_line.clone() }
        } else { l.to_string() }
    }).collect();
    let mut out = lines.join("\n");
    if !found { out.push('\n'); out.push_str(&new_line); }
    out.push('\n');
    std::fs::write(path, out)?;
    Ok(())
}

// ── auth ─────────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct TokenResp {
    access_token:  String,
    refresh_token: Option<String>,
}

async fn app_token(client: &Client, az: &std::collections::HashMap<String, String>) -> Result<String> {
    let url  = format!("https://login.microsoftonline.com/{}/oauth2/v2.0/token", az["AZURE_TENANT_ID"]);
    let body = [
        ("grant_type",    "client_credentials"),
        ("client_id",     az["AZURE_CLIENT_ID"].as_str()),
        ("client_secret", az["AZURE_CLIENT_SECRET"].as_str()),
        ("scope",         "https://graph.microsoft.com/.default"),
    ];
    let resp: TokenResp = client.post(&url).form(&body).send().await?
        .error_for_status()?.json().await?;
    Ok(resp.access_token)
}

async fn delegated_token(
    client:     &Client,
    az:         &std::collections::HashMap<String, String>,
    env_path:   &PathBuf,
) -> Result<String> {
    let rt = az.get("PLANNER_REFRESH_TOKEN").map(|s| s.as_str()).unwrap_or("").trim().to_string();
    if rt.is_empty() { bail!("PLANNER_REFRESH_TOKEN not set — run device code auth first"); }

    let url  = format!("https://login.microsoftonline.com/{}/oauth2/v2.0/token", az["AZURE_TENANT_ID"]);
    let body = [
        ("grant_type",    "refresh_token"),
        ("client_id",     az["AZURE_CLIENT_ID"].as_str()),
        ("refresh_token", rt.as_str()),
        ("scope",         "Chat.ReadWrite User.Read offline_access"),
    ];
    let resp: TokenResp = client.post(&url).form(&body).send().await?
        .error_for_status()?.json().await?;
    if let Some(new_rt) = &resp.refresh_token {
        save_refresh_token(env_path, new_rt).ok();
    }
    Ok(resp.access_token)
}

// ── graph helpers ─────────────────────────────────────────────────────────────

async fn graph_get(client: &Client, token: &str, url: &str) -> Result<Value> {
    Ok(client.get(url).bearer_auth(token).send().await?
        .error_for_status()?.json().await?)
}

async fn graph_post(client: &Client, token: &str, url: &str, body: &Value) -> Result<Value> {
    Ok(client.post(url).bearer_auth(token).json(body).send().await?
        .error_for_status()?.json().await?)
}

async fn graph_patch(client: &Client, token: &str, url: &str, etag: &str, body: &Value) -> Result<()> {
    client.patch(url).bearer_auth(token).header("If-Match", etag)
        .json(body).send().await?.error_for_status()?;
    Ok(())
}

async fn get_etag(client: &Client, token: &str, url: &str) -> Result<(Value, String)> {
    let resp = client.get(url).bearer_auth(token).send().await?.error_for_status()?;
    let etag = resp.headers().get("ETag")
        .and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let body: Value = resp.json().await?;
    Ok((body, etag))
}

// ── Planner ───────────────────────────────────────────────────────────────────

async fn find_task_by_id(client: &Client, token: &str, task_id: &str) -> Result<Value> {
    graph_get(client, token,
        &format!("https://graph.microsoft.com/v1.0/planner/tasks/{}?$select=id,title,createdBy,assignments,percentComplete", task_id))
        .await
}

async fn find_task_by_search(client: &Client, token: &str, plan_id: &str, needle: &str) -> Result<Option<Value>> {
    let url = format!(
        "https://graph.microsoft.com/v1.0/planner/plans/{}/tasks?$select=id,title,createdBy,assignments,percentComplete",
        plan_id
    );
    let data = graph_get(client, token, &url).await?;
    let low  = needle.to_lowercase();
    for task in data["value"].as_array().unwrap_or(&vec![]) {
        if task["title"].as_str().unwrap_or("").to_lowercase().contains(&low) {
            return Ok(Some(task.clone()));
        }
    }
    Ok(None)
}

async fn fetch_assigned_tasks(
    client: &Client, token: &str,
    plan_id: &str, my_id: &str,
) -> Result<Vec<Value>> {
    let url = format!(
        "https://graph.microsoft.com/v1.0/planner/plans/{}/tasks\
         ?$select=id,title,createdBy,createdDateTime,assignments,percentComplete",
        plan_id
    );
    let data  = graph_get(client, token, &url).await?;
    let tasks = data["value"].as_array().cloned().unwrap_or_default();
    Ok(tasks.into_iter().filter(|t| {
        let pct    = t["percentComplete"].as_u64().unwrap_or(0);
        let assigned = t["assignments"].as_object()
            .map(|m| m.contains_key(my_id)).unwrap_or(false);
        let created_by = t["createdBy"]["user"]["id"].as_str().unwrap_or("");
        pct < 100 && assigned && created_by != my_id
    }).collect())
}

async fn patch_task_title(client: &Client, token: &str, task_id: &str, new_title: &str) -> Result<()> {
    let url      = format!("https://graph.microsoft.com/v1.0/planner/tasks/{}", task_id);
    let (_, etag) = get_etag(client, token, &url).await?;
    graph_patch(client, token, &url, &etag, &json!({"title": new_title})).await
}

// ── Jira ──────────────────────────────────────────────────────────────────────

async fn create_jira_ticket(
    client:   &Client,
    jira:     &std::collections::HashMap<String, String>,
    project:  &str,
    summary:  &str,
    priority: &str,
) -> Result<String> {
    let creds = STANDARD.encode(format!("{}:{}", jira["JIRA_EMAIL"], jira["JIRA_API_TOKEN"]));
    let url   = format!("{}/rest/api/3/issue", jira["JIRA_BASE_URL"]);
    let resp: Value = client.post(&url)
        .header("Authorization", format!("Basic {}", creds))
        .json(&json!({
            "fields": {
                "project":   {"key": project},
                "summary":   summary,
                "issuetype": {"name": "Task"},
                "priority":  {"name": priority},
            }
        }))
        .send().await?.error_for_status()?.json().await?;
    resp["key"].as_str().map(|s| s.to_string())
        .context("Jira response missing 'key' field")
}

// ── Teams DM ─────────────────────────────────────────────────────────────────

async fn get_my_id(client: &Client, token: &str) -> Result<String> {
    let me = graph_get(client, token, "https://graph.microsoft.com/v1.0/me?$select=id").await?;
    me["id"].as_str().map(|s| s.to_string()).context("could not get my user ID")
}

async fn get_or_create_1on1(client: &Client, token: &str, my_id: &str, recipient_id: &str) -> Result<String> {
    let chat: Value = graph_post(client, token, "https://graph.microsoft.com/v1.0/chats",
        &json!({
            "chatType": "oneOnOne",
            "members": [
                {
                    "@odata.type": "#microsoft.graph.aadUserConversationMember",
                    "roles": ["owner"],
                    "user@odata.bind": format!("https://graph.microsoft.com/v1.0/users('{}')", my_id),
                },
                {
                    "@odata.type": "#microsoft.graph.aadUserConversationMember",
                    "roles": ["owner"],
                    "user@odata.bind": format!("https://graph.microsoft.com/v1.0/users('{}')", recipient_id),
                },
            ]
        })).await?;
    chat["id"].as_str().map(|s| s.to_string()).context("could not get chat ID")
}

fn planner_deep_link(tenant_id: &str, task_id: &str) -> String {
    let web_raw     = "https://tasks.teams.microsoft.com/teamsui/personalApp/alltasklists";
    let context_raw = format!(
        r#"{{"subEntityId":"/v1/assignedtome/view/board/task/{}"}}"#, task_id
    );
    let web_url = urlencoding::encode(web_raw);
    let context = urlencoding::encode(&context_raw);
    format!(
        "https://teams.microsoft.com/l/entity/com.microsoft.teamspace.tab.planner/mytasks\
         ?tenantId={}&webUrl={}&context={}",
        tenant_id, web_url, context
    )
}

async fn send_dm(
    client:      &Client,
    token:       &str,
    chat_id:     &str,
    jira_key:    &str,
    task_title:  &str,
    planner_url: &str,
) -> Result<()> {
    let html = format!(
        "<p>Hi — Jira ticket <b>{jira_key}</b> has been created for your Planner task:<br/><br/>\
         <b>Task:</b> {task_title}<br/>\
         <b>Ticket:</b> {jira_key}<br/>\
         <b>Planner:</b> <a href=\"{planner_url}\">{planner_url}</a></p>"
    );
    graph_post(client, token,
        &format!("https://graph.microsoft.com/v1.0/chats/{}/messages", chat_id),
        &json!({"body": {"contentType": "html", "content": html}})).await?;
    Ok(())
}

// ── CLI ───────────────────────────────────────────────────────────────────────

#[derive(Parser, Debug)]
#[command(
    name = "task-notifier",
    about = "Create a Jira ticket for a Planner task, rename it, and DM the assignor"
)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(clap::Subcommand, Debug)]
enum Cmd {
    /// Create ticket for a specific task (by ID or title search) and DM creator
    Create {
        #[arg(long, conflicts_with = "search")]
        task_id: Option<String>,

        #[arg(long, conflicts_with = "task_id")]
        search: Option<String>,

        #[arg(long)]
        market: String,

        #[arg(long, default_value = "Medium",
              value_parser = ["Highest","High","Medium","Low"])]
        priority: String,

        #[arg(long)]
        dry_run: bool,
    },

    /// List all open Planner tasks assigned to me by others (across all markets)
    ListAssigned,
}

// ── main ──────────────────────────────────────────────────────────────────────

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    let planner_env_path = home().join(".claude/planner.env");
    let jira_env_path    = home().join(".claude/jira.env");
    let config_path      = home().join(".claude/skills/jira-teams-sync/scripts/config.json");

    let az    = load_env(&planner_env_path)?;
    let jira  = load_env(&jira_env_path)?;
    let cfg: Value = serde_json::from_str(
        &std::fs::read_to_string(&config_path)
            .context("cannot read config.json")?
    )?;

    let client = Client::builder().use_rustls_tls().build()?;

    match cli.command {
        Cmd::ListAssigned => {
            let app_tok = app_token(&client, &az).await?;
            let del_tok = delegated_token(&client, &az, &planner_env_path).await?;
            let my_id   = get_my_id(&client, &del_tok).await?;

            println!("Open tasks assigned to you by others:\n");
            let markets = cfg["markets"].as_object().context("bad config")?;
            for (mkt, mcfg) in markets {
                let plan_id = mcfg["plan_id"].as_str().unwrap_or("");
                let tasks   = fetch_assigned_tasks(&client, &app_tok, plan_id, &my_id).await?;
                if !tasks.is_empty() {
                    println!("── {} ──", mkt);
                    for t in &tasks {
                        let title   = t["title"].as_str().unwrap_or("");
                        let task_id = t["id"].as_str().unwrap_or("");
                        let created = t["createdDateTime"].as_str().unwrap_or("")
                            .get(..16).unwrap_or("");
                        let creator = t["createdBy"]["user"]["id"].as_str().unwrap_or("?");
                        println!("  [{created}]  {title}");
                        println!("    task-id: {task_id}  creator: {creator}");
                    }
                    println!();
                }
            }
        }

        Cmd::Create { task_id, search, market, priority, dry_run } => {
            let market = market.to_uppercase();
            let mcfg   = cfg["markets"].get(&market)
                .with_context(|| format!("market '{}' not in config", market))?;
            let plan_id   = mcfg["plan_id"].as_str().unwrap_or("");
            let tenant_id = az.get("AZURE_TENANT_ID").map(|s| s.as_str()).unwrap_or("");

            let app_tok = app_token(&client, &az).await?;
            let del_tok = delegated_token(&client, &az, &planner_env_path).await?;
            let my_id   = get_my_id(&client, &del_tok).await?;

            // 1. Find task
            println!("[1/4] finding task...");
            let task = if let Some(id) = &task_id {
                find_task_by_id(&client, &app_tok, id).await?
            } else if let Some(q) = &search {
                find_task_by_search(&client, &app_tok, plan_id, q).await?
                    .context("no matching task found")?
            } else {
                bail!("provide --task-id or --search");
            };

            let tid        = task["id"].as_str().unwrap_or("").to_string();
            let old_title  = task["title"].as_str().unwrap_or("").to_string();
            let creator_id = task["createdBy"]["user"]["id"].as_str().unwrap_or("").to_string();
            println!("  task:    {}", &old_title[..old_title.len().min(70)]);

            // Strip existing ticket prefix if present
            let bracket_re = regex::Regex::new(r"^OFM[A-Z]+\[\d+\]-?\s*").unwrap();
            let clean_summary = bracket_re.replace(&old_title, "").trim().to_string();
            let clean_summary = if clean_summary.is_empty() { old_title.clone() } else { clean_summary };

            // 2. Create Jira ticket (skip if already has one)
            let jira_key = if bracket_re.is_match(&old_title) {
                let existing = regex::Regex::new(r"(OFM[A-Z]+)\[(\d+)\]").unwrap();
                if let Some(cap) = existing.captures(&old_title) {
                    let key = format!("{}-{}", &cap[1], &cap[2]);
                    println!("[2/4] ticket already exists: {}", key);
                    key
                } else {
                    bail!("could not parse existing ticket key from title");
                }
            } else {
                println!("[2/4] creating Jira ticket in {}...", market);
                if dry_run {
                    println!("  [dry-run] would create: {} / {}", market, clean_summary);
                    format!("{}-DRY", market)
                } else {
                    let key = create_jira_ticket(&client, &jira, &market, &clean_summary, &priority).await?;
                    println!("  created: {}", key);
                    key
                }
            };

            // 3. Rename Planner task
            let (proj, num) = jira_key.rsplit_once('-').context("bad jira key")?;
            let new_title   = format!("{}[{}]-{}", proj, num, clean_summary);
            let new_title   = &new_title[..new_title.len().min(255)];

            if new_title != old_title {
                println!("[3/4] renaming task...");
                if dry_run {
                    println!("  [dry-run] → {}", &new_title[..new_title.len().min(70)]);
                } else {
                    patch_task_title(&client, &app_tok, &tid, new_title).await?;
                    println!("  renamed: {}", &new_title[..new_title.len().min(70)]);
                }
            } else {
                println!("[3/4] title already correct — skipping rename");
            }

            // 4. DM creator
            println!("[4/4] sending DM to task creator...");
            if creator_id.is_empty() {
                println!("  warn: creator unknown — skipping DM");
            } else if dry_run {
                println!("  [dry-run] would DM {} with ticket {}", creator_id, jira_key);
            } else {
                let planner_url = planner_deep_link(tenant_id, &tid);
                let chat_id     = get_or_create_1on1(&client, &del_tok, &my_id, &creator_id).await?;
                send_dm(&client, &del_tok, &chat_id, &jira_key, new_title, &planner_url).await?;
                println!("  DM sent ✓");
            }

            println!("\n{}", "=".repeat(55));
            println!("done");
            println!("  ticket:  {}", jira_key);
            println!("  task:    {}", &new_title[..new_title.len().min(65)]);
            println!("{}", "=".repeat(55));
        }
    }

    Ok(())
}
