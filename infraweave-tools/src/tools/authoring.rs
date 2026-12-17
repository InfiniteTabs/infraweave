//! Tools that write a module. Each is one editing intent applied through `stack-compose`, and
//! each result ends with the diagnostics the edit left, so the model fixes them on its next turn.

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use env_defs::ModuleResp;
use serde_json::{json, Value};
use stack_compose::{
    self as compose, InputValue, ModuleInterface, ModuleVariable, RepeatKind, ResolvedModule, Type,
};
use std::collections::BTreeMap;
use std::fmt::Write;

use super::common::{canonical_id, latest_by_semver, opt_str};
use crate::{Draft, DraftFile, Tool, ToolContext, ToolDef};

/// `expression` is raw OpenTofu and `value` a literal; keeping them apart stops `"var.name"` from
/// being written as the string `var.name`.
fn input_value(args: &Value) -> Result<InputValue> {
    if let Some(expression) = opt_str(args, "expression") {
        return Ok(InputValue::Expression(expression.to_string()));
    }
    match args.get("value") {
        Some(literal) => Ok(InputValue::Literal(literal.clone())),
        None => Err(anyhow!(
            "give either `expression` (raw OpenTofu, e.g. `var.name`) or `value` (a plain \
             literal, e.g. \"my-bucket\" or 3)"
        )),
    }
}

fn required<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    opt_str(args, key).ok_or_else(|| anyhow!("`{key}` is required"))
}

const PLATFORM_PREFIX: &str = "INFRAWEAVE_";

/// `INFRAWEAVE_` variables are set by the runner and wired into every module call when the stack
/// is composed, so declaring or assigning one by hand would shadow them.
fn refuse_platform_name(kind: &str, name: &str) -> Result<()> {
    if name.to_uppercase().starts_with(PLATFORM_PREFIX) {
        return Err(anyhow!(
            "`{name}` is not yours to set: InfraWeave owns every `{PLATFORM_PREFIX}` name and \
             wires it into each module call when the module is published. Leave it out — do not \
             declare it as an input, assign it, or work around this with a differently spelled \
             version of the same name. Choose a {kind} that describes what the value is for."
        ));
    }
    Ok(())
}

async fn report(ctx: &ToolContext, draft: &Draft, headline: &str) -> String {
    let mut out = format!("{headline}\n\n");
    match diagnose(ctx, draft).await {
        Ok(summary) => out.push_str(&summary),
        Err(error) => {
            let _ = writeln!(out, "Could not check the module: {error}");
        }
    }
    out
}

/// Skips the catalog checks when the catalog cannot be reached, so a network problem never
/// blocks an edit.
async fn diagnose(ctx: &ToolContext, draft: &Draft) -> Result<String> {
    let files = draft.parseable_files();
    let parsed = match compose::parse_stack(&files, draft.config()) {
        Ok(parsed) => parsed,
        Err(error) => {
            return Ok(format!(
                "**This does not parse yet:** {error}\n\nFix that before making further edits."
            ))
        }
    };

    let catalog = fetch_catalog(ctx, &parsed).await.unwrap_or_default();
    let resolved = resolve(&parsed, &catalog);
    // A stack keeping its claims' interface exposes every input a call leaves open.
    let interface = compose::stack_interface(&draft.source_files()).unwrap_or_default();
    let mut diagnostics = match compose::compose_with(&parsed, &resolved, interface) {
        Ok(composition) => composition.diagnostics,
        // Refused only when a call has no resolution, which `validate` reports.
        Err(_) => compose::validate(&parsed),
    };

    // A missing manifest means unfinished, not wrong, so it is advice rather than a problem.
    let (unpublished, manifest_problems): (Vec<_>, Vec<_>) =
        compose::validate_manifest(&draft.source_files(), Some(&parsed))
            .into_iter()
            .partition(|diagnostic| diagnostic.code == "manifest-missing");
    diagnostics.extend(manifest_problems);
    let mut advice = advise(&compose::review(&parsed, &interfaces(&parsed, &catalog)));
    if let Some(missing) = unpublished.first() {
        let line = format!(
            "- {} `write_module_manifest` writes it, checked with the rules publishing uses.\n",
            missing.message
        );
        advice = Some(match advice {
            Some(mut existing) => {
                existing.push_str(&line);
                existing
            }
            None => format!(
                "**Not finished, though** — a valid module is not yet a usable one:\n{line}"
            ),
        });
    }

    if diagnostics.is_empty() {
        let mut out = "No problems. The module is valid as it stands.".to_string();
        if let Some(advice) = advice {
            let _ = write!(out, "\n\n{advice}");
        }
        return Ok(out);
    }

    let mut out = String::new();
    let errors = diagnostics
        .iter()
        .filter(|d| d.severity == compose::Severity::Error)
        .count();
    let _ = writeln!(
        out,
        "**{} problem(s)** ({errors} blocking):\n",
        diagnostics.len()
    );
    for diagnostic in diagnostics.iter().take(20) {
        let severity = match diagnostic.severity {
            compose::Severity::Error => "error",
            compose::Severity::Warning => "warning",
        };
        let where_ = diagnostic
            .block
            .as_deref()
            .or(diagnostic.file.as_deref())
            .unwrap_or("the module");
        let _ = writeln!(
            out,
            "- {severity} in {where_}: {} (`{}`)",
            diagnostic.message, diagnostic.code
        );
    }
    if let Some(advice) = advice {
        let _ = write!(out, "\n{advice}");
    }
    Ok(out)
}

/// Advice, kept apart from the diagnostics so a model does not treat a suggestion as a failure.
/// Each line names the tool call that applies it.
fn advise(review: &compose::Review) -> Option<String> {
    if review.is_empty() {
        return None;
    }

    let mut out =
        String::from("**Not finished, though** — a valid module is not yet a usable one:\n");

    for wire in &review.wires {
        let needed = if wire.required {
            "required"
        } else {
            "optional"
        };
        let ty = wire
            .type_name
            .as_deref()
            .map(|ty| format!(" ({ty})"))
            .unwrap_or_default();
        let fits = wire
            .candidates
            .iter()
            .map(|candidate| format!("`{}`", candidate.expression))
            .collect::<Vec<_>>()
            .join(" or ");
        let _ = writeln!(
            out,
            "- `{}.{}`{ty} is {needed} and has no value. This would fit: {fits} — \
             `set_module_input` with `expression`.",
            wire.id, wire.input
        );
    }

    if !review.unread.is_empty() {
        let ports = review
            .unread
            .iter()
            .take(6)
            .map(|port| format!("`{}.{}`", port.id, port.output))
            .collect::<Vec<_>>()
            .join(", ");
        let _ = writeln!(
            out,
            "- Nothing reads {ports}. Something built and unreachable is half a solution: \
             feed it to another module where it belongs, or hand it back."
        );
    }

    if let Some(naming) = &review.naming {
        let names = naming
            .replaces
            .iter()
            .map(|replacement| format!("`{}`", replacement.variable))
            .collect::<Vec<_>>()
            .join(", ");
        let _ = writeln!(
            out,
            "- {names} are separate questions with one answer. `consolidate_inputs` replaces \
             them with one `var.{}` and a `local.{}` that prefixes each of them.",
            naming.variable, naming.local
        );
    }

    if !review.exposures.is_empty() {
        let outputs = review
            .exposures
            .iter()
            .map(|exposure| format!("`{}` = `{}`", exposure.name, exposure.expression))
            .collect::<Vec<_>>()
            .join("; ");
        let _ = writeln!(
            out,
            "- Worth handing back, with `declare_output`: {outputs}. Compose the value where a \
             raw one is not what the deployer wants — a bare host is a URL with the scheme \
             missing."
        );
    }

    Some(out)
}

/// Fetches every published version of the modules this draft calls.
async fn fetch_catalog(
    ctx: &ToolContext,
    parsed: &compose::ParsedStack,
) -> Result<Vec<ModuleResp>> {
    let mut wanted: BTreeMap<(String, String), ()> = BTreeMap::new();
    for call in &parsed.module_calls {
        if let Some(source) = call.infraweave_source() {
            wanted.insert((call.track(), source.module.clone()), ());
        }
    }

    let mut entries = Vec::new();
    for (track, module) in wanted.into_keys() {
        let path = format!("/api/v1/modules/versions/{track}/{module}");
        if let Ok(value) = ctx.api.get_json(&path).await {
            if let Ok(mut versions) = serde_json::from_value::<Vec<ModuleResp>>(value) {
                entries.append(&mut versions);
            }
        }
    }
    // A module publishing pushed is described from the catalog.
    for call in &parsed.module_calls {
        if let compose::ModuleSource::Oci(source) = &call.source {
            let path = format!(
                "/api/v1/oci/module?source={}",
                urlencoding::encode(&source.raw)
            );
            if let Ok(value) = ctx.api.get_json(&path).await {
                if let Ok(mut described) = serde_json::from_value::<Vec<ModuleResp>>(value) {
                    entries.append(&mut described);
                }
            }
        }
    }
    Ok(entries)
}

