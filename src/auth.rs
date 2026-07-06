use anyhow::{Context, Result};
use reqwest::Client;
use serde::Deserialize;
use std::fs;
use std::io::Write;
use std::path::Path;

#[derive(Deserialize)]
struct TokenResponse {
    access_token:  String,
    refresh_token: Option<String>,
}

pub enum TokenMode {
    Delegated,
    #[allow(dead_code)]
    AppOnly,
}

/// Get a delegated access token using the stored refresh token.
/// Saves the new refresh token back to `planner_env_path` on success.
/// Falls back to app-only client credentials if `refresh_token` is empty.
pub async fn get_delegated_token(
    client:           &Client,
    tenant_id:        &str,
    client_id:        &str,
    refresh_token:    &str,
    planner_env_path: &Path,
) -> Result<(String, TokenMode)> {
    if refresh_token.is_empty() {
        // No refresh token available — cannot do delegated auth, callers should handle
        anyhow::bail!("no PLANNER_REFRESH_TOKEN in planner.env — cannot use delegated auth");
    }

    let url = format!(
        "https://login.microsoftonline.com/{}/oauth2/v2.0/token",
        tenant_id
    );

    let body = [
        ("grant_type",    "refresh_token"),
        ("client_id",     client_id),
        ("refresh_token", refresh_token),
        ("scope",         "https://graph.microsoft.com/.default offline_access"),
    ];

    let resp = client
        .post(&url)
        .form(&body)
        .send()
        .await
        .context("delegated token request failed")?
        .error_for_status()
        .context("delegated token request returned error")?
        .json::<TokenResponse>()
        .await
        .context("failed to parse delegated token response")?;

    // Rotate refresh token if a new one was issued
    if let Some(new_rt) = resp.refresh_token.as_deref() {
        save_refresh_token(planner_env_path, new_rt)
            .context("failed to save rotated refresh token")?;
    }

    Ok((resp.access_token, TokenMode::Delegated))
}

/// Update `PLANNER_REFRESH_TOKEN=` in the env file, appending the line if it does not exist.
pub fn save_refresh_token(path: &Path, token: &str) -> Result<()> {
    let existing = fs::read_to_string(path)
        .with_context(|| format!("cannot read {}", path.display()))?;

    let new_line = format!("PLANNER_REFRESH_TOKEN={}", token);
    let mut found = false;

    let updated: String = existing
        .lines()
        .map(|line| {
            let stripped = line.strip_prefix("export ").unwrap_or(line);
            if stripped.starts_with("PLANNER_REFRESH_TOKEN=") {
                found = true;
                // Preserve "export " prefix if the original had it
                if line.starts_with("export ") {
                    format!("export {}", new_line)
                } else {
                    new_line.clone()
                }
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");

    let final_content = if found {
        format!("{}\n", updated)
    } else {
        // Append to end, preserving trailing newline
        format!("{}\n{}\n", existing.trim_end_matches('\n'), new_line)
    };

    let mut f = fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path)
        .with_context(|| format!("cannot open {} for writing", path.display()))?;

    f.write_all(final_content.as_bytes())
        .with_context(|| format!("failed to write {}", path.display()))?;

    Ok(())
}

pub async fn get_graph_token(client: &Client, tenant_id: &str, client_id: &str, client_secret: &str) -> Result<String> {
    let url  = format!("https://login.microsoftonline.com/{}/oauth2/v2.0/token", tenant_id);
    let body = [
        ("grant_type",    "client_credentials"),
        ("client_id",     client_id),
        ("client_secret", client_secret),
        ("scope",         "https://graph.microsoft.com/.default"),
    ];

    let resp: TokenResponse = client
        .post(&url)
        .form(&body)
        .send()
        .await
        .context("Azure token request failed")?
        .error_for_status()
        .context("Azure token request returned error")?
        .json()
        .await
        .context("failed to parse token response")?;

    Ok(resp.access_token)
}
