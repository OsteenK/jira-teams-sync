mod auth;
mod config;
mod jira;
mod teams;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use reqwest::Client;
use serde_json::json;
use std::path::PathBuf;

// ─── CLI structure ───────────────────────────────────────────────────────────

#[derive(Parser, Debug)]
#[command(name = "jira-teams-sync", about = "Sync Jira tickets to Microsoft Teams Planner")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Sync a single Jira ticket to Teams Planner
    Sync {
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
    },

    /// Bulk sync all open Jira tickets for a market to Teams Planner
    BulkSync {
        /// Market project key, e.g. OFMKE
        #[arg(long)]
        market: String,
    },

    /// Close Jira ticket(s) and re-complete their Teams tasks
    Close {
        /// One or more Jira ticket keys
        #[arg(long = "ticket", num_args = 1..)]
        tickets: Vec<String>,
    },

    /// Complete Teams task(s) as Osteen (delegated auth, no Jira changes)
    Complete {
        /// One or more Jira ticket keys to look up in Teams
        #[arg(long = "ticket", num_args = 1..)]
        tickets: Vec<String>,
    },
}

// ─── Entry point ─────────────────────────────────────────────────────────────

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("error: {:#}", e);
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Command::Sync { ticket, bucket, due, assign } => {
            cmd_sync(ticket, bucket, due, assign).await
        }
        Command::BulkSync { market } => {
            cmd_bulk_sync(market).await
        }
        Command::Close { tickets } => {
            cmd_close(tickets).await
        }
        Command::Complete { tickets } => {
            cmd_complete(tickets).await
        }
    }
}

// ─── Helpers ─────────────────────────────────────────────────────────────────

fn validate_ticket_key(key: &str) -> Result<()> {
    let valid = key.split_once('-').map(|(proj, num)| {
        !proj.is_empty() && num.chars().all(|c| c.is_ascii_digit()) && !num.is_empty()
    }).unwrap_or(false);
    if !valid {
        bail!("invalid ticket key '{}' — expected format: OFMKE-405", key);
    }
    Ok(())
}

fn planner_env_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/root".to_string());
    PathBuf::from(home).join(".claude/planner.env")
}

/// Acquire a delegated token (refresh_token flow) for close/complete commands.
async fn delegated_token(client: &Client) -> Result<String> {
    let creds   = config::load_credentials()?;
    let rt      = creds.refresh_token.unwrap_or_default();
    let env_path = planner_env_path();

    let (token, _mode) = auth::get_delegated_token(
        client,
        &creds.azure_tenant_id,
        &creds.azure_client_id,
        &rt,
        &env_path,
    ).await?;

    Ok(token)
}

// ─── sync ────────────────────────────────────────────────────────────────────