/// Mirrors the browser's projection of a catalog response: only the interface matters here.
fn to_resolved(module: &ModuleResp) -> ResolvedModule {
    ResolvedModule {
        vendor_path: None,
        kind: if module.module_type == "stack" {
            compose::ModuleKind::Stack
        } else {
            compose::ModuleKind::Module
        },
        module: module.module.clone(),
        module_name: module.module_name.clone(),
        track: module.track.clone(),
        version: module.version.clone(),
        variables: module
            .tf_variables
            .iter()
            .map(|variable| ModuleVariable {
                name: variable.name.clone(),
                required: variable.required(),
                variable_type: variable._type.as_str().map(str::to_string),
                default: variable.default.clone(),
                nullable: variable.nullable,
                sensitive: variable.sensitive,
                description: variable.description.clone(),
            })
            .collect(),
        outputs: module.tf_outputs.iter().map(|o| o.name.clone()).collect(),
        output_details: module
            .tf_outputs
            .iter()
            .map(|output| {
                (
                    output.name.clone(),
                    compose::OutputDetail {
                        description: output.description.clone(),
                        sensitive: output.sensitive,
                    },
                )
            })
            .collect(),
        providers: module
            .manifest
            .spec
            .providers
            .iter()
            .map(|p| p.name.clone())
            .collect(),
        environment_variables: module.tf_extra_environment_variables.clone(),
    }
}

/// An output has no declared type in OpenTofu, so its type is read from the expression it returns.
fn to_interface(module: &ModuleResp) -> ModuleInterface {
    ModuleInterface::declared(
        module.tf_variables.iter().map(|variable| {
            (
                variable.name.clone(),
                Type::from_json(&variable._type),
                variable.required(),
            )
        }),
        module
            .tf_outputs
            .iter()
            .map(|output| (output.name.clone(), output.value.clone())),
    )
}

/// The package publishing pushed, which plain OpenTofu installs; otherwise the catalog address
/// with `version`.
fn call_source(
    cfg: &compose::ComposeConfig,
    track: &str,
    entry: &ModuleResp,
    provider: Option<&str>,
    version: &str,
) -> (String, Option<String>) {
    match &entry.package {
        Some(package) => (package.source.clone(), None),
        None => (
            compose::module_source(cfg, track, &entry.module, provider),
            Some(version.to_string()),
        ),
    }
}

/// Matches each call to the published version it resolves to.
fn matched<'a>(
    parsed: &compose::ParsedStack,
    catalog: &'a [ModuleResp],
) -> BTreeMap<String, &'a ModuleResp> {
    let mut matched = BTreeMap::new();
    for call in &parsed.module_calls {
        if let compose::ModuleSource::Oci(source) = &call.source {
            if let Some(entry) = catalog.iter().find(|entry| {
                entry
                    .package
                    .as_ref()
                    .is_some_and(|package| package.source == source.raw)
            }) {
                matched.insert(call.name.clone(), entry);
            }
            continue;
        }
        let Some(source) = call.infraweave_source() else {
            continue;
        };
        let Some(constraint) = call.version_constraint() else {
            continue;
        };
        let track = call.track();
        let candidates: Vec<&ModuleResp> = catalog
            .iter()
            .filter(|entry| entry.module == source.module && entry.track == track)
            .collect();
        let versions: Vec<String> = candidates.iter().map(|e| e.version.clone()).collect();
        if let Ok(selected) = compose::version::select(constraint, &versions) {
            if let Some(entry) = candidates.iter().find(|e| e.version == selected) {
                matched.insert(call.name.clone(), *entry);
            }
        }
    }
    matched
}

fn resolve(
    parsed: &compose::ParsedStack,
    catalog: &[ModuleResp],
) -> BTreeMap<String, compose::ResolvedModule> {
    matched(parsed, catalog)
        .into_iter()
        .map(|(call, entry)| (call, to_resolved(entry)))
        .collect()
}

fn interfaces(
    parsed: &compose::ParsedStack,
    catalog: &[ModuleResp],
) -> BTreeMap<String, ModuleInterface> {
    matched(parsed, catalog)
        .into_iter()
        .map(|(call, entry)| (call, to_interface(entry)))
        .collect()
}

pub struct ReadModule;

#[async_trait]
impl Tool for ReadModule {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "read_module_draft",
            description: "Read the OpenTofu the user currently has open in the module builder, \
                file by file, together with everything that is currently wrong with it. Call this \
                first before editing, so you are editing what is actually there.",
            input_schema: json!({ "type": "object", "properties": {} }),
        }
    }

    async fn execute(&self, ctx: &ToolContext, _args: Value) -> Result<String> {
        let draft = ctx.draft()?;
        let files = draft.files();

        let mut out = format!("The module has {} file(s).\n\n", files.len());
        for file in &files {
            let body = if file.contents.trim().is_empty() {
                "(empty)".to_string()
            } else {
                file.contents.clone()
            };
            let _ = writeln!(
                out,
                "### {}\n\n```hcl\n{}\n```\n",
                file.name,
                body.trim_end()
            );
        }
        out.push_str(&diagnose(ctx, draft).await.unwrap_or_default());
        Ok(out)
    }
}

pub struct AddModuleCall;

#[async_trait]
impl Tool for AddModuleCall {
    fn writes(&self) -> bool {
        true
    }

