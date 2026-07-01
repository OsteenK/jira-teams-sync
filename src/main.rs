mod auth;
mod config;
mod jira;
mod teams;

use anyhow::{bail, Context, Result};
use clap::Parser;
use reqwest::Client;
use serde_json::json;

#[derive(Parser, Debug)]
#[command(name = "jira-teams-sync", about = "Sync a Jira ticket to Microsoft Teams Planner")]
struct Args {
    /// Jira ticket key, e.g. OFMKE-405
    #[arg(long)]
    ticket: String,

    /// Override bucket name (Development / Deployment / System Bugs / Security)
    #[arg(long)]
    bucket: Option<String>,

    /// Due date in YYYY-MM-DD format
    #[arg(long)]
    due: Option<String>,

    /// Assign to a team member by display name, e.g. "Osteen Kimanzi"
    #[arg(long)]
    assign: Option<String>,
}

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("error: {:#}", e);
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let args = Args::parse();

    let ticket_key  = args.ticket.to_uppercase().replace(' ', "-");
    validate_ticket_key(&ticket_key)?;

    let project_key = ticket_key.rsplit_once('-')
        .map(|(p, _)| p.to_string())
        .context("invalid ticket key format")?;

    let cfg    = config::load_config()?;
    let creds  = config::load_credentials()?;
    let market = cfg.markets.get(&project_key).with_context(|| {
        format!(
            "no Teams plan configured for '{}'. Configured: {}",
            project_key,
            cfg.markets.keys().cloned().collect::<Vec<_>>().join(", ")
        )
    })?;

    let client = Client::builder().use_rustls_tls().build()?;

    println!("syncing: {} → Teams ({})", ticket_key, market.name);

    println!("  fetching Jira ticket...");
    let ticket = jira::fetch_ticket(
        &client, &creds.jira_base_url, &creds.jira_email, &creds.jira_token, &ticket_key,
    ).await?;
    println!("  summary:  {}", ticket.summary);
    println!("  priority: {}  status: {}", ticket.priority, ticket.status);

    let (bucket_id, bucket_name) = config::resolve_bucket(
        &ticket.summary, &ticket.issue_type, market, &cfg, args.bucket.as_deref(),
    );
    println!("  bucket:   {}", bucket_name);

    let assignee_id: Option<String> = match &args.assign {
        Some(name) => {
            if let Some(id) = cfg.users.get(name.as_str()) {
                println!("  assign:   {} ({}...)", name, &id[..8]);
                Some(id.clone())
            } else {
                eprintln!("  warn: '{}' not in users map — skipping assignment", name);
                None
            }
        }
        None => {
            if !ticket.assignee.is_empty() {
                cfg.users.get(ticket.assignee.as_str()).cloned()
            } else {
                None
            }
        }
    };

    println!("  authenticating with Microsoft Graph...");
    let graph_token = auth::get_graph_token(
        &client, &creds.azure_tenant_id, &creds.azure_client_id, &creds.azure_client_secret,
    ).await?;

    if let Some((_, existing_title)) = teams::find_existing_task(
        &client, &graph_token, &market.plan_id, &ticket_key,
    ).await? {
        println!("  skipped: task already exists → '{}'", existing_title);
        println!("{}", json!({"skipped": true, "ticket": ticket_key, "reason": "already exists"}));
        return Ok(());
    }

    println!("  creating Teams task...");
    let task_title = config::format_title(&ticket_key, &ticket.summary);
    let teams_prio = *cfg.priority_map.get(&ticket.priority).unwrap_or(&5);
    let due_str    = args.due.as_deref().or(ticket.due.as_deref());

    let task_id = teams::create_task(
        &client, &graph_token, &market.plan_id, &bucket_id,
        &task_title, teams_prio, due_str, assignee_id.as_deref(),
    ).await?;

    let mut notes_parts: Vec<String> = Vec::new();
    if !ticket.desc.is_empty() {
        notes_parts.push(ticket.desc.chars().take(3000).collect());
    }
    if !ticket.assignee.is_empty() {
        notes_parts.push(format!("Jira Assignee: {}", ticket.assignee));
    }
    notes_parts.push(format!("Jira: {}", ticket.url));
    teams::patch_task_notes(&client, &graph_token, &task_id, &notes_parts.join("\n\n")).await?;

    let plan_url = format!(
        "https://tasks.office.com/onfonmobilegroup.com/en-US/Home/Planner/#/plantaskboard?groupId={}&planId={}",
        cfg.group_id, market.plan_id
    );

    println!("\ncreated: {} → Teams task {}...", ticket_key, &task_id[..8]);
    println!("title:   {}", task_title);
    println!("plan:    {} / {}", market.name, bucket_name);
    println!("URL:     {}", plan_url);
    println!("{}", json!({"task_id": task_id, "ticket": ticket_key, "bucket": bucket_name}));

    Ok(())
}

fn validate_ticket_key(key: &str) -> Result<()> {
    let valid = key.split_once('-').map(|(proj, num)| {
        !proj.is_empty() && num.chars().all(|c| c.is_ascii_digit()) && !num.is_empty()
    }).unwrap_or(false);
    if !valid {
        bail!("invalid ticket key '{}' — expected format: OFMKE-405", key);
    }
    Ok(())
}
