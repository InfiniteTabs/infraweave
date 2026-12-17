//! `infraweave api get`: one authenticated GET for callers that are not Rust, such as the VS Code
//! panel. stdout carries only the JSON. Read-only: publishing and deploying have their own commands
//! with their own confirmations.

use anyhow::{Context, Result};

pub async fn get(path: &str) -> Result<()> {
    let path = format!("/{}", path.trim_start_matches('/'));
    let body = http_client::http_get(&path).await?;
    println!(
        "{}",
        serde_json::to_string(&body).context("could not print the response")?
    );
    Ok(())
}