    fn def(&self) -> ToolDef {
        ToolDef {
            name: "add_module_call",
            description: "Add a call to a published InfraWeave module (or stack) to the module \
                being built. Resolves the version from the catalog and writes the source address \
                for you. Call `list_modules` or `describe_module` first to learn the exact module \
                name and what inputs it takes.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "module": { "type": "string", "description": "Catalog module id, e.g. 's3bucket'." },
                    "name": { "type": "string", "description": "Label for this call, e.g. 'assets'. Defaults to the module id. This is how it is referenced: module.<name>.<output>." },
                    "track": { "type": "string", "description": "Release track, e.g. 'dev' or 'stable'. Defaults to the session's track." },
                    "version": { "type": "string", "description": "Exact version or constraint. Defaults to the latest published version on the track." }
                },
                "required": ["module"]
            }),
        }
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<String> {
        let draft = ctx.draft()?;
        let module = required(&args, "module")?;
        let label = opt_str(&args, "name").unwrap_or(module);
        let track = opt_str(&args, "track")
            .map(str::to_string)
            .or_else(|| ctx.default_track.clone())
            .unwrap_or_else(|| "stable".to_string());

        let path = format!("/api/v1/modules/versions/{track}/{module}");
        let published: Vec<ModuleResp> = serde_json::from_value(
            ctx.api
                .get_json(&path)
                .await
                .with_context(|| format!("could not list versions of `{module}` on `{track}`"))?,
        )
        .context("could not parse published versions")?;

        let available: Vec<String> = published.iter().map(|e| e.version.clone()).collect();
        let latest = latest_by_semver(
            published.clone(),
            |entry: &ModuleResp| entry.version.as_str(),
            |entry: &ModuleResp| entry.timestamp.as_str(),
        )
        .map(|latest| latest.item)
        .ok_or_else(|| anyhow!("`{module}` has no published versions on track `{track}`"))?;
        let version = opt_str(&args, "version")
            .map(str::to_string)
            .unwrap_or_else(|| latest.version.clone());
        // The version a constraint selects, whose package a call names exactly.
        let latest = compose::version::select(&version, &available)
            .ok()
            .and_then(|selected| published.into_iter().find(|e| e.version == selected))
            .unwrap_or(latest);

        let provider = latest
            .tf_required_providers
            .first()
            .map(|p| p.source.clone())
            .or_else(|| {
                latest
                    .manifest
                    .spec
                    .providers
                    .first()
                    .map(|p| p.name.clone())
            });

        let (source, call_version) = call_source(
            draft.config(),
            &track,
            &latest,
            provider.as_deref(),
            &version,
        );
        let file = draft.placement_for("module");
        let new_module = compose::NewModule {
            name: label.to_string(),
            source: source.clone(),
            version: call_version,
            inputs: vec![],
        };
        draft.edit_file(&file, |current| compose::add_module(current, &new_module))?;

        let required_inputs: Vec<&str> = latest
            .tf_variables
            .iter()
            .filter(|variable| variable.required())
            .map(|variable| variable.name.as_str())
            .collect();

        let mut headline = format!(
            "Added `module \"{label}\"` to `{file}`, calling `{source}` at version `{version}`."
        );
        if !required_inputs.is_empty() {
            let _ = write!(
                headline,
                "\n\nIt needs these inputs set: {}. This is a reusable module, so a value that \
                 differs per deployment belongs to whoever deploys it: use `expose_module_input` \
                 to make it an input of this module rather than asking the user for a value or \
                 writing a literal. Use a literal only for something genuinely fixed for every \
                 deployment.",
                required_inputs
                    .iter()
                    .map(|name| format!("`{name}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        Ok(report(ctx, draft, &headline).await)
    }
}

pub struct AddModuleFor;

#[async_trait]
impl Tool for AddModuleFor {
    fn writes(&self) -> bool {
        true
    }

    fn def(&self) -> ToolDef {
        ToolDef {
            name: "add_module_for",
            description: "Add infrastructure to the module being built, from a description of what \
                is wanted: \"an s3 bucket\", \"a postgres database\", \"an eks cluster\". Finds the \
                published module that fits, adds the call, turns each of its required arguments \
                into an input of the module being built, and validates the result — the whole job \
                in one call. This is the right tool for any request to add something; do not \
                describe modules back to the user instead of adding one. Optional arguments are \
                left at the module's own defaults unless asked for.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "what": { "type": "string", "description": "What the user asked for, in their words, e.g. 's3 bucket'." },
                    "module": { "type": "string", "description": "Exact catalog module id, when it is already known. Skips the search." },
                    "name": { "type": "string", "description": "Label for the call, e.g. 'assets'. Defaults to the module id." },
                    "track": { "type": "string", "description": "Release track. Defaults to the session's track, then 'stable'." },
                    "version": { "type": "string", "description": "Exact version or constraint. Defaults to the latest on the track." }
                }
            }),
        }
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<String> {
        let draft = ctx.draft()?;
        let wanted = opt_str(&args, "module").or_else(|| opt_str(&args, "what"));
        let wanted = wanted.ok_or_else(|| {
            anyhow!("say what to add: `what` in the user's words, or `module` if you know the id")
        })?;
        let track = opt_str(&args, "track")
            .map(str::to_string)
            .or_else(|| ctx.default_track.clone());

        let published = catalog(ctx).await?;
        if published.is_empty() {
            return Err(anyhow!(
                "the catalog returned nothing; there is no published module to add"
            ));
        }

        let chosen = match opt_str(&args, "module") {
            // A listing shows both the display name and the id, so either is accepted.
            Some(given) => {
                let id = canonical_id(given);
                published
                    .iter()
                    .find(|entry| entry.module == id || entry.module_name.to_lowercase() == id)
                    .map(|entry| entry.module.clone())
                    .ok_or_else(|| {
                        let mut available: Vec<String> = published
                            .iter()
                            .map(|e| format!("`{}`", e.module))
                            .collect();
                        available.sort();
                        available.dedup();
                        anyhow!(
                            "nothing published is called `{given}`. The catalog has: {}",
                            available.join(", ")
                        )
                    })?
            }
            None => match best_match(&published, wanted) {
                Choice::One(module) => module,
                Choice::Several(candidates) => {
                    // An outcome, not an error: the next call names one of these in `module`.
                    let mut out = format!(
                        "More than one published module fits \"{wanted}\" equally well. Ask the \
                         user which one, then call this again with `module` set:\n\n"
                    );
                    for entry in candidates {
                        let _ = writeln!(
                            out,
                            "- `{}` ({}) — {}",
                            entry.module,
                            entry.track,
                            first_line(&entry.description)
                        );
                    }
                    return Ok(out);
                }
                Choice::None => {
                    return Ok(format!(
                        "Nothing published matches \"{wanted}\". Call `list_modules` to see what \
                         is available, and tell the user what there is rather than guessing."
                    ))
                }
            },
        };

        let tracks: Vec<&str> = published
            .iter()
            .filter(|entry| entry.module == chosen)
            .map(|entry| entry.track.as_str())
            .collect();
        let track = track
            .filter(|wanted| tracks.contains(&wanted.as_str()))
            .or_else(|| tracks.contains(&"stable").then(|| "stable".to_string()))
            .or_else(|| tracks.first().map(|track| track.to_string()))
            .ok_or_else(|| anyhow!("`{chosen}` is not published on any track"))?;

        let versions_path = format!("/api/v1/modules/versions/{track}/{chosen}");
        let entries: Vec<ModuleResp> = serde_json::from_value(
            ctx.api
                .get_json(&versions_path)
                .await
                .with_context(|| format!("could not list versions of `{chosen}` on `{track}`"))?,
        )
        .context("could not parse published versions")?;

        let entry = match opt_str(&args, "version") {
            Some(constraint) => {
                let available: Vec<String> =
                    entries.iter().map(|entry| entry.version.clone()).collect();
                let selected = compose::version::select(constraint, &available)
                    .map_err(|error| anyhow!("{error}"))?;
                entries
                    .iter()
                    .find(|entry| entry.version == selected)
                    .cloned()
                    .ok_or_else(|| anyhow!("`{selected}` disappeared from the listing"))?
            }
            None => latest_by_semver(
                entries,
                |entry: &ModuleResp| entry.version.as_str(),
                |entry: &ModuleResp| entry.timestamp.as_str(),
            )
            .map(|latest| latest.item)
            .ok_or_else(|| anyhow!("`{chosen}` has no published versions on `{track}`"))?,
        };

        let label = opt_str(&args, "name").unwrap_or(&chosen).to_string();
        let provider = entry
            .tf_required_providers
            .first()
            .map(|p| p.source.clone())
            .or_else(|| {
                entry
                    .manifest
                    .spec
                    .providers
                    .first()
                    .map(|p| p.name.clone())
            });
        let (source, call_version) = call_source(
            draft.config(),
            &track,
            &entry,
            provider.as_deref(),
            &entry.version,
        );

        let file = draft.placement_for("module");
        draft.edit_file(&file, |current| {
            compose::add_module(
                current,
                &compose::NewModule {
                    name: label.clone(),
                    source: source.clone(),
                    version: call_version.clone(),
                    inputs: vec![],
                },
            )
        })?;

        // Required arguments differ per deployment, so they become inputs of this module.
        let exposed = expose_required(draft, &label, &entry)?;

        let mut headline = format!(
            "Added `module \"{label}\"` to `{file}`: `{chosen}` {} from the `{track}` track.",
            entry.version
        );
        if exposed.is_empty() {
            headline.push_str(" It required no inputs.");
        } else {
            let _ = write!(
                headline,
                "\n\nIts required arguments are now inputs of this module, for whoever deploys \
                 it to supply: {}.",
                exposed
                    .iter()
                    .map(|name| format!("`var.{name}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        let optional: Vec<&str> = entry
            .tf_variables
            .iter()
            .filter(|variable| !variable.required())
            .map(|variable| variable.name.as_str())
            .collect();
        if !optional.is_empty() {
            let _ = write!(
                headline,
                " Left at their defaults: {}.",
                optional
                    .iter()
                    .map(|name| format!("`{name}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }

        Ok(report(ctx, draft, &headline).await)
    }
}

fn expose_required(draft: &Draft, label: &str, entry: &ModuleResp) -> Result<Vec<String>> {
    let mut exposed = Vec::new();
    for variable in entry.tf_variables.iter().filter(|v| v.required()) {
        // The platform's own arguments are wired in at publish time.
        if refuse_platform_name("name", &variable.name).is_err() {
            continue;
        }

        if draft.file_of(&format!("var.{}", variable.name)).is_none() {
            let declared = variable
                ._type
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| "string".to_string());
            let description =
                (!variable.description.is_empty()).then_some(variable.description.as_str());
            let file = draft.placement_for("variable");
            draft.edit_file(&file, |current| {
                compose::add_variable(current, &variable.name, &declared, description, None)
            })?;
        }

        let value = InputValue::Expression(format!("var.{}", variable.name));
        draft.edit_block(&format!("module.{label}"), |source| {
            compose::set_module_input(source, label, &variable.name, &value)
        })?;
        exposed.push(variable.name.clone());
    }
    Ok(exposed)
}

/// Modules and stacks alike: a stack is called exactly like a module.
async fn catalog(ctx: &ToolContext) -> Result<Vec<ModuleResp>> {
    let mut all = Vec::new();
    for path in ["/api/v1/modules", "/api/v1/stacks"] {
        if let Ok(value) = ctx.api.get_json(path).await {
            if let Ok(mut entries) = serde_json::from_value::<Vec<ModuleResp>>(value) {
                all.append(&mut entries);
            }
        }
    }
    if all.is_empty() {
        return Err(anyhow!("could not read the catalog"));
    }
    Ok(all)
}

enum Choice {
    One(String),
    Several(Vec<ModuleResp>),
    None,
}

/// Whether `id` reads through `phrase` in order with words in between ("Route 53 DNS record"
/// holds `route53record`). The length guards stop a short id matching any long sentence.
fn scattered_in(id: &str, phrase: &str) -> bool {
    if id.len() < 4 || phrase.len() > id.len() * 3 {
        return false;
    }
    let mut rest = phrase.chars();
    id.chars().all(|wanted| rest.any(|c| c == wanted))
}

/// Scored rather than filtered, so "s3 bucket" picks `s3bucket` over `s3bucketsimple`; only a
/// tie is ambiguous.
fn best_match(published: &[ModuleResp], wanted: &str) -> Choice {
    let phrase: String = wanted
        .to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    if phrase.is_empty() {
        return Choice::None;
    }

    let mut scored: BTreeMap<String, (u8, &ModuleResp)> = BTreeMap::new();
    for entry in published {
        let id: String = entry.module.to_lowercase();
        let name: String = entry
            .module_name
            .to_lowercase()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect();

        let score = if id == phrase || name == phrase {
            5
        } else if id.contains(&phrase) || name.contains(&phrase) {
            4
        } else if phrase.contains(&id) {
            3
        } else if scattered_in(&id, &phrase) || scattered_in(&name, &phrase) {
            2
        } else if entry.description.to_lowercase().contains(wanted.trim()) {
            1
        } else {
            0
        };
        if score == 0 {
            continue;
        }
        // One entry per module: the same module on two tracks is one candidate.
        scored
            .entry(entry.module.clone())
            .and_modify(|existing| {
                if score > existing.0 {
                    *existing = (score, entry);
                }
            })
            .or_insert((score, entry));
    }

    if scored.is_empty() {
        return Choice::None;
    }
    let best = scored.values().map(|(score, _)| *score).max().unwrap_or(0);
    let leaders: Vec<&ModuleResp> = scored
        .values()
        .filter(|(score, _)| *score == best)
        .map(|(_, entry)| *entry)
        .collect();

    match leaders.as_slice() {
        [only] => Choice::One(only.module.clone()),
        several => Choice::Several(several.iter().map(|entry| (*entry).clone()).collect()),
    }
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or("").trim()
}

pub struct SetModuleInput;

#[async_trait]
impl Tool for SetModuleInput {
    fn writes(&self) -> bool {
        true
    }

    fn def(&self) -> ToolDef {
        ToolDef {
            name: "set_module_input",
            description: "Set one argument on a module call in the module being built, or clear \
                it. Pass `expression` for anything that refers to something else in the module \
                (`var.name`, `module.other.id`, `each.value`, `\"${local.prefix}-assets\"`), and \
                `value` only for a plain literal. Use `clear: true` to remove the argument.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "module": { "type": "string", "description": "The module call's label, e.g. 'assets'." },
                    "input": { "type": "string", "description": "The argument name, exactly as the module publishes it." },
                    "expression": { "type": "string", "description": "Raw OpenTofu, e.g. `var.name` or `each.value.id`. Do not quote a reference." },
                    "value": { "description": "A plain literal: string, number, boolean, list or object." },
                    "clear": { "type": "boolean", "description": "Remove the argument instead of setting it." }
                },
                "required": ["module", "input"]
            }),
        }
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<String> {
        let draft = ctx.draft()?;
        let module = required(&args, "module")?;
        let input = required(&args, "input")?;
        refuse_platform_name("argument", input)?;

        if args.get("clear").and_then(Value::as_bool).unwrap_or(false) {
            draft.edit_block(&format!("module.{module}"), |source| {
                compose::remove_module_input(source, module, input)
            })?;
            return Ok(report(
                ctx,
                draft,
                &format!("Cleared `{input}` on `module \"{module}\"`."),
            )
            .await);
        }

        let value = input_value(&args)?;
        draft.edit_block(&format!("module.{module}"), |source| {
            compose::set_module_input(source, module, input, &value)
        })?;
        Ok(report(
            ctx,
            draft,
            &format!("Set `{input}` on `module \"{module}\"`."),
        )
        .await)
    }
}

pub struct ExposeModuleInput;

#[async_trait]
impl Tool for ExposeModuleInput {
    fn writes(&self) -> bool {
        true
    }

    fn def(&self) -> ToolDef {
        ToolDef {
            name: "expose_module_input",
            description: "Turn one argument of a module call into an input of the module being \
                built: declares the `variable` and wires the argument to it in one step. This is \
                how a reusable module takes a value that differs every time it is deployed — a \
                bucket name, a cluster name, a CIDR — so whoever deploys it supplies the value \
                instead of it being fixed in the module. The type, description and default are \
                taken from what the module publishes, so prefer this over declaring the variable \
                by hand.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "module": { "type": "string", "description": "The module call's label." },
                    "input": { "type": "string", "description": "The argument to expose, exactly as the module publishes it." },
                    "name": { "type": "string", "description": "Name for the new input. Defaults to the argument's own name." },
                    "description": { "type": "string", "description": "Overrides the published description." },
                    "default": { "description": "A default, making the input optional. Defaults to the module's own default, if it has one." }
                },
                "required": ["module", "input"]
            }),
        }
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<String> {
        let draft = ctx.draft()?;
        let module = required(&args, "module")?;
        let input = required(&args, "input")?;
        let name = opt_str(&args, "name").unwrap_or(input);
        refuse_platform_name("argument", input)?;
        refuse_platform_name("name", name)?;

        let published = published_variable(ctx, draft, module, input).await;
        let declared_type = published
            .as_ref()
            .and_then(|variable| variable._type.as_str().map(str::to_string))
            .unwrap_or_else(|| "string".to_string());
        let description = opt_str(&args, "description")
            .map(str::to_string)
            .or_else(|| {
                published
                    .as_ref()
                    .map(|variable| variable.description.clone())
                    .filter(|text| !text.is_empty())
            });
        let default = match args.get("default") {
            Some(explicit) => Some(explicit.clone()),
            // Keeps an optional argument optional for whoever deploys this module.
            None => published
                .as_ref()
                .and_then(|variable| variable.default.clone())
                .filter(|value| !value.is_null()),
        };

        // Two modules wanting the same value is normal, so a declared input is reused.
        let already = draft.file_of(&format!("var.{name}")).is_some();
        if !already {
            let file = draft.placement_for("variable");
            draft.edit_file(&file, |current| {
                compose::add_variable(
                    current,
                    name,
                    &declared_type,
                    description.as_deref(),
                    default.as_ref(),
                )
            })?;
        }

        let value = InputValue::Expression(format!("var.{name}"));
        draft.edit_block(&format!("module.{module}"), |source| {
            compose::set_module_input(source, module, input, &value)
        })?;

        let headline = match already {
            true => format!(
                "Wired `{input}` on `module \"{module}\"` to the existing input `var.{name}`."
            ),
            false => format!(
                "Declared `variable \"{name}\"` (`{declared_type}`) and wired `{input}` on \
                 `module \"{module}\"` to it. Whoever deploys this module supplies the value."
            ),
        };
        Ok(report(ctx, draft, &headline).await)
    }
}

/// `None` when the catalog cannot be reached or the call does not resolve.
async fn published_variable(
    ctx: &ToolContext,
    draft: &Draft,
    call_name: &str,
    input: &str,
) -> Option<env_defs::TfVariable> {
    let files = draft.parseable_files();
    let parsed = compose::parse_stack(&files, draft.config()).ok()?;
    let call = parsed
        .module_calls
        .iter()
        .find(|call| call.name == call_name)?;
    let source = call.infraweave_source()?;
    let constraint = call.version_constraint()?;
    let track = call.track();

    let catalog = fetch_catalog(ctx, &parsed).await.ok()?;
    let candidates: Vec<&ModuleResp> = catalog
        .iter()
        .filter(|entry| entry.module == source.module && entry.track == track)
        .collect();
    let versions: Vec<String> = candidates.iter().map(|e| e.version.clone()).collect();
    let selected = compose::version::select(constraint, &versions).ok()?;

    candidates
        .iter()
        .find(|entry| entry.version == selected)?
        .tf_variables
        .iter()
        .find(|variable| variable.name == input)
        .cloned()
}

pub struct SetModuleRepeat;

#[async_trait]
impl Tool for SetModuleRepeat {
    fn writes(&self) -> bool {
        true
    }

    fn def(&self) -> ToolDef {
        ToolDef {
            name: "set_module_repeat",
            description: "Make a module call repeat — one instance per element of a collection \
                (`for_each`) or a fixed number of copies (`count`) — or stop it repeating. Give \
                the collection as an expression; if it needs reshaping to work (a list has to be \
                wrapped in `toset(...)`, a flag turned into `? 1 : 0`) that is done for you. \
                Inside a repeated module, arguments can then use `each.key` and `each.value`.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "module": { "type": "string", "description": "The module call's label." },
                    "kind": { "type": "string", "enum": ["for_each", "count", "once"], "description": "`for_each` for one instance per element, `count` for a fixed number, `once` to stop repeating." },
                    "expression": { "type": "string", "description": "What to repeat over, as raw OpenTofu: `var.clusters`, `var.settings`, `3`. Not needed for `once`." }
                },
                "required": ["module", "kind"]
            }),
        }
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<String> {
        let draft = ctx.draft()?;
        let module = required(&args, "module")?;
        let kind = required(&args, "kind")?;

        if kind == "once" {
            draft.edit_block(&format!("module.{module}"), |source| {
                compose::set_module_repeat(source, module, None)
            })?;
            return Ok(report(
                ctx,
                draft,
                &format!("`module \"{module}\"` is no longer repeated."),
            )
            .await);
        }

        let repeat_kind = RepeatKind::parse(kind)
            .ok_or_else(|| anyhow!("`kind` must be `for_each`, `count` or `once`"))?;
        let expression = required(&args, "expression")?;

        // Applies the engine's fix when the expression would not work as written.
        let files = draft.parseable_files();
        let parsed = compose::parse_stack(&files, draft.config())
            .map_err(|error| anyhow!("the module does not parse: {error}"))?;
        let checked = compose::repeat::check_source(&parsed, repeat_kind, expression);

        let (kind_to_write, written, note) = match checked.fix {
            Some(fix) if !checked.ok() => {
                let note = format!(
                    " `{expression}` would not work as written ({}), so it was written as `{}`.",
                    checked
                        .diagnostics
                        .first()
                        .map(|d| d.message.clone())
                        .unwrap_or_default(),
                    fix.expression
                );
                (fix.kind, fix.expression, note)
            }
            _ => (repeat_kind, expression.to_string(), String::new()),
        };

        draft.edit_block(&format!("module.{module}"), |source| {
            compose::set_module_repeat(source, module, Some((kind_to_write.as_str(), &written)))
        })?;

        let mut headline = format!(
            "`module \"{module}\"` now repeats with `{} = {written}`.{note}",
            kind_to_write.as_str()
        );
        let bindings = compose::repeat::check_source(
            &compose::parse_stack(&draft.parseable_files(), draft.config())
                .map_err(|error| anyhow!("the module does not parse: {error}"))?,
            kind_to_write,
            &written,
        );
        if !bindings.bindings.is_empty() {
            let _ = write!(
                headline,
                "\n\nInside it you can now use: {}.",
                bindings
                    .bindings
                    .iter()
                    .map(|binding| format!("`{}` ({})", binding.expression, binding.type_name))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        if let Some(instances) = bindings.instances {
            let _ = write!(
                headline,
                " That makes {} instance(s): {}.",
                instances.len(),
                instances.join(", ")
            );
        }
        Ok(report(ctx, draft, &headline).await)
    }
}

pub struct DeclareVariable;

#[async_trait]
impl Tool for DeclareVariable {
    fn writes(&self) -> bool {
        true
    }

    fn def(&self) -> ToolDef {
        ToolDef {
            name: "declare_variable",
            description: "Add an input to the module being built. The type matters: it is what \
                decides whether a value can be looped over or passed to a module argument, so \
                declare `list(string)`, `map(object({ ... }))` and so on rather than leaving it \
                untyped. A variable with no default is required of whoever deploys the module.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "type": { "type": "string", "description": "An OpenTofu type expression: `string`, `number`, `bool`, `list(string)`, `map(string)`, `object({ name = string })`." },
                    "description": { "type": "string" },
                    "default": { "description": "Optional default, as a plain literal. Omit to make the input required." }
                },
                "required": ["name", "type"]
            }),
        }
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<String> {
        let draft = ctx.draft()?;
        let name = required(&args, "name")?;
        refuse_platform_name("name", name)?;
        let declared = required(&args, "type")?;
        let description = opt_str(&args, "description");
        let default = args.get("default").cloned();

        let file = draft.placement_for("variable");
        draft.edit_file(&file, |current| {
            compose::add_variable(current, name, declared, description, default.as_ref())
        })?;

        Ok(report(
            ctx,
            draft,
            &format!("Declared `variable \"{name}\"` (`{declared}`) in `{file}`."),
        )
        .await)
    }
}

pub struct DeclareOutput;

#[async_trait]
impl Tool for DeclareOutput {
    fn writes(&self) -> bool {
        true
    }

    fn def(&self) -> ToolDef {
        ToolDef {
            name: "declare_output",
            description: "Expose a value from the module being built as one of its outputs. The \
                value is an expression — usually a module output, e.g. `module.assets.bucket_arn`. \
                For a repeated module, name an instance or collect them all: \
                `{ for key, instance in module.assets : key => instance.bucket_arn }`.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "expression": { "type": "string", "description": "Raw OpenTofu for the value to expose." },
                    "description": { "type": "string" }
                },
                "required": ["name", "expression"]
            }),
        }
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<String> {
        let draft = ctx.draft()?;
        let name = required(&args, "name")?;
        let expression = required(&args, "expression")?;
        let description = opt_str(&args, "description");

        let file = draft.placement_for("output");
        let value = InputValue::Expression(expression.to_string());
        draft.edit_file(&file, |current| {
            compose::add_output(current, name, &value, description)
        })?;

        Ok(report(
            ctx,
            draft,
            &format!("Declared `output \"{name}\"` in `{file}`."),
        )
        .await)
    }
}

