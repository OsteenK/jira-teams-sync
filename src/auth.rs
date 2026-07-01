use anyhow::{Context, Result};
use reqwest::Client;
use serde::Deserialize;

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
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