async fn cmd_sync(
    ticket_raw:     String,
    bucket_override: Option<String>,
    due:            Option<String>,
    assign_name:    Option<String>,
) -> Result<()> {
    let ticket_key  = ticket_raw.to_uppercase().replace(' ', "-");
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
        &ticket.summary, &ticket.issue_type, market, &cfg, bucket_override.as_deref(),
    );
    println!("  bucket:   {}", bucket_name);

    let assignee_id: Option<String> = match &assign_name {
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
    let task_title  = config::format_title(&ticket_key, &ticket.summary);
    let teams_prio  = *cfg.priority_map.get(&ticket.priority).unwrap_or(&5);
    let due_str     = due.as_deref().or(ticket.due.as_deref());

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

// ─── bulk-sync ───────────────────────────────────────────────────────────────

async fn cmd_bulk_sync(market_key: String) -> Result<()> {
    let project_key = market_key.to_uppercase().replace(' ', "-");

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

    println!("bulk-sync: {} → Teams ({})", project_key, market.name);

    println!("  fetching open Jira tickets...");
    let jira_tickets = jira::fetch_all_open_tickets(
        &client, &creds.jira_base_url, &creds.jira_email, &creds.jira_token, &project_key,
    ).await?;
    println!("  found {} open tickets in Jira", jira_tickets.len());

    println!("  authenticating with Microsoft Graph...");
    let graph_token = auth::get_graph_token(
        &client, &creds.azure_tenant_id, &creds.azure_client_id, &creds.azure_client_secret,
    ).await?;

    println!("  fetching existing Teams tasks...");
    let plan_tasks = teams::fetch_all_plan_tasks(&client, &graph_token, &market.plan_id).await?;
    println!("  found {} tasks in Teams plan", plan_tasks.len());

    // Build set of existing task titles (lowercase) for fast lookup
    let existing_titles: Vec<String> = plan_tasks
        .iter()
        .filter_map(|t| t.get("title").and_then(serde_json::Value::as_str))
        .map(|s| s.to_lowercase())
        .collect();

    // Always-tagged users
    let osteen  = cfg.users.get("Osteen Kimanzi").cloned();
    let timothy = cfg.users.get("Timothy Wahome").cloned();

    let mut missing: Vec<&jira::JiraTicket> = Vec::new();
    for ticket in &jira_tickets {
        let parts: Vec<&str> = ticket.key.rsplitn(2, '-').collect();
        if parts.len() != 2 { continue; }
        let (number, proj) = (parts[0], parts[1]);
        let patterns = [
            format!("{}[{}]-", proj, number),
            format!("[{}]", ticket.key),
            format!("{}[{}]", proj, number),
        ];
        let already_exists = existing_titles.iter().any(|t| {
            patterns.iter().any(|p| t.contains(&p.to_lowercase()))
        });
        if !already_exists {
            missing.push(ticket);
        }
    }

    println!("  {} tickets not yet in Teams — creating...\n", missing.len());

    let total   = missing.len();
    let mut created = 0usize;
    let skipped = 0usize;
    let mut errors:  Vec<String> = Vec::new();

    for (i, ticket) in missing.iter().enumerate() {
        let idx = i + 1;
        let (bucket_id, bucket_name) = config::resolve_bucket(
            &ticket.summary, &ticket.issue_type, market, &cfg, None,
        );

        let task_title = config::format_title(&ticket.key, &ticket.summary);
        let teams_prio = *cfg.priority_map.get(&ticket.priority).unwrap_or(&5);

        // Double-check existence (race safety) — using the in-memory list is sufficient here
        // since fetch_all_plan_tasks was called just above.

        let create_result = teams::create_task(
            &client, &graph_token, &market.plan_id, &bucket_id,
            &task_title, teams_prio, ticket.due.as_deref(), None,
        ).await;

        let task_id = match create_result {
            Ok(id)  => id,
            Err(e)  => {
                println!("[{}/{}] {} → {} | error: {}", idx, total, ticket.key, bucket_name, e);
                errors.push(format!("{}: {}", ticket.key, e));
                continue;
            }
        };

        // Patch notes
        let mut notes_parts: Vec<String> = Vec::new();
        if !ticket.desc.is_empty() {
            notes_parts.push(ticket.desc.chars().take(3000).collect());
        }
        if !ticket.assignee.is_empty() {
            notes_parts.push(format!("Jira Assignee: {}", ticket.assignee));
        }
        notes_parts.push(format!("Jira: {}", ticket.url));

        if let Err(e) = teams::patch_task_notes(&client, &graph_token, &task_id, &notes_parts.join("\n\n")).await {
            eprintln!("  warn: notes patch failed for {}: {}", ticket.key, e);
        }

        // Assign Osteen + Timothy
        let ids: Vec<&str> = [osteen.as_deref(), timothy.as_deref()]
            .iter()
            .filter_map(|x| *x)
            .collect();

        if !ids.is_empty() {
            if let Err(e) = teams::assign_users(&client, &graph_token, &task_id, &ids).await {
                eprintln!("  warn: assign failed for {}: {}", ticket.key, e);
            }
        }

        println!("[{}/{}] {} → {} | created ✓", idx, total, ticket.key, bucket_name);
        created += 1;
    }

    // Summary
    println!("\n--- bulk-sync summary ---");
    println!("  total open in Jira:  {}", jira_tickets.len());
    println!("  already in Teams:    {}", jira_tickets.len().saturating_sub(total));
    println!("  created:             {}", created);
    println!("  skipped (existing):  {}", skipped);
    println!("  errors:              {}", errors.len());

    if !errors.is_empty() {
        println!("\nfailed tickets:");
        for e in &errors {
            println!("  {}", e);
        }
    }

    // Duplicate verification
    println!("\n  verifying no duplicates...");
    let plan_tasks_after = teams::fetch_all_plan_tasks(&client, &graph_token, &market.plan_id).await?;
    let mut title_counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for task in &plan_tasks_after {
        if let Some(title) = task.get("title").and_then(serde_json::Value::as_str) {
            *title_counts.entry(title.to_lowercase()).or_insert(0) += 1;
        }
    }
    let dupes: Vec<_> = title_counts.iter().filter(|(_, &c)| c > 1).collect();
    if dupes.is_empty() {
        println!("  no duplicates found ✓");
    } else {
        println!("  WARNING: {} duplicate task title(s) detected:", dupes.len());
        for (title, count) in &dupes {
            println!("    ({}) {}", count, title);
        }
    }

    let _ = skipped; // suppress unused warning — skipped stays 0 (all missing tickets are attempted)
    Ok(())
}

// ─── close ───────────────────────────────────────────────────────────────────

async fn cmd_close(ticket_keys: Vec<String>) -> Result<()> {
    if ticket_keys.is_empty() {
        bail!("at least one --ticket is required");
    }

    let cfg   = config::load_config()?;
    let creds = config::load_credentials()?;
    let client = Client::builder().use_rustls_tls().build()?;

    println!("  acquiring delegated Teams token...");
    let graph_token = delegated_token(&client).await?;

    // App-only token for creation lookups (read-only) — reuse for find_existing_task
    let app_token = auth::get_graph_token(
        &client, &creds.azure_tenant_id, &creds.azure_client_id, &creds.azure_client_secret,
    ).await?;

    let total = ticket_keys.len();
    for (i, raw_key) in ticket_keys.iter().enumerate() {
        let key = raw_key.to_uppercase().replace(' ', "-");
        validate_ticket_key(&key)?;

        let project_key = key.rsplit_once('-').map(|(p, _)| p.to_string()).context("invalid key")?;
        let market = match cfg.markets.get(&project_key) {
            Some(m) => m,
            None => {
                eprintln!("[{}/{}] {} — no market config, skipping", i + 1, total, key);
                continue;
            }
        };

        print!("[{}/{}] {} — ", i + 1, total, key);

        // 1. Close Jira
        let jira_result = jira::close_ticket(
            &client, &creds.jira_base_url, &creds.jira_email, &creds.jira_token, &key,
        ).await;

        let jira_status = match jira_result {
            Ok(s)  => s,
            Err(e) => format!("jira error: {}", e),
        };

        // 2. Find Teams task (using app token for read)
        let task_result = teams::find_existing_task(&client, &app_token, &market.plan_id, &key).await;

        let teams_status = match task_result {
            Ok(Some((task_id, _title))) => {
                match teams::complete_task_as_user(&client, &graph_token, &task_id).await {
                    Ok(s)  => s,
                    Err(e) => format!("teams error: {}", e),
                }
            }
            Ok(None)  => "teams: task not found".to_string(),
            Err(e)    => format!("teams lookup error: {}", e),
        };

        println!("jira={} | teams={}", jira_status, teams_status);
    }

    Ok(())
}

// ─── complete ────────────────────────────────────────────────────────────────

async fn cmd_complete(ticket_keys: Vec<String>) -> Result<()> {
    if ticket_keys.is_empty() {
        bail!("at least one --ticket is required");
    }

    let cfg   = config::load_config()?;
    let creds = config::load_credentials()?;
    let client = Client::builder().use_rustls_tls().build()?;

    println!("  acquiring delegated Teams token...");
    let graph_token = delegated_token(&client).await?;

    // App-only for read operations (find_existing_task)
    let app_token = auth::get_graph_token(
        &client, &creds.azure_tenant_id, &creds.azure_client_id, &creds.azure_client_secret,
    ).await?;

    let total = ticket_keys.len();
    for (i, raw_key) in ticket_keys.iter().enumerate() {
        let key = raw_key.to_uppercase().replace(' ', "-");
        validate_ticket_key(&key)?;

        let project_key = key.rsplit_once('-').map(|(p, _)| p.to_string()).context("invalid key")?;
        let market = match cfg.markets.get(&project_key) {
            Some(m) => m,
            None => {
                eprintln!("[{}/{}] {} — no market config, skipping", i + 1, total, key);
                continue;
            }
        };

        print!("[{}/{}] {} — ", i + 1, total, key);

        let task_result = teams::find_existing_task(&client, &app_token, &market.plan_id, &key).await;

        let status = match task_result {
            Ok(Some((task_id, _title))) => {
                match teams::complete_task_as_user(&client, &graph_token, &task_id).await {
                    Ok(s)  => s,
                    Err(e) => format!("error: {}", e),
                }
            }
            Ok(None)  => "task not found in Teams".to_string(),
            Err(e)    => format!("lookup error: {}", e),
        };

        println!("{}", status);
    }

    Ok(())
}