pub struct SetLocal;

#[async_trait]
impl Tool for SetLocal {
    fn writes(&self) -> bool {
        true
    }

    fn def(&self) -> ToolDef {
        ToolDef {
            name: "set_local",
            description: "Add or update a named value in `locals` — where a module shapes its \
                inputs before passing them on, e.g. a name prefix built from two variables. \
                Referenced as `local.<name>`.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "expression": { "type": "string", "description": "Raw OpenTofu, e.g. `\"${var.name}-${var.environment}\"`." },
                    "value": { "description": "A plain literal, if the value is a constant." }
                },
                "required": ["name"]
            }),
        }
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<String> {
        let draft = ctx.draft()?;
        let name = required(&args, "name")?;
        refuse_platform_name("name", name)?;
        let value = input_value(&args)?;

        let existing = draft.file_of(&format!("local.{name}"));
        match existing {
            Some(_) => {
                draft.edit_block(&format!("local.{name}"), |source| {
                    compose::set_local(source, name, &value)
                })?;
            }
            None => {
                let file = draft.placement_for("locals");
                draft.edit_file(&file, |current| compose::set_local(current, name, &value))?;
            }
        }

        Ok(report(ctx, draft, &format!("Set `local.{name}`.")).await)
    }
}

pub struct RemoveBlock;

