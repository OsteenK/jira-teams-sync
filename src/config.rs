use anyhow::{Context, Result};
use serde::Deserialize;
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Deserialize, Clone)]
pub struct MarketConfig {
    pub name:           String,
    pub plan_id:        String,
    pub buckets:        HashMap<String, String>,
    pub default_bucket: String,
}

#[derive(Debug, Deserialize)]
pub struct Config {
    pub group_id:       String,
    pub markets:        HashMap<String, MarketConfig>,
    pub priority_map:   HashMap<String, u8>,
    pub bucket_keywords: HashMap<String, Vec<String>>,
    pub users:          HashMap<String, String>,
}

#[derive(Debug)]
pub struct Credentials {
    pub jira_email:    String,
    pub jira_base_url: String,
    pub jira_token:    String,
    pub azure_client_id:     String,
    pub azure_tenant_id:     String,
    pub azure_client_secret: String,
    pub refresh_token: Option<String>,
}

fn config_path() -> PathBuf {
    dirs_next()
        .join(".claude/skills/jira-teams-sync/scripts/config.json")
}

fn dirs_next() -> PathBuf {
    std::env::var("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/root"))
}

pub fn load_config() -> Result<Config> {
    let path = config_path();
    let raw  = fs::read_to_string(&path)
        .with_context(|| format!("config not found: {}", path.display()))?;
    serde_json::from_str(&raw).context("failed to parse config.json")
}

fn load_env_file(path: PathBuf) -> Result<HashMap<String, String>> {
    let raw = fs::read_to_string(&path)
        .with_context(|| format!("env file not found: {}", path.display()))?;
    let mut map = HashMap::new();
    for line in raw.lines() {
        let line = line.trim();
        let line = line.strip_prefix("export ").unwrap_or(line);
        if line.is_empty() || line.starts_with('#') { continue; }
        if let Some((k, v)) = line.split_once('=') {
            let v = v.trim().trim_matches('"').trim_matches('\'');
            map.insert(k.trim().to_string(), v.to_string());
        }
    }
    Ok(map)
}

pub fn load_credentials() -> Result<Credentials> {
    let home     = dirs_next();
    let jira_env = load_env_file(home.join(".claude/jira.env"))?;
    let az_env   = load_env_file(home.join(".claude/planner.env"))?;

    Ok(Credentials {
        jira_email:    jira_env.get("JIRA_EMAIL").context("missing JIRA_EMAIL")?.clone(),
        jira_base_url: jira_env.get("JIRA_BASE_URL").context("missing JIRA_BASE_URL")?.clone(),
        jira_token:    jira_env.get("JIRA_API_TOKEN").context("missing JIRA_API_TOKEN")?.clone(),
        azure_client_id:     az_env.get("AZURE_CLIENT_ID").context("missing AZURE_CLIENT_ID")?.clone(),
        azure_tenant_id:     az_env.get("AZURE_TENANT_ID").context("missing AZURE_TENANT_ID")?.clone(),
        azure_client_secret: az_env.get("AZURE_CLIENT_SECRET").context("missing AZURE_CLIENT_SECRET")?.clone(),
        refresh_token: az_env.get("PLANNER_REFRESH_TOKEN").cloned(),
    })
}

pub fn resolve_bucket(summary: &str, issue_type: &str, market: &MarketConfig, cfg: &Config, override_bucket: Option<&str>) -> (String, String) {
    if let Some(name) = override_bucket {
        if let Some(id) = market.buckets.get(name) {
            return (id.clone(), name.to_string());
        }
        eprintln!("warn: bucket '{}' not found — using default", name);
    }

    let text = format!("{} {}", summary.to_lowercase(), issue_type.to_lowercase());

    let order = ["deployment", "System Bugs", "Security", "Development"];
    for bucket_name in order {
        let key = bucket_name.to_lowercase();
        if let Some(kws) = cfg.bucket_keywords.get(bucket_name)
            .or_else(|| cfg.bucket_keywords.get(&key))
        {
            if kws.iter().any(|k| text.contains(k.as_str())) {
                if let Some(id) = market.buckets.get(bucket_name) {
                    return (id.clone(), bucket_name.to_string());
                }
            }
        }
    }

    (market.default_bucket.clone(), "Development".to_string())
}

pub fn format_title(ticket_key: &str, summary: &str) -> String {
    let parts: Vec<&str> = ticket_key.rsplitn(2, '-').collect();
    if parts.len() == 2 {
        let number  = parts[0];
        let project = parts[1];
        let title   = format!("{}[{}]-{}", project, number, summary);
        title.chars().take(255).collect()
    } else {
        format!("{}-{}", ticket_key, summary).chars().take(255).collect()
    }
}
