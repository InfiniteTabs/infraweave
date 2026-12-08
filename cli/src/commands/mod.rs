pub mod admin;
pub mod api;
pub mod auth;
pub mod claim;
pub mod deployment;
pub mod gitops;
#[cfg(test)]
mod gitops_test;
pub mod mcp;
pub mod mirror;
pub mod module;
pub mod policy;
pub mod project;
pub mod provider;
pub mod stack;
pub mod upgrade;
pub mod vscode;

use anyhow::Result;
use colored::Colorize;
use env_defs::CloudProvider;
use http_client::{http_get_all_projects, is_http_mode_enabled};

use crate::current_region_handler;

pub async fn fetch_all_projects() -> Result<Vec<env_defs::ProjectData>> {
    if is_http_mode_enabled() {
        http_get_all_projects()
            .await?
            .into_iter()
            .map(|v| serde_json::from_value(v).map_err(Into::into))
            .collect()
    } else {
        Ok(current_region_handler().await.get_all_projects().await?)
    }
}

pub fn exit_on_err<T>(result: anyhow::Result<T>) -> T {
    match result {
        Ok(v) => v,
        Err(e) => {
            eprintln!("{}", format!("Error: {}", e).red());
            std::process::exit(1);
        }
    }
}

pub fn exit_on_none<T>(option: Option<T>, message: &str) -> T {
    match option {
        Some(v) => v,
        None => {
            eprintln!("{}", format!("Error: {}", message).red());
            std::process::exit(1);
        }
    }
}

/// Promotes a published module or stack (`kind`) to another track, as it is.
pub async fn handle_promote(kind: &str, name: &str, version: &str, to_track: &str) {
    use env_common::logic::{api_promote::track_of_version, promote, ModuleType};

    let promoted = if is_http_mode_enabled() {
        exit_on_err(
            http_client::http_promote(kind, &track_of_version(version), name, version, to_track)
                .await
                .and_then(|response| {
                    response["version"]
                        .as_str()
                        .map(str::to_string)
                        .ok_or_else(|| anyhow::anyhow!("the API did not say what it promoted to"))
                }),
        )
    } else {
        let handler = crate::current_region_handler().await;
        let all_regions = exit_on_err(handler.get_all_regions().await);
        let module_type = match kind {
            "stack" => ModuleType::Stack,
            _ => ModuleType::Module,
        };
        exit_on_err(
            promote(&handler, module_type, name, version, to_track, &all_regions)
                .await
                .map(|promoted| promoted.version)
                .map_err(anyhow::Error::from),
        )
    };
    println!("{name} {version} is now {promoted} on {to_track}");
}