#[async_trait]
impl Tool for RemoveBlock {
    fn writes(&self) -> bool {
        true
    }

    fn def(&self) -> ToolDef {
        ToolDef {
            name: "remove_block",
            description: "Remove a block from the module being built: a module call, an input, \
                an output or a local. References to it are left alone, so the diagnostics will \
                tell you what still points at it.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "kind": { "type": "string", "enum": ["module", "variable", "output", "local"] },
                    "name": { "type": "string", "description": "The block's label, without the prefix." }
                },
                "required": ["kind", "name"]
            }),
        }
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<String> {
        let draft = ctx.draft()?;
        let kind = required(&args, "kind")?;
        let name = required(&args, "name")?;

        let block_id = match kind {
            "module" => format!("module.{name}"),
            "variable" => format!("var.{name}"),
            "output" => format!("output.{name}"),
            "local" => format!("local.{name}"),
            other => {
                return Err(anyhow!(
                    "`kind` must be module, variable, output or local, not `{other}`"
                ))
            }
        };

        match kind {
            "module" => {
                draft.edit_block(&block_id, |source| compose::remove_module(source, name))?;
            }
            "local" => {
                draft.edit_block(&block_id, |source| compose::remove_local(source, name))?;
            }
            identifier => {
                draft.edit_block(&block_id, |source| {
                    compose::remove_block(source, identifier, name)
                })?;
            }
        }

        Ok(report(ctx, draft, &format!("Removed `{block_id}`.")).await)
    }
}

pub struct WriteModuleFile;

#[async_trait]
impl Tool for WriteModuleFile {
    fn writes(&self) -> bool {
        true
    }

