//! The manifest that makes a directory of OpenTofu an InfraWeave package.
//!
//! A directory is published as one of two things, and which one is not a matter
//! of taste:
//!
//! * a **module** (`module.yaml`, `kind: Module`) is plain OpenTofu with its own
//!   providers. Publishing it zips the directory as it is.
//! * a **stack** (`stack.yaml`, `kind: Stack`) calls published modules.
//!   Publishing it resolves those calls against the catalog and vendors their
//!   code, so the runner needs no network at `init`.
//!
//! So a directory with `module "site" { source = "…/module/s3bucket/aws" }` in
//! it is a stack, whatever it is called: published as a module, nothing would
//! resolve or vendor that call. [`required_kind`] answers the question from the
//! parse rather than asking.
//!
//! The rules here are the ones publishing enforces, and publishing calls them —
//! so the editor, the agent and `infraweave stack publish` cannot disagree
//! about whether a manifest is valid. The messages are kept word for word as
//! publishing has always printed them.

use std::collections::BTreeSet;

use heck::{ToLowerCamelCase, ToSnakeCase};
use serde::{Deserialize, Serialize};

use crate::{
    parse::ParsedStack,
    validate::{Diagnostic, Severity},
    SourceFile,
};

pub const MODULE_MANIFEST: &str = "module.yaml";
pub const STACK_MANIFEST: &str = "stack.yaml";
pub const API_VERSION: &str = "infraweave.io/v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ManifestKind {
    Module,
    Stack,
}

impl ManifestKind {
    pub fn file(self) -> &'static str {
        match self {
            ManifestKind::Module => MODULE_MANIFEST,
            ManifestKind::Stack => STACK_MANIFEST,
        }
    }

    pub fn kind(self) -> &'static str {
        match self {
            ManifestKind::Module => "Module",
            ManifestKind::Stack => "Stack",
        }
    }

    pub fn display_field(self) -> &'static str {
        match self {
            ManifestKind::Module => "moduleName",
            ManifestKind::Stack => "stackName",
        }
    }
}

pub fn is_manifest(name: &str) -> bool {
    name == MODULE_MANIFEST || name == STACK_MANIFEST
}

/// New OpenTofu is always a module, whatever it calls.
pub fn required_kind(parsed: &ParsedStack) -> ManifestKind {
    if parsed
        .module_calls
        .iter()
        .any(|call| call.infraweave_source().is_some())
    {
        ManifestKind::Stack
    } else {
        ManifestKind::Module
    }
}

// --- The rules publishing enforces --------------------------------------------

