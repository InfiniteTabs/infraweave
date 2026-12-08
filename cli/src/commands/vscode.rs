//! `infraweave vscode install`: installs the extension carried in this binary with the editor's
//! own `--install-extension`, so the panel always matches the CLI.

use anyhow::{anyhow, Context, Result};
use colored::Colorize;
use std::path::{Path, PathBuf};
use std::process::Command;

/// `None` for a source build with no packaged extension; it says so rather than failing to build.
#[cfg(has_vsix)]
const EXTENSION: Option<&[u8]> = Some(include_bytes!(concat!(env!("OUT_DIR"), "/extension.vsix")));
#[cfg(not(has_vsix))]
const EXTENSION: Option<&[u8]> = None;

/// Editors that take VS Code extensions, in the order worth trying.
const EDITORS: [&str; 4] = ["code", "cursor", "windsurf", "code-insiders"];

pub async fn install(vsix: Option<PathBuf>, editor: Option<String>) -> Result<()> {
    let package = match &vsix {
        Some(path) => {
            if !path.is_file() {
                return Err(anyhow!("there is no file at {}", path.display()));
            }
            path.clone()
        }
        None => unpack_embedded()?,
    };

    let editor = match editor {
        Some(named) => {
            if !on_path(&named) {
                return Err(anyhow!(
                    "`{named}` is not on your PATH. In VS Code, run the command \
                     \"Shell Command: Install 'code' command in PATH\"."
                ));
            }
            named
        }
        None => EDITORS
            .iter()
            .find(|candidate| on_path(candidate))
            .map(|found| found.to_string())
            .ok_or_else(|| {
                anyhow!(
                    "could not find an editor command ({}). In VS Code, run \"Shell Command: \
                     Install 'code' command in PATH\", or pass --editor.",
                    EDITORS.join(", ")
                )
            })?,
    };

    println!(
        "Installing the InfraWeave extension into {}...",
        editor.bold()
    );

    let status = Command::new(&editor)
        .arg("--install-extension")
        .arg(&package)
        .arg("--force")
        .status()
        .with_context(|| format!("could not run `{editor}`"))?;

    if !status.success() {
        return Err(anyhow!(
            "`{editor} --install-extension` failed; the extension is at {}",
            package.display()
        ));
    }

    println!("\n{}", "Installed.".green());
    println!(
        "Right-click a module or stack folder (.tf files, or YAML claims) and choose \"InfraWeave: Open Builder\"."
    );
    println!("\nTo let a coding agent edit the same files:");
    println!("{}", super::mcp::agent_setup_hint());
    Ok(())
}

fn unpack_embedded() -> Result<PathBuf> {
    let bytes = EXTENSION.ok_or_else(|| {
        anyhow!(
            "this build carries no extension. Build one, then point the CLI build at it:\n\n  \
             cd infraweave-frontend && npm run package:vscode\n  \
             INFRAWEAVE_VSIX=../infraweave-frontend/vscode/infraweave.vsix cargo build -p cli\n\n\
             Or install a package you already have: infraweave vscode install --vsix <path>"
        )
    })?;

    let path = std::env::temp_dir().join(format!("infraweave-{}.vsix", env!("APP_VERSION")));
    std::fs::write(&path, bytes).with_context(|| format!("could not write {}", path.display()))?;
    Ok(path)
}

/// Whether a command can be run, without running anything that has an effect.
fn on_path(command: &str) -> bool {
    if Path::new(command).is_absolute() {
        return Path::new(command).is_file();
    }
    std::env::var_os("PATH")
        .map(|paths| {
            std::env::split_paths(&paths).any(|dir| {
                let candidate = dir.join(command);
                candidate.is_file() || candidate.with_extension("cmd").is_file()
            })
        })
        .unwrap_or(false)
}