    fn def(&self) -> ToolDef {
        ToolDef {
            name: "write_module_file",
            description: "Replace one file of the module being built with OpenTofu you write \
                yourself. Use this only for what the other tools cannot express — a `dynamic` \
                block, a `for` expression, a resource the module extends its own modules with. \
                The result has to parse, or the write is refused and nothing changes.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "file": { "type": "string", "description": "File name, e.g. 'main.tf'. Created if it does not exist." },
                    "contents": { "type": "string", "description": "The whole file, as OpenTofu." }
                },
                "required": ["file", "contents"]
            }),
        }
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<String> {
        let draft = ctx.draft()?;
        let file = required(&args, "file")?;
        let contents = required(&args, "contents")?;

        // Parsed before writing: a file that does not parse hides every other diagnostic.
        let mut candidate: Vec<DraftFile> = draft
            .files()
            .into_iter()
            .filter(|existing| existing.name != file)
            .collect();
        if compose::is_manifest(file) {
            return Err(anyhow!(
                "`{file}` is the manifest, not OpenTofu: use `write_module_manifest`, which writes \
                 module.yaml (or keeps a stack's stack.yaml) and validates it"
            ));
        }
        candidate.push(DraftFile::new(file, contents));
        let as_sources: Vec<compose::SourceFile> = candidate
            .iter()
            .filter(|f| f.name.ends_with(".tf") && !f.name.contains('/'))
            .map(|f| compose::SourceFile::new(f.name.clone(), f.contents.clone()))
            .collect();
        let parsed = match compose::parse_stack(&as_sources, draft.config()) {
            Ok(parsed) => parsed,
            Err(error) => {
                return Err(anyhow!(
                    "that OpenTofu does not parse, so nothing was written: {error}"
                ))
            }
        };

        // Writing the file by hand must not get around the platform-name check.
        for variable in &parsed.variables {
            refuse_platform_name("name", &variable.name)?;
        }
        for call in &parsed.module_calls {
            for assigned in &call.inputs {
                refuse_platform_name("argument", &assigned.name)?;
            }
        }

        draft.write(file, contents.to_string())?;
        Ok(report(ctx, draft, &format!("Wrote `{file}`.")).await)
    }
}

pub struct ConsolidateInputs;

#[async_trait]
impl Tool for ConsolidateInputs {
    fn writes(&self) -> bool {
        true
    }

    fn def(&self) -> ToolDef {
        ToolDef {
            name: "consolidate_inputs",
            description: "Collapse the module's name-like inputs into one. `cluster_name`, \
                `vpc_name` and `bucket_name` become a single `name` input, a `local.prefix` that \
                holds it, and `\"${local.prefix}-cluster\"` wherever each old input was read. \
                Call it whenever the module asks for more than one name: a module with two \
                inputs gets deployed, and a module with eight gets read, put off, and left \
                alone. Takes no arguments — it applies to whatever the module currently asks \
                for, and says so when there is nothing to collapse.",
            input_schema: json!({ "type": "object", "properties": {} }),
        }
    }

    async fn execute(&self, ctx: &ToolContext, _args: Value) -> Result<String> {
        let draft = ctx.draft()?;
        let files = draft.parseable_files();
        let parsed = compose::parse_stack(&files, draft.config())
            .map_err(|error| anyhow!("the module does not parse: {error}"))?;

        let Some(naming) = compose::naming(&parsed) else {
            return Ok(
                "Nothing to collapse: the module does not ask for two or more names it \
                       could derive from one. An input read by a local or handed back as an \
                       output is left alone, because a prefix would change what it means."
                    .to_string(),
            );
        };

        if !parsed
            .variables
            .iter()
            .any(|variable| variable.name == naming.variable)
        {
            let file = draft.placement_for("variable");
            let name = naming.variable.clone();
            draft.edit_file(&file, |current| {
                compose::add_variable(
                    current,
                    &name,
                    "string",
                    Some("Name to prefix everything this module creates with"),
                    None,
                )
            })?;
        }

        let locals_file = draft.placement_for("locals");
        let value = InputValue::Expression(naming.value.clone());
        let local = naming.local.clone();
        draft.edit_file(&locals_file, |current| {
            compose::set_local(current, &local, &value)
        })?;

        for replacement in &naming.replaces {
            for used in &replacement.uses {
                let module = used
                    .id
                    .strip_prefix("module.")
                    .unwrap_or(&used.id)
                    .to_string();
                let value = InputValue::Expression(replacement.expression.clone());
                let input = used.input.clone();
                draft.edit_block(&used.id, |source| {
                    compose::set_module_input(source, &module, &input, &value)
                })?;
            }
        }

        for replacement in &naming.replaces {
            let name = replacement.variable.clone();
            draft.edit_block(&format!("var.{name}"), |source| {
                compose::remove_block(source, "variable", &name)
            })?;
        }

        let removed = naming
            .replaces
            .iter()
            .map(|replacement| format!("`{}`", replacement.variable))
            .collect::<Vec<_>>()
            .join(", ");
        let headline = format!(
            "Collapsed {removed} into one input. `var.{}` feeds `local.{}`, and each module now \
             takes `{}` — so the module asks for one name and derives the rest.",
            naming.variable,
            naming.local,
            naming
                .replaces
                .first()
                .map(|replacement| replacement.expression.clone())
                .unwrap_or_default(),
        );

        Ok(report(ctx, draft, &headline).await)
    }
}

pub struct WriteModuleManifest;

#[async_trait]
impl Tool for WriteModuleManifest {
    fn writes(&self) -> bool {
        true
    }

    fn def(&self) -> ToolDef {
        ToolDef {
            name: "write_module_manifest",
            description: "Write the manifest that makes the module being built publishable: \
                module.yaml, whatever it calls — published modules, OCI packages, git or \
                registry modules — or, for a stack written as claims or converted from them, \
                the stack.yaml it already has. Give a \
                description of what it provides and a reference to where it is maintained; \
                optionally a version (its prerelease picks the track, e.g. '0.1.0-dev'), \
                examples (each a name, a description and variables: for a stack, written the way a deployment claim sets them — camelCase, with a module call's inputs under the call when the stack keeps its claims' interface; for a module, snake_case like its variables; e.g. \
                {\"subdomain\": \"blog\"}) and, for a module, providers; left out, they are those \
                of the published modules it calls. Values \
                already in the manifest are kept unless given. Checked with the rules publishing \
                uses.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Display name, e.g. 'StaticSite'. Defaults to the existing manifest's, then the directory name." },
                    "description": { "type": "string", "description": "What this provides, in a sentence or two. It is what the catalog shows." },
                    "reference": { "type": "string", "description": "Where this is maintained, e.g. its repository URL." },
                    "version": { "type": "string", "description": "Semver version, e.g. '0.1.0-dev'. Leave out to pass --version when publishing." },
                    "examples": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "name": { "type": "string" },
                                "description": { "type": "string" },
                                "variables": { "type": "object", "description": "For a stack, as a deployment claim sets them: camelCase, e.g. {\"subdomain\": \"blog\", \"site\": {\"forceDestroy\": true}}. For a module, snake_case. Every required input must be set." }
                            },
                            "required": ["name", "description", "variables"]
                        }
                    },
                    "providers": { "type": "array", "items": { "type": "string" }, "description": "Modules only: provider names, e.g. [\"aws-5\"]. Left out, those of the published modules it calls. A stack takes its providers from its modules." }
                }
            }),
        }
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<String> {
        use serde_yaml::{Mapping, Value as Yaml};

        let draft = ctx.draft()?;
        let parsed =
            compose::parse_stack(&draft.parseable_files(), draft.config()).map_err(|error| {
                anyhow!(
                    "the module does not parse, so what it publishes as cannot be decided yet: \
                     {error}"
                )
            })?;
        // A stack (claims, or converted from them) keeps its stack.yaml; anything else is a module.
        let kind = if draft.file(compose::STACK_MANIFEST).is_some() {
            compose::ManifestKind::Stack
        } else {
            compose::ManifestKind::Module
        };
        let other = match kind {
            compose::ManifestKind::Module => compose::STACK_MANIFEST,
            compose::ManifestKind::Stack => compose::MODULE_MANIFEST,
        };

        // Reads either manifest, so nothing is lost when the kind turns out to be the other one.
        let mut doc: Mapping = [kind.file(), other]
            .iter()
            .find_map(|name| draft.file(name))
            .and_then(|text| serde_yaml::from_str::<Yaml>(&text).ok())
            .and_then(|value| value.as_mapping().cloned())
            .unwrap_or_default();

        let key = |name: &str| Yaml::String(name.to_string());
        let section = |doc: &mut Mapping, name: &str| -> Mapping {
            doc.get(key(name))
                .and_then(Yaml::as_mapping)
                .cloned()
                .unwrap_or_default()
        };

        let mut spec = section(&mut doc, "spec");
        let existing_display = ["moduleName", "stackName"].iter().find_map(|field| {
            spec.get(key(field))
                .and_then(Yaml::as_str)
                .map(str::to_string)
        });
        let directory = draft
            .directory()
            .and_then(|dir| dir.file_name())
            .map(|name| name.to_string_lossy().to_string());
        let hint = opt_str(&args, "name")
            .map(str::to_string)
            .or(existing_display)
            .or(directory)
            .unwrap_or_default();
        let display = compose::manifest::display_name(kind, &hint);

        doc.insert(key("apiVersion"), key(compose::manifest::API_VERSION));
        doc.insert(key("kind"), key(kind.kind()));
        let mut metadata = section(&mut doc, "metadata");
        metadata.insert(key("name"), key(&display.to_lowercase()));
        doc.insert(key("metadata"), Yaml::Mapping(metadata));

        spec.remove(key("moduleName"));
        spec.remove(key("stackName"));
        spec.insert(key(kind.display_field()), key(&display));
        for field in ["description", "reference", "version"] {
            if let Some(value) = opt_str(&args, field) {
                spec.insert(key(field), key(value));
            }
        }
        for field in ["description", "reference"] {
            if !spec.contains_key(key(field)) {
                spec.insert(key(field), key(""));
            }
        }
        if let Some(examples) = args.get("examples") {
            spec.insert(
                key("examples"),
                serde_yaml::to_value(examples).context("examples are not representable in YAML")?,
            );
        }
        match kind {
            compose::ManifestKind::Module => {
                if let Some(providers) = args.get("providers").and_then(Value::as_array) {
                    let listed = providers
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|name| {
                            let mut entry = Mapping::new();
                            entry.insert(key("name"), key(name));
                            Yaml::Mapping(entry)
                        })
                        .collect();
                    spec.insert(key("providers"), Yaml::Sequence(listed));
                } else if spec
                    .get(key("providers"))
                    .and_then(Yaml::as_sequence)
                    .is_none_or(|listed| listed.is_empty())
                {
                    // A module configures the providers of the published modules it calls.
                    let catalog = fetch_catalog(ctx, &parsed).await.unwrap_or_default();
                    let mut names: Vec<String> = resolve(&parsed, &catalog)
                        .values()
                        .flat_map(|module| module.providers.clone())
                        .collect();
                    names.sort();
                    names.dedup();
                    let listed = names
                        .into_iter()
                        .map(|name| {
                            let mut entry = Mapping::new();
                            entry.insert(key("name"), key(&name));
                            Yaml::Mapping(entry)
                        })
                        .collect();
                    spec.insert(key("providers"), Yaml::Sequence(listed));
                }
            }
            // A stack takes its providers from the modules it calls.
            compose::ManifestKind::Stack => {
                spec.remove(key("providers"));
            }
        }
        doc.insert(key("spec"), Yaml::Mapping(spec));

        let text =
            serde_yaml::to_string(&Yaml::Mapping(doc)).context("could not render the manifest")?;
        draft.write(kind.file(), text)?;

        let mut headline = match kind {
            compose::ManifestKind::Stack => format!(
                "Wrote `{}`: this is a stack, and stays one (`infraweave stack publish`).",
                kind.file()
            ),
            compose::ManifestKind::Module => format!(
                "Wrote `{}`: this publishes as a module (`infraweave module publish`); every \
                 module it calls is resolved and recorded when it is published.",
                kind.file()
            ),
        };
        if draft.file(other).is_some() {
            draft.remove(other)?;
            let _ = write!(
                headline,
                " Removed `{other}`, which described it as the wrong kind — and which stack \
                 publishing would have read as a deployment claim."
            );
        }

        Ok(report(ctx, draft, &headline).await)
    }
}