pub fn check_metadata_name(kind: ManifestKind, name: &str) -> Result<(), String> {
    let mut chars = name.chars();
    let valid = name.chars().count() >= 2
        && chars.next().is_some_and(|first| first.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    if valid {
        return Ok(());
    }
    Err(match kind {
        ManifestKind::Module => {
            format!("Module name {name} must only use lowercase characters and numbers.")
        }
        ManifestKind::Stack => {
            format!("The name {name} must only use lowercase characters and numbers.")
        }
    })
}

pub fn check_display_name(kind: ManifestKind, display: &str) -> Result<(), String> {
    let field = kind.display_field();
    if display.is_empty() {
        return Err(format!("The {field} must not be empty."));
    }
    if !display.chars().next().is_some_and(char::is_uppercase) {
        return Err(format!(
            "The {field} {display} must start with an uppercase character."
        ));
    }
    if !display.chars().all(char::is_alphanumeric) {
        return Err(format!(
            "The {field} {display} must only contain alphanumeric characters (no hyphens, \
             underscores, or special characters)."
        ));
    }
    Ok(())
}

pub fn check_name_consistency(kind: ManifestKind, name: &str, display: &str) -> Result<(), String> {
    if display.to_lowercase() == name {
        return Ok(());
    }
    Err(format!(
        "The name {name} must exactly match lowercase of the {} specified under spec {display}.",
        kind.display_field()
    ))
}

pub fn check_kind(kind: ManifestKind, found: &str) -> Result<(), String> {
    if found == kind.kind() {
        return Ok(());
    }
    Err(format!(
        "The kind field in {} must be '{}', but found '{found}'.",
        kind.file(),
        kind.kind()
    ))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExampleVariable {
    pub name: String,
    /// No usable default and not nullable: an example has to set it.
    pub required: bool,
}

/// Flat snake_case keys, as a module's variables are: `bucket_name: my-bucket`.
pub fn check_example_variables(
    variables: &[ExampleVariable],
    example: &serde_yaml::Value,
) -> Result<(), String> {
    let empty = serde_yaml::Mapping::new();
    let mapping = match example {
        serde_yaml::Value::Null => &empty,
        serde_yaml::Value::Mapping(mapping) => mapping,
        _ => {
            return Err("Example variables must be a mapping of variable name to value".to_string())
        }
    };

    for (key, value) in mapping {
        let Some(key) = key.as_str() else {
            return Err("Example variable names must be strings".to_string());
        };
        if key != key.to_snake_case() {
            return Err(format!(
                "Example variable {key} is not snake_case like the terraform variable"
            ));
        }
        let Some(variable) = variables.iter().find(|variable| variable.name == key) else {
            return Err(format!("Example variable {key} does not exist"));
        };
        if variable.required && value.is_null() {
            return Err(format!("Required variable {key} is null but mandatory"));
        }
    }

    for variable in variables.iter().filter(|variable| variable.required) {
        if !mapping.contains_key(serde_yaml::Value::String(variable.name.clone())) {
            return Err(format!("Required variable {} is missing", variable.name));
        }
    }
    Ok(())
}

/// Checked as the deployment claim it stands for: camelCase, with a call's inputs under the call
/// (`site: { bucketName: x }` sets `site__bucket_name`). Anything under one of `open_calls`, whose
/// inputs are not known yet, is accepted.
pub fn check_stack_example(
    variables: &[ExampleVariable],
    open_calls: &BTreeSet<String>,
    example: &serde_yaml::Value,
) -> Result<(), String> {
    let empty = serde_yaml::Mapping::new();
    let mapping = match example {
        serde_yaml::Value::Null => &empty,
        serde_yaml::Value::Mapping(mapping) => mapping,
        _ => {
            return Err("Example variables must be a mapping of variable name to value".to_string())
        }
    };

    for key in mapping.keys() {
        let Some(key) = key.as_str() else {
            return Err("Example variable names must be strings".to_string());
        };
        if key != key.to_lower_camel_case() {
            return Err(format!(
                "Example variable {key} is not camelCase like in a deployment claim"
            ));
        }
    }

    let known: BTreeSet<&str> = variables.iter().map(|v| v.name.as_str()).collect();
    let set = crate::interface::claim_variables(mapping, &|name| known.contains(name))?;
    for (name, value) in &set {
        let path = crate::interface::claim_path(name);
        match variables.iter().find(|variable| &variable.name == name) {
            Some(variable) if variable.required && value.is_null() => {
                return Err(format!("Required variable {path} is null but mandatory"));
            }
            Some(_) => {}
            None => {
                let open = name
                    .split_once("__")
                    .is_some_and(|(call, _)| open_calls.contains(call));
                if !open {
                    return Err(format!("Example variable {path} does not exist"));
                }
            }
        }
    }

    for variable in variables.iter().filter(|variable| variable.required) {
        if !set.contains_key(&variable.name) {
            return Err(format!(
                "Required variable {} is missing",
                crate::interface::claim_path(&variable.name)
            ));
        }
    }
    Ok(())
}

/// The sections of `stack.yaml` that only a stack written as claims reads.
pub const CLAIMS_ONLY_SECTIONS: [&str; 3] = ["locals", "stackVariableDefinitions", "dependencies"];

/// `(section, message)` for each non-empty claims-only section. Publishing an OpenTofu stack would
/// silently ignore them, so they are refused instead.
pub fn claims_only_sections(manifest: &str) -> Vec<(&'static str, String)> {
    let Ok(document) = serde_yaml::from_str::<serde_yaml::Value>(manifest) else {
        return Vec::new();
    };
    let Some(spec) = document.get("spec") else {
        return Vec::new();
    };
    CLAIMS_ONLY_SECTIONS
        .iter()
        .filter_map(|section| {
            let value = spec.get(*section)?;
            let empty = match value {
                serde_yaml::Value::Null => true,
                serde_yaml::Value::Sequence(items) => items.is_empty(),
                serde_yaml::Value::Mapping(entries) => entries.is_empty(),
                _ => false,
            };
            (!empty).then(|| (*section, claims_only_message(section, value)))
        })
        .collect()
}

fn claims_only_message(section: &str, value: &serde_yaml::Value) -> String {
    let lead = format!(
        "spec.{section} belongs in the OpenTofu, not in stack.yaml: only a stack written as \
         claims reads it, so here it would be ignored."
    );
    let written = match section {
        "locals" => {
            let names: Vec<String> = value
                .as_mapping()
                .into_iter()
                .flatten()
                .filter_map(|(name, _)| name.as_str())
                .map(|name| format!("{} = …", name.to_snake_case()))
                .collect();
            (!names.is_empty()).then(|| {
                format!(
                    "Declare it in the code instead: `locals {{ {} }}`. A local named like a \
                     provider's value still replaces that value.",
                    names.join(", ")
                )
            })
        }
        "stackVariableDefinitions" => {
            let names: Vec<String> = value
                .as_sequence()
                .into_iter()
                .flatten()
                .filter_map(|definition| definition.get("name")?.as_str())
                .map(|name| format!("`variable \"stack__{}\"`", name.to_snake_case()))
                .collect();
            (!names.is_empty()).then(|| {
                format!(
                    "Declare it in the code instead: {}. Named `stack__<name>`, it is what \
                     deployments that set `stack: {{ <name>: … }}` already set.",
                    names.join(", ")
                )
            })
        }
        _ => {
            let edits: Vec<String> = value
                .as_sequence()
                .into_iter()
                .flatten()
                .filter_map(|dependency| {
                    let for_claim = dependency.get("forClaim")?.as_str()?;
                    let waits_for: Vec<String> = dependency
                        .get("dependsOn")?
                        .as_sequence()?
                        .iter()
                        .filter_map(|name| name.as_str())
                        .map(|name| format!("module.{name}"))
                        .collect();
                    Some(format!(
                        "`depends_on = [{}]` on `module \"{for_claim}\"`",
                        waits_for.join(", ")
                    ))
                })
                .collect();
            (!edits.is_empty())
                .then(|| format!("Add it to the code instead: {}.", edits.join("; ")))
        }
    };
    match written {
        Some(instead) => format!("{lead} {instead}"),
        None => format!("{lead} Write it in the code instead."),
    }
}

// --- Validating a manifest in a working set ----------------------------------

#[derive(Deserialize, Default)]
struct Document {
    #[serde(rename = "apiVersion")]
    api_version: Option<String>,
    kind: Option<String>,
    metadata: Option<Metadata>,
    spec: Option<Spec>,
}

#[derive(Deserialize, Default)]
struct Metadata {
    name: Option<String>,
}

#[derive(Deserialize, Default)]
struct Spec {
    #[serde(rename = "moduleName")]
    module_name: Option<String>,
    #[serde(rename = "stackName")]
    stack_name: Option<String>,
    description: Option<String>,
    reference: Option<String>,
    examples: Option<Vec<Example>>,
    providers: Option<Vec<Provider>>,
}

#[derive(Deserialize)]
struct Example {
    name: Option<String>,
    description: Option<String>,
    variables: Option<serde_yaml::Value>,
}

#[derive(Deserialize)]
struct Provider {
    #[allow(dead_code)]
    name: String,
}

/// `parsed` is the `.tf` files' parse, when they parse; without it the manifest is still checked
/// on its own terms.
pub fn validate_manifest(files: &[SourceFile], parsed: Option<&ParsedStack>) -> Vec<Diagnostic> {
    validate_manifest_as(files, parsed, crate::claims::authoring_mode(files))
}

/// For a stack whose mode its files cannot show yet, such as one started as claims with no claim.
pub fn validate_manifest_as(
    files: &[SourceFile],
    parsed: Option<&ParsedStack>,
    mode: crate::claims::AuthoringMode,
) -> Vec<Diagnostic> {
    let module = files.iter().find(|file| file.name == MODULE_MANIFEST);
    let stack = files.iter().find(|file| file.name == STACK_MANIFEST);
    let needed = parsed.map(required_kind);
    let mut found = Vec::new();

    let (kind, file) = match (module, stack) {
        (None, None) => {
            let message = match needed {
                Some(kind) => format!(
                    "Not publishable yet: this is a {} and has no {}.",
                    kind.kind().to_lowercase(),
                    kind.file()
                ),
                None => "Not publishable yet: there is no module.yaml or stack.yaml.".to_string(),
            };
            found.push(Diagnostic::new(
                Severity::Warning,
                "manifest-missing",
                message,
            ));
            return found;
        }
        (Some(_), Some(stack)) => {
            let mut conflict = Diagnostic::new(
                Severity::Error,
                "manifest-conflict",
                "Both module.yaml and stack.yaml are here. Publishing a stack reads every other \
                 YAML file as a deployment claim, so module.yaml would be read as one and fail. \
                 Keep only the manifest for what this is.",
            );
            conflict.file = Some(MODULE_MANIFEST.to_string());
            found.push(conflict);
            (ManifestKind::Stack, stack)
        }
        (Some(module), None) => (ManifestKind::Module, module),
        (None, Some(stack)) => (ManifestKind::Stack, stack),
    };

    let at = |mut diagnostic: Diagnostic| {
        diagnostic.file = Some(file.name.clone());
        diagnostic
    };

    match (needed, kind) {
        (Some(ManifestKind::Stack), ManifestKind::Module) => found.push(at(Diagnostic::new(
            Severity::Error,
            "manifest-wrong-kind",
            "This calls published modules, so it publishes as a stack: as a module, nothing \
             would resolve or vendor those calls. Use stack.yaml, with kind: Stack and \
             spec.stackName.",
        ))),
        (Some(ManifestKind::Module), ManifestKind::Stack) => found.push(at(Diagnostic::new(
            Severity::Warning,
            "manifest-wrong-kind",
            "Nothing here calls a published module, so this is a module rather than a stack. \
             Use module.yaml, with kind: Module, spec.moduleName and its providers.",
        ))),
        _ => {}
    }

    let document: Document = match serde_yaml::from_str(&file.contents) {
        Ok(document) => document,
        Err(error) => {
            found.push(at(Diagnostic::new(
                Severity::Error,
                "manifest-unparseable",
                format!("{} is not valid YAML: {error}", file.name),
            )));
            return found;
        }
    };

    let mut rule = |result: Result<(), String>, code: &str| {
        if let Err(message) = result {
            found.push(at(Diagnostic::new(Severity::Error, code, message)));
        }
    };
    let required = |field: &str| {
        Err(format!(
            "{field} is required in {}; publishing refuses a manifest without it.",
            kind.file()
        ))
    };

    if document.api_version.is_none() {
        rule(required("apiVersion"), "manifest-field-missing");
    }
    match document.kind.as_deref() {
        Some(declared) => rule(check_kind(kind, declared), "manifest-kind"),
        None => rule(required("kind"), "manifest-field-missing"),
    }

    let name = document.metadata.as_ref().and_then(|m| m.name.clone());
    match &name {
        Some(name) => rule(check_metadata_name(kind, name), "manifest-name"),
        None => rule(required("metadata.name"), "manifest-field-missing"),
    }

    let spec = document.spec.unwrap_or_default();
    let display = match kind {
        ManifestKind::Module => spec.module_name.clone(),
        ManifestKind::Stack => spec.stack_name.clone(),
    };
    match &display {
        Some(display) => {
            rule(check_display_name(kind, display), "manifest-display-name");
            if let Some(name) = &name {
                rule(
                    check_name_consistency(kind, name, display),
                    "manifest-name-mismatch",
                );
            }
        }
        None => rule(
            required(&format!("spec.{}", kind.display_field())),
            "manifest-field-missing",
        ),
    }

    match spec.description.as_deref() {
        None => rule(required("spec.description"), "manifest-field-missing"),
        Some(description) if description.trim().is_empty() => {
            found.push(at(Diagnostic::new(
                Severity::Warning,
                "manifest-description-empty",
                "spec.description is empty, and it is what the catalog shows for this.",
            )));
        }
        Some(_) => {}
    }
    let mut rule = |result: Result<(), String>, code: &str| {
        if let Err(message) = result {
            found.push(at(Diagnostic::new(Severity::Error, code, message)));
        }
    };
    match spec.reference.as_deref() {
        None => rule(required("spec.reference"), "manifest-field-missing"),
        Some(reference) if reference.trim().is_empty() => {
            found.push(at(Diagnostic::new(
                Severity::Warning,
                "manifest-reference-empty",
                "spec.reference is empty: link to where this is maintained, so the catalog can.",
            )));
        }
        Some(_) => {}
    }

    if kind == ManifestKind::Module && spec.providers.as_ref().is_none_or(Vec::is_empty) {
        found.push(at(Diagnostic::new(
            Severity::Error,
            "manifest-providers-missing",
            "A module needs at least one provider under spec.providers, e.g. `- name: aws-5`; \
             publishing refuses a module without one.",
        )));
    }

    let claims_mode = mode == crate::claims::AuthoringMode::Claims;
    let interface = match crate::interface::declared_interface(&file.contents) {
        Ok(interface) => interface,
        Err(message) => {
            found.push(at(Diagnostic::new(
                Severity::Error,
                "manifest-interface",
                message,
            )));
            crate::interface::StackInterface::Declared
        }
    };
    let sets_interface = serde_yaml::from_str::<serde_yaml::Value>(&file.contents)
        .ok()
        .and_then(|document| {
            document
                .get("spec")
                .and_then(|spec| spec.get(crate::interface::INTERFACE_FIELD))
                .cloned()
        })
        .is_some_and(|value| !value.is_null());
    if sets_interface && kind == ManifestKind::Module {
        found.push(at(Diagnostic::new(
            Severity::Error,
            "manifest-interface",
            "spec.interface is for stacks: a module's interface is the variables and outputs it \
             declares.",
        )));
    }
    if sets_interface && claims_mode && interface == crate::interface::StackInterface::Declared {
        found.push(at(Diagnostic::new(
            Severity::Error,
            "manifest-interface",
            "A stack written as claims always has its modules' interface, so spec.interface can \
             only be \"modules\" here.",
        )));
    }

    if kind == ManifestKind::Stack && !claims_mode {
        for (section, message) in claims_only_sections(&file.contents) {
            let mut diagnostic = at(Diagnostic::new(
                Severity::Error,
                "manifest-claims-only",
                message,
            ));
            diagnostic.block = Some(format!("spec.{section}"));
            found.push(diagnostic);
        }
    }

    let variables: Option<Vec<ExampleVariable>> = parsed.map(example_variables);
    // Which inputs a call has is the catalog's to say; publishing checks them there.
    let open_calls: BTreeSet<String> = match (interface, parsed) {
        (crate::interface::StackInterface::Modules, Some(parsed)) => parsed
            .module_calls
            .iter()
            .filter(|call| call.infraweave_source().is_some())
            .map(|call| call.name.clone())
            .collect(),
        _ => BTreeSet::new(),
    };
    let claims = claims_mode.then(|| crate::claims::parse_claims(files).0);
    for (index, example) in spec.examples.unwrap_or_default().iter().enumerate() {
        let label = example
            .name
            .clone()
            .unwrap_or_else(|| format!("#{}", index + 1));
        let mut about = |severity, code: &str, message: String| {
            let mut diagnostic = at(Diagnostic::new(severity, code, message));
            diagnostic.block = Some(format!("example \"{label}\""));
            found.push(diagnostic);
        };
        if example.name.is_none() {
            about(
                Severity::Error,
                "manifest-field-missing",
                "Every example needs a name.".to_string(),
            );
        }
        if example.description.is_none() {
            about(
                Severity::Error,
                "manifest-field-missing",
                "Every example needs a description.".to_string(),
            );
        }
        match (&example.variables, &claims, &variables) {
            (None, _, _) => about(
                Severity::Error,
                "manifest-field-missing",
                "Every example needs variables, even if it is `{}`.".to_string(),
            ),
            (Some(values), Some(claims), _) => {
                if let Err(message) = crate::claims::check_claim_example(claims, values) {
                    about(Severity::Error, "manifest-example", message);
                }
            }
            (Some(values), None, Some(variables)) => {
                let checked = match kind {
                    ManifestKind::Stack => check_stack_example(variables, &open_calls, values),
                    ManifestKind::Module => check_example_variables(variables, values),
                };
                if let Err(message) = checked {
                    about(Severity::Error, "manifest-example", message);
                }
            }
            (Some(_), None, None) => {}
        }
    }

    found
}

/// Required as publishing means it: no default or a `null` one, and not `nullable = true`.
pub fn example_variables(parsed: &ParsedStack) -> Vec<ExampleVariable> {
    parsed
        .variables
        .iter()
        .map(|variable| {
            let no_default = variable
                .default
                .as_deref()
                .is_none_or(|default| default.trim() == "null");
            let nullable = variable
                .block
                .body()
                .attributes()
                .find(|attribute| attribute.key() == "nullable")
                .is_some_and(|attribute| matches!(attribute.expr(), hcl::Expression::Bool(true)));
            ExampleVariable {
                name: variable.name.clone(),
                required: no_default && !nullable,
            }
        })
        .collect()
}

/// A starting manifest for a directory that has none.
///
/// The kind comes from the parse — a stack when there is nothing to parse yet,
/// because that is what the builder makes. The names come from `name_hint`
/// (usually the directory), shaped to satisfy the rules above: `test-module`
/// becomes `testmodule` / `TestModule`. What only a person can write is left
/// empty, and the diagnostics say so; a manifest that validates by inventing a
/// description or a reference would be worse than one that asks.
pub fn scaffold_manifest(parsed: Option<&ParsedStack>, name_hint: &str) -> SourceFile {
    let kind = parsed.map_or(ManifestKind::Stack, required_kind);
    let display = display_name(kind, name_hint);
    let name = display.to_lowercase();

    let mut yaml = format!(
        "apiVersion: {API_VERSION}\n\
         kind: {}\n\
         metadata:\n  name: {name}\n\
         spec:\n  {}: {display}\n  description: \"\"\n  reference: \"\"\n",
        kind.kind(),
        kind.display_field(),
    );
    if kind == ManifestKind::Module {
        yaml.push_str("  providers: []\n");
    }
    SourceFile::new(kind.file(), yaml)
}

/// `test-module` → `TestModule`, and never something the rules refuse.
pub fn display_name(kind: ManifestKind, hint: &str) -> String {
    let mut display: String = hint
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(|word| {
            let mut chars = word.chars();
            let first = chars.next().map(|c| c.to_ascii_uppercase());
            first.into_iter().chain(chars).collect::<String>()
        })
        .collect();
    if !display
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_uppercase())
    {
        display.insert_str(0, kind.kind());
    }
    if display.len() < 2 {
        display = kind.kind().to_string();
    }
    display
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{parse::parse_stack, ComposeConfig};
    use pretty_assertions::assert_eq;

    const COMPOSITION: &str = r#"
variable "subdomain" { type = string }
variable "index_document" {
  type    = string
  default = "index.html"
}
module "site" {
  source  = "registry.example.com/module/s3bucket/aws"
  version = "0.0.56"
  bucket_name = var.subdomain
}
"#;

    const PLAIN: &str = r#"
variable "bucket_name" { type = string }
resource "aws_s3_bucket" "b" {
  bucket = var.bucket_name
}
"#;

    fn parsed(source: &str) -> ParsedStack {
        parse_stack(
            &[SourceFile::new("main.tf", source)],
            &ComposeConfig::default(),
        )
        .expect("parses")
    }

    fn codes(diagnostics: &[Diagnostic]) -> Vec<&str> {
        diagnostics.iter().map(|d| d.code.as_str()).collect()
    }

    fn stack_yaml(extra: &str) -> SourceFile {
        SourceFile::new(
            STACK_MANIFEST,
            format!(
                "apiVersion: infraweave.io/v1\nkind: Stack\nmetadata:\n  name: staticsite\n\
                 spec:\n  stackName: StaticSite\n  version: 0.1.0\n  description: A site\n  \
                 reference: https://example.com/site\n{extra}"
            ),
        )
    }

    #[test]
    fn calling_a_published_module_makes_it_a_stack() {
        assert_eq!(required_kind(&parsed(COMPOSITION)), ManifestKind::Stack);
        assert_eq!(required_kind(&parsed(PLAIN)), ManifestKind::Module);
    }

    #[test]
    fn the_messages_are_the_ones_publishing_has_always_printed() {
        assert_eq!(
            check_metadata_name(ManifestKind::Module, "Bad"),
            Err("Module name Bad must only use lowercase characters and numbers.".to_string())
        );
        assert_eq!(
            check_metadata_name(ManifestKind::Stack, "bad-name"),
            Err("The name bad-name must only use lowercase characters and numbers.".to_string())
        );
        assert_eq!(
            check_display_name(ManifestKind::Stack, "staticSite"),
            Err("The stackName staticSite must start with an uppercase character.".to_string())
        );
        assert_eq!(
            check_display_name(ManifestKind::Module, "S3_Bucket"),
            Err(
                "The moduleName S3_Bucket must only contain alphanumeric characters (no \
                 hyphens, underscores, or special characters)."
                    .to_string()
            )
        );
        assert_eq!(
            check_name_consistency(ManifestKind::Module, "s3bucket", "S3Buckets"),
            Err(
                "The name s3bucket must exactly match lowercase of the moduleName specified \
                 under spec S3Buckets."
                    .to_string()
            )
        );
        assert_eq!(
            check_kind(ManifestKind::Stack, "Module"),
            Err("The kind field in stack.yaml must be 'Stack', but found 'Module'.".to_string())
        );
    }

    #[test]
    fn an_empty_display_name_is_refused_rather_than_panicking() {
        assert!(check_display_name(ManifestKind::Stack, "").is_err());
    }

    #[test]
    fn a_valid_stack_manifest_has_nothing_to_say() {
        let files = [SourceFile::new("main.tf", COMPOSITION), stack_yaml("")];
        assert_eq!(
            codes(&validate_manifest(&files, Some(&parsed(COMPOSITION)))),
            Vec::<&str>::new()
        );
    }

    #[test]
    fn no_manifest_is_a_warning_that_names_the_one_needed() {
        let found = validate_manifest(&[], Some(&parsed(COMPOSITION)));
        assert_eq!(codes(&found), vec!["manifest-missing"]);
        assert_eq!(found[0].severity, Severity::Warning);
        assert!(
            found[0].message.contains("stack.yaml"),
            "{}",
            found[0].message
        );
    }

    #[test]
    fn a_composition_described_as_a_module_is_an_error() {
        let module = SourceFile::new(
            MODULE_MANIFEST,
            "apiVersion: infraweave.io/v1\nkind: Module\nmetadata:\n  name: staticsite\n\
             spec:\n  moduleName: StaticSite\n  version: 0.1.0\n  description: d\n  \
             reference: r\n  providers:\n    - name: aws-5\n",
        );
        let found = validate_manifest(&[module], Some(&parsed(COMPOSITION)));
        assert_eq!(codes(&found), vec!["manifest-wrong-kind"]);
        assert_eq!(found[0].severity, Severity::Error);
    }

    #[test]
    fn both_manifests_together_cannot_publish() {
        let module = SourceFile::new(MODULE_MANIFEST, "kind: Module\n");
        let found = validate_manifest(&[module, stack_yaml("")], Some(&parsed(COMPOSITION)));
        assert!(codes(&found).contains(&"manifest-conflict"), "{found:?}");
    }

    #[test]
    fn a_manifest_that_is_not_yaml_says_so() {
        let broken = SourceFile::new(STACK_MANIFEST, "kind: [unclosed\n");
        assert_eq!(
            codes(&validate_manifest(&[broken], Some(&parsed(COMPOSITION)))),
            vec!["manifest-unparseable"]
        );
    }

    #[test]
    fn every_name_rule_is_reported_against_the_file() {
        let bad = SourceFile::new(
            STACK_MANIFEST,
            "apiVersion: infraweave.io/v1\nkind: Stack\nmetadata:\n  name: Static-Site\n\
             spec:\n  stackName: staticSite\n  version: 0.1.0\n  description: d\n  reference: r\n",
        );
        let found = validate_manifest(&[bad], Some(&parsed(COMPOSITION)));
        assert_eq!(
            codes(&found),
            vec![
                "manifest-name",
                "manifest-display-name",
                "manifest-name-mismatch"
            ]
        );
        assert!(found
            .iter()
            .all(|d| d.file.as_deref() == Some(STACK_MANIFEST)));
    }

    #[test]
    fn a_module_without_providers_is_refused() {
        let module = SourceFile::new(
            MODULE_MANIFEST,
            "apiVersion: infraweave.io/v1\nkind: Module\nmetadata:\n  name: bucket\n\
             spec:\n  moduleName: Bucket\n  version: 0.1.0\n  description: d\n  reference: r\n",
        );
        assert_eq!(
            codes(&validate_manifest(&[module], Some(&parsed(PLAIN)))),
            vec!["manifest-providers-missing"]
        );
    }

    #[test]
    fn examples_are_checked_against_the_variables_that_exist() {
        let files = [stack_yaml(
            "  examples:\n    - name: blog\n      description: A blog\n      variables:\n        \
             index_document: home.html\n",
        )];
        let found = validate_manifest(&files, Some(&parsed(COMPOSITION)));
        assert_eq!(codes(&found), vec!["manifest-example"]);
        assert_eq!(found[0].block.as_deref(), Some("example \"blog\""));
        assert!(
            found[0].message.contains("camelCase"),
            "{}",
            found[0].message
        );
    }

    #[test]
    fn an_example_must_set_every_required_variable() {
        let files = [stack_yaml(
            "  examples:\n    - name: blog\n      description: A blog\n      variables:\n        \
             indexDocument: home.html\n",
        )];
        let found = validate_manifest(&files, Some(&parsed(COMPOSITION)));
        assert_eq!(found[0].message, "Required variable subdomain is missing");
    }

    #[test]
    fn an_example_is_written_the_way_a_claim_is() {
        let files = [stack_yaml(
            "  examples:\n    - name: blog\n      description: A blog\n      variables:\n        \
             subdomain: blog\n",
        )];
        assert_eq!(
            codes(&validate_manifest(&files, Some(&parsed(COMPOSITION)))),
            Vec::<&str>::new()
        );
    }

    #[test]
    fn a_module_calls_inputs_are_grouped_under_the_call() {
        let example = |interface: &str| {
            let files = [stack_yaml(&format!(
                "{interface}  examples:\n    - name: blog\n      description: A blog\n      \
                 variables:\n        subdomain: blog\n        site:\n          forceDestroy: true\n"
            ))];
            codes(&validate_manifest(&files, Some(&parsed(COMPOSITION))))
                .into_iter()
                .map(str::to_string)
                .collect::<Vec<_>>()
        };
        // Declared: the stack has no input `site__force_destroy`.
        assert_eq!(example(""), vec!["manifest-example"]);
        // With its modules' interface, the catalog checks the call's inputs at publish.
        assert_eq!(example("  interface: modules\n"), Vec::<String>::new());
    }

    #[test]
    fn what_only_claims_read_is_refused_in_an_opentofu_stack() {
        let files = [stack_yaml(
            "  locals:\n    kubernetesEndpoint: \"{{EKS::eks::kubernetesEndpoint}}\"\n  \
             stackVariableDefinitions:\n    - name: environment\n  \
             dependencies:\n    - forClaim: webapp\n      dependsOn: [nginxingress]\n",
        )];
        let found = validate_manifest(&files, Some(&parsed(COMPOSITION)));
        assert_eq!(codes(&found), vec!["manifest-claims-only"; 3]);
        assert_eq!(found[0].block.as_deref(), Some("spec.locals"));
        assert!(found[0]
            .message
            .starts_with("spec.locals belongs in the OpenTofu, not in stack.yaml"));
        assert!(
            found[0]
                .message
                .contains("`locals { kubernetes_endpoint = … }`"),
            "{}",
            found[0].message
        );
        assert!(
            found[1]
                .message
                .contains("`variable \"stack__environment\"`"),
            "{}",
            found[1].message
        );
        assert!(
            found[2]
                .message
                .contains("`depends_on = [module.nginxingress]` on `module \"webapp\"`"),
            "{}",
            found[2].message
        );
    }

    #[test]
    fn a_stack_written_as_claims_keeps_what_only_claims_read() {
        let files = [
            stack_yaml("  locals:\n    tags:\n      team: web\n"),
            SourceFile::new(
                "bucket.yaml",
                "apiVersion: infraweave.io/v1\nkind: S3Bucket\nmetadata:\n  name: bucket\n\
                 spec:\n  moduleVersion: 1.0.0\n  region: N/A\n",
            ),
        ];
        assert!(!codes(&validate_manifest(&files, None)).contains(&"manifest-claims-only"));
    }

    #[test]
    fn an_empty_claims_only_section_says_nothing() {
        let files = [stack_yaml("  locals: {}\n  dependencies: []\n")];
        assert!(
            !codes(&validate_manifest(&files, Some(&parsed(COMPOSITION))))
                .contains(&"manifest-claims-only")
        );
    }

    #[test]
    fn a_stack_started_as_claims_may_say_what_claims_read_before_its_first_claim() {
        let files = [stack_yaml(
            "  stackVariableDefinitions:\n    - name: environment\n",
        )];
        assert!(codes(&validate_manifest(&files, None)).contains(&"manifest-claims-only"));
        assert!(!codes(&validate_manifest_as(
            &files,
            None,
            crate::claims::AuthoringMode::Claims
        ))
        .contains(&"manifest-claims-only"));
    }

    #[test]
    fn the_interface_must_be_one_there_is() {
        let stack = [stack_yaml("  interface: everything\n")];
        assert_eq!(
            codes(&validate_manifest(&stack, Some(&parsed(COMPOSITION)))),
            vec!["manifest-interface"]
        );
        let module = SourceFile::new(
            MODULE_MANIFEST,
            "apiVersion: infraweave.io/v1\nkind: Module\nmetadata:\n  name: bucket\nspec:\n  \
             moduleName: Bucket\n  version: 0.1.0\n  description: d\n  reference: r\n  \
             providers:\n    - name: aws-5\n  interface: modules\n",
        );
        assert_eq!(
            codes(&validate_manifest(&[module], Some(&parsed(PLAIN)))),
            vec!["manifest-interface"]
        );
    }

    #[test]
    fn the_scaffold_is_the_right_kind_and_asks_only_for_what_a_person_must_write() {
        let parsed = parsed(COMPOSITION);
        let scaffold = scaffold_manifest(Some(&parsed), "test-module");
        assert_eq!(scaffold.name, STACK_MANIFEST);
        assert!(
            scaffold.contents.contains("name: testmodule"),
            "{}",
            scaffold.contents
        );
        assert!(
            scaffold.contents.contains("stackName: TestModule"),
            "{}",
            scaffold.contents
        );

        let found = validate_manifest(&[scaffold], Some(&parsed));
        assert!(
            found.iter().all(|d| d.severity == Severity::Warning),
            "a scaffold must not start out with errors: {found:?}"
        );
        // No spec.version: `publish --version` supplies it.
        assert_eq!(
            codes(&found),
            vec!["manifest-description-empty", "manifest-reference-empty"]
        );
    }

    #[test]
    fn a_hint_that_would_break_the_rules_is_shaped_into_one_that_does_not() {
        assert_eq!(
            display_name(ManifestKind::Stack, "3-tier_app"),
            "Stack3TierApp"
        );
        assert_eq!(display_name(ManifestKind::Module, ""), "Module");
        assert!(
            check_display_name(ManifestKind::Stack, &display_name(ManifestKind::Stack, "a"))
                .is_ok()
        );
    }
}