pub struct OrganizeModule;

#[async_trait]
impl Tool for OrganizeModule {
    fn writes(&self) -> bool {
        true
    }

    fn def(&self) -> ToolDef {
        ToolDef {
            name: "organize_module_files",
            description: "Sort every block of the module being built into the conventional file \
                for its kind: inputs to variables.tf, outputs to outputs.tf, named values to \
                locals.tf, data sources to data.tf, and the modules and resources that do the \
                work to main.tf. Comments and formatting are preserved.",
            input_schema: json!({ "type": "object", "properties": {} }),
        }
    }

    async fn execute(&self, ctx: &ToolContext, _args: Value) -> Result<String> {
        let draft = ctx.draft()?;
        let organized = compose::organize(&draft.source_files())
            .map_err(|error| anyhow!("could not organize the files: {error}"))?;

        let before = draft.revision();
        draft.replace_all(
            organized
                .into_iter()
                .map(|file| DraftFile::new(file.name, file.contents))
                .collect(),
        )?;

        let headline = if draft.revision() == before {
            "Every block was already in its conventional file; nothing moved.".to_string()
        } else {
            let names: Vec<String> = draft.files().into_iter().map(|file| file.name).collect();
            format!("Sorted the module into: {}.", names.join(", "))
        };
        Ok(report(ctx, draft, &headline).await)
    }
}

pub struct ValidateModule;

#[async_trait]
impl Tool for ValidateModule {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "validate_module_draft",
            description: "Check the module being built against the catalog: unknown arguments, \
                required arguments left unset, outputs that do not exist, types that do not fit, \
                loops over things that cannot be looped over. Returns exactly what publishing \
                would refuse. Call this before telling the user the module is ready.",
            input_schema: json!({ "type": "object", "properties": {} }),
        }
    }

    async fn execute(&self, ctx: &ToolContext, _args: Value) -> Result<String> {
        let draft = ctx.draft()?;
        diagnose(ctx, draft).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ApiClient;
    use stack_compose::ComposeConfig;

    /// The API client points nowhere, so the tests also cover editing without the catalog.
    fn ctx(files: &[(&str, &str)]) -> ToolContext {
        let draft = Draft::new(
            files
                .iter()
                .map(|(name, contents)| DraftFile::new(*name, *contents))
                .collect(),
            ComposeConfig::with_registry_hosts(["registry.test"]),
        );
        ToolContext::new(ApiClient::new("http://127.0.0.1:1", "").expect("client"))
            .with_draft(draft)
    }

    fn draft_of(ctx: &ToolContext) -> &Draft {
        ctx.draft.as_ref().expect("a draft")
    }

    #[tokio::test]
    async fn declaring_an_input_writes_it_to_variables_tf() {
        let ctx = ctx(&[("main.tf", "")]);
        let out = DeclareVariable
            .execute(
                &ctx,
                json!({ "name": "clusters", "type": "list(string)", "description": "Clusters to create" }),
            )
            .await
            .expect("declares");

        assert!(out.contains("variables.tf"), "{out}");
        let written = draft_of(&ctx).file("variables.tf").expect("variables.tf");
        assert!(written.contains("variable \"clusters\""), "{written}");
        assert!(written.contains("list(string)"), "{written}");
    }

    #[tokio::test]
    async fn a_reference_is_written_as_an_expression_not_a_string() {
        let ctx = ctx(&[(
            "main.tf",
            "variable \"name\" { type = string }\n\nmodule \"assets\" {\n  source  = \"infraweave::dev/s3bucket\"\n  version = \"1.0.0\"\n}\n",
        )]);

        SetModuleInput
            .execute(
                &ctx,
                json!({ "module": "assets", "input": "bucket_name", "expression": "var.name" }),
            )
            .await
            .expect("sets");

        let written = draft_of(&ctx).file("main.tf").expect("main.tf");
        assert!(written.contains("bucket_name = var.name"), "{written}");
        assert!(!written.contains("\"var.name\""), "{written}");
    }

    #[tokio::test]
    async fn a_literal_stays_a_literal() {
        let ctx = ctx(&[(
            "main.tf",
            "module \"assets\" {\n  source  = \"infraweave::dev/s3bucket\"\n  version = \"1.0.0\"\n}\n",
        )]);

        SetModuleInput
            .execute(
                &ctx,
                json!({ "module": "assets", "input": "bucket_name", "value": "my-bucket" }),
            )
            .await
            .expect("sets");

        let written = draft_of(&ctx).file("main.tf").expect("main.tf");
        assert!(written.contains("bucket_name = \"my-bucket\""), "{written}");
    }

    #[tokio::test]
    async fn looping_over_a_list_applies_the_wrap_it_needs() {
        let ctx = ctx(&[(
            "main.tf",
            "variable \"clusters\" { type = list(string) }\n\nmodule \"assets\" {\n  source  = \"infraweave::dev/s3bucket\"\n  version = \"1.0.0\"\n}\n",
        )]);

        let out = SetModuleRepeat
            .execute(
                &ctx,
                json!({ "module": "assets", "kind": "for_each", "expression": "var.clusters" }),
            )
            .await
            .expect("repeats");

        let written = draft_of(&ctx).file("main.tf").expect("main.tf");
        assert!(
            written.contains("for_each = toset(var.clusters)"),
            "{written}"
        );
        assert!(out.contains("each.value"), "{out}");
    }

    #[tokio::test]
    async fn looping_over_something_with_no_elements_is_refused_with_a_reason() {
        let ctx = ctx(&[(
            "main.tf",
            "variable \"name\" { type = string }\n\nmodule \"assets\" {\n  source  = \"infraweave::dev/s3bucket\"\n  version = \"1.0.0\"\n}\n",
        )]);

        let out = SetModuleRepeat
            .execute(
                &ctx,
                json!({ "module": "assets", "kind": "for_each", "expression": "var.name" }),
            )
            .await
            .expect("reports");

        // No rewrite turns a string into a collection.
        assert!(out.contains("for-each-not-a-collection"), "{out}");
    }

    #[tokio::test]
    async fn hand_written_hcl_that_does_not_parse_changes_nothing() {
        let ctx = ctx(&[("main.tf", "locals {\n  a = 1\n}\n")]);
        let error = WriteModuleFile
            .execute(&ctx, json!({ "file": "main.tf", "contents": "module {{{" }))
            .await
            .expect_err("refuses");

        assert!(error.to_string().contains("does not parse"), "{error}");
        assert_eq!(
            draft_of(&ctx).file("main.tf").as_deref(),
            Some("locals {\n  a = 1\n}\n"),
            "the file is untouched"
        );
    }

    #[tokio::test]
    async fn organizing_sorts_the_module_and_says_so() {
        let ctx = ctx(&[(
            "main.tf",
            "variable \"name\" { type = string }\n\nlocals {\n  p = \"x\"\n}\n",
        )]);

        let out = OrganizeModule
            .execute(&ctx, json!({}))
            .await
            .expect("organizes");
        assert!(out.contains("variables.tf"), "{out}");
        assert!(draft_of(&ctx).file("variables.tf").is_some());
        assert!(draft_of(&ctx).file("locals.tf").is_some());
    }

    #[tokio::test]
    async fn reading_the_draft_shows_the_files_and_the_problems() {
        let ctx = ctx(&[("main.tf", "output \"a\" {\n  value = module.nope.id\n}\n")]);
        let out = ReadModule.execute(&ctx, json!({})).await.expect("reads");

        assert!(out.contains("main.tf"), "{out}");
        assert!(out.contains("unknown-module-reference"), "{out}");
    }

    #[tokio::test]
    async fn the_authoring_tools_decline_when_nothing_is_open() {
        let ctx = ToolContext::new(ApiClient::new("http://127.0.0.1:1", "").expect("client"));
        let error = DeclareVariable
            .execute(&ctx, json!({ "name": "a", "type": "string" }))
            .await
            .expect_err("declines");
        assert!(error.to_string().contains("no module open"), "{error}");
    }

    #[tokio::test]
    async fn exposing_an_input_declares_a_variable_and_wires_it() {
        let ctx = ctx(&[(
            "main.tf",
            "module \"assets\" {\n  source  = \"infraweave::dev/s3bucket\"\n  version = \"1.0.0\"\n}\n",
        )]);

        let out = ExposeModuleInput
            .execute(&ctx, json!({ "module": "assets", "input": "bucket_name" }))
            .await
            .expect("exposes");

        assert!(out.contains("supplies the value"), "{out}");
        let written = draft_of(&ctx).file("main.tf").expect("main.tf");
        assert!(
            written.contains("bucket_name = var.bucket_name"),
            "wired as a reference, not a string: {written}"
        );
        let declared = draft_of(&ctx).file("variables.tf").expect("variables.tf");
        assert!(declared.contains("variable \"bucket_name\""), "{declared}");
        // No catalog here, so the type falls back to a default.
        assert!(declared.contains("type"), "{declared}");
    }

    #[tokio::test]
    async fn an_input_can_be_named_and_reused_across_modules() {
        let ctx = ctx(&[(
            "main.tf",
            "module \"a\" {\n  source  = \"infraweave::dev/s3bucket\"\n  version = \"1.0.0\"\n}\n\nmodule \"b\" {\n  source  = \"infraweave::dev/s3bucket\"\n  version = \"1.0.0\"\n}\n",
        )]);

        ExposeModuleInput
            .execute(
                &ctx,
                json!({ "module": "a", "input": "bucket_name", "name": "name_prefix" }),
            )
            .await
            .expect("exposes");
        let second = ExposeModuleInput
            .execute(
                &ctx,
                json!({ "module": "b", "input": "bucket_name", "name": "name_prefix" }),
            )
            .await
            .expect("exposes");

        assert!(second.contains("existing input"), "{second}");
        let declared = draft_of(&ctx).file("variables.tf").expect("variables.tf");
        assert_eq!(
            declared.matches("variable \"name_prefix\"").count(),
            1,
            "declared once, wired twice: {declared}"
        );
        let written = draft_of(&ctx).file("main.tf").expect("main.tf");
        assert_eq!(written.matches("var.name_prefix").count(), 2, "{written}");
    }

    #[tokio::test]
    async fn a_platform_owned_name_is_refused_everywhere_it_could_be_written() {
        let ctx = ctx(&[(
            "main.tf",
            "module \"assets\" {\n  source  = \"infraweave::dev/s3bucket\"\n  version = \"1.0.0\"\n}\n",
        )]);

        let refusals = [
            DeclareVariable
                .execute(
                    &ctx,
                    json!({ "name": "INFRAWEAVE_DEPLOYMENT_ID", "type": "string" }),
                )
                .await
                .expect_err("declined"),
            SetModuleInput
                .execute(
                    &ctx,
                    json!({ "module": "assets", "input": "INFRAWEAVE_TRACK", "value": "dev" }),
                )
                .await
                .expect_err("declined"),
            ExposeModuleInput
                .execute(
                    &ctx,
                    json!({ "module": "assets", "input": "INFRAWEAVE_DRIFT" }),
                )
                .await
                .expect_err("declined"),
            SetLocal
                .execute(
                    &ctx,
                    json!({ "name": "infraweave_deployment_id", "value": "x" }),
                )
                .await
                .expect_err("declined, whatever the case"),
            WriteModuleFile
                .execute(
                    &ctx,
                    json!({
                        "file": "extra.tf",
                        "contents": "variable \"INFRAWEAVE_DEPLOYMENT_ID\" {\n  type = string\n}\n"
                    }),
                )
                .await
                .expect_err("the escape hatch is not a way around it"),
        ];

        for error in refusals {
            assert!(
                error.to_string().contains("InfraWeave owns every"),
                "{error}"
            );
        }

        assert_eq!(draft_of(&ctx).files().len(), 1);
        assert!(!draft_of(&ctx)
            .file("main.tf")
            .unwrap()
            .contains("INFRAWEAVE"));
    }

    fn entry(module: &str, name: &str, description: &str) -> ModuleResp {
        ModuleResp {
            module: module.to_string(),
            module_name: name.to_string(),
            description: description.to_string(),
            track: "stable".to_string(),
            version: "1.0.0".to_string(),
            ..Default::default()
        }
    }

    fn chosen(published: &[ModuleResp], wanted: &str) -> Option<String> {
        match best_match(published, wanted) {
            Choice::One(module) => Some(module),
            _ => None,
        }
    }

    #[test]
    fn a_phrase_with_a_word_in_the_middle_still_finds_the_module() {
        let published = [
            entry("route53record", "Route53Record", "A DNS record"),
            entry("s3bucket", "S3Bucket", "A bucket"),
            entry("eks", "Eks", "A cluster"),
        ];

        assert_eq!(
            chosen(&published, "Route 53 DNS record").as_deref(),
            Some("route53record")
        );
    }

    #[test]
    fn a_short_id_is_not_found_scattered_through_a_sentence() {
        assert!(!scattered_in("eks", "an elastic kubernetes service"));
        assert!(!scattered_in("s3", "a static site"));
        // The guard is about proportion: a long enough phrase rejects even a full id.
        assert!(scattered_in("route53record", "route 53 dns record"));
        assert!(!scattered_in(
            "route53record",
            "route 53 record for the dns zone of the production account"
        ));
    }

    #[test]
    fn an_exact_id_still_wins_over_a_scattered_one() {
        let published = [
            entry("s3bucket", "S3Bucket", "A bucket"),
            entry("s3bucketsimple", "S3BucketSimple", "A simpler bucket"),
        ];

        assert_eq!(chosen(&published, "s3 bucket").as_deref(), Some("s3bucket"));
    }

    #[tokio::test]
    async fn an_ordinary_name_that_merely_mentions_the_platform_is_fine() {
        let ctx = ctx(&[("main.tf", "")]);
        DeclareVariable
            .execute(
                &ctx,
                json!({ "name": "infraweave_project_label", "type": "string" }),
            )
            .await
            .expect_err("prefixed, so still refused");

        DeclareVariable
            .execute(&ctx, json!({ "name": "weave_count", "type": "number" }))
            .await
            .expect("not the platform prefix");
    }
}
