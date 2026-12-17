//! Stacks written as YAML deployment claims. [`claims_to_tf`] and [`tf_to_claims`] round-trip them
//! through the OpenTofu the canvas edits, refusing what claims cannot hold; [`convert_to_opentofu`]
//! writes what publishing generates, so the stack keeps the interface it had as claims.

use std::collections::{BTreeMap, BTreeSet};

use hcl::expr::{Expression, ObjectKey, TemplateExpr, Traversal, TraversalOperator};
use hcl::template::{Element, Template};
use heck::{ToLowerCamelCase, ToSnakeCase};
use serde::{Deserialize, Serialize};
use serde_yaml::{Mapping, Value as Yaml};

use crate::{
    edit::{self, InputValue, NewModule},
    interface::INTERFACE_FIELD,
    manifest::{API_VERSION, MODULE_MANIFEST, STACK_MANIFEST},
    organize::organize,
    parse::ParsedStack,
    source::module_source,
    validate::{Diagnostic, Severity},
    version::{track_of_constraint, STABLE_TRACK},
    ComposeConfig, SourceFile,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AuthoringMode {
    OpenTofu,
    /// One YAML deployment claim per module instance.
    Claims,
}

/// The prefix publishing gives a stack-level variable.
const STACK_VARIABLE_PREFIX: &str = "stack__";

/// Publishing reads every YAML file but `stack.yaml` as a claim; `module.yaml` is left to the
/// manifest check.
pub fn is_claim_file(name: &str) -> bool {
    !name.contains('/')
        && (name.ends_with(".yaml") || name.ends_with(".yml"))
        && name != STACK_MANIFEST
        && name != MODULE_MANIFEST
}

/// As publishing decides it: any claim makes it a claims stack.
pub fn authoring_mode(files: &[SourceFile]) -> AuthoringMode {
    if files.iter().any(|file| is_claim_file(&file.name)) {
        AuthoringMode::Claims
    } else {
        AuthoringMode::OpenTofu
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Claim {
    pub file: String,
    /// The module it instantiates, by display name: `S3Bucket`.
    pub kind: String,
    /// `metadata.name`, which is also the module call's label.
    pub name: String,
    pub module_version: Option<String>,
    pub region: Option<String>,
    /// Whether `metadata.namespace` is set, which a stack does not allow.
    pub namespace: bool,
    /// `spec.variables`, in the order written.
    pub variables: Mapping,
    /// The whole document, so a rewrite keeps what the canvas does not model.
    document: Mapping,
}

/// A variable declared in `stack.yaml` under `stackVariableDefinitions`.
#[derive(Debug, Clone, PartialEq)]
pub struct StackVariable {
    pub name: String,
    pub variable_type: Option<String>,
    pub description: Option<String>,
    pub default: Option<Yaml>,
    pub nullable: Option<bool>,
    pub sensitive: Option<bool>,
    /// The definition as written, so an unchanged one is written back unchanged.
    definition: Mapping,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ClaimsStack {
    pub claims: Vec<Claim>,
    pub stack_variables: Vec<StackVariable>,
    /// `forClaim` → the claims it waits for.
    pub dependencies: Vec<(String, Vec<String>)>,
    pub locals: Mapping,
}

// --- Reading claims ------------------------------------------------------------

fn key(name: &str) -> Yaml {
    Yaml::String(name.to_string())
}

fn at<'a>(mapping: &'a Mapping, path: &[&str]) -> Option<&'a Yaml> {
    let (first, rest) = path.split_first()?;
    let value = mapping.get(key(first))?;
    if rest.is_empty() {
        Some(value)
    } else {
        at(value.as_mapping()?, rest)
    }
}

fn string_at(mapping: &Mapping, path: &[&str]) -> Option<String> {
    at(mapping, path).and_then(|value| match value {
        Yaml::String(text) => Some(text.clone()),
        Yaml::Number(number) => Some(number.to_string()),
        _ => None,
    })
}

fn error(code: &str, file: &str, message: impl Into<String>) -> Diagnostic {
    let mut diagnostic = Diagnostic::new(Severity::Error, code, message);
    diagnostic.file = Some(file.to_string());
    diagnostic
}

/// Reads the claims and `stack.yaml` out of a working set.
pub fn parse_claims(files: &[SourceFile]) -> (ClaimsStack, Vec<Diagnostic>) {
    let mut stack = ClaimsStack::default();
    let mut problems = Vec::new();

    let mut claim_files: Vec<&SourceFile> = files
        .iter()
        .filter(|file| is_claim_file(&file.name))
        .collect();
    claim_files.sort_by(|a, b| a.name.cmp(&b.name));

    for file in claim_files {
        let document = match serde_yaml::from_str::<Yaml>(&file.contents) {
            Ok(Yaml::Mapping(document)) => document,
            Ok(_) => {
                problems.push(error(
                    "claim-unparseable",
                    &file.name,
                    format!(
                        "{} is not a deployment claim: it is not a YAML mapping.",
                        file.name
                    ),
                ));
                continue;
            }
            Err(cause) => {
                problems.push(error(
                    "claim-unparseable",
                    &file.name,
                    format!("{} is not valid YAML: {cause}", file.name),
                ));
                continue;
            }
        };

        let (Some(kind), Some(name)) = (
            string_at(&document, &["kind"]),
            string_at(&document, &["metadata", "name"]),
        ) else {
            problems.push(error(
                "claim-field-missing",
                &file.name,
                format!(
                    "{} needs a kind and a metadata.name to be a deployment claim.",
                    file.name
                ),
            ));
            continue;
        };

        stack.claims.push(Claim {
            file: file.name.clone(),
            kind,
            name,
            module_version: string_at(&document, &["spec", "moduleVersion"]),
            region: string_at(&document, &["spec", "region"]),
            namespace: at(&document, &["metadata", "namespace"]).is_some_and(|v| !v.is_null()),
            variables: at(&document, &["spec", "variables"])
                .and_then(Yaml::as_mapping)
                .cloned()
                .unwrap_or_default(),
            document,
        });
    }

    if let Some(manifest) = files.iter().find(|file| file.name == STACK_MANIFEST) {
        if let Ok(Yaml::Mapping(document)) = serde_yaml::from_str::<Yaml>(&manifest.contents) {
            for definition in at(&document, &["spec", "stackVariableDefinitions"])
                .and_then(Yaml::as_sequence)
                .into_iter()
                .flatten()
            {
                let Some(definition) = definition.as_mapping() else {
                    continue;
                };
                let Some(name) = string_at(definition, &["name"]) else {
                    continue;
                };
                stack.stack_variables.push(StackVariable {
                    name,
                    variable_type: string_at(definition, &["type"]),
                    description: string_at(definition, &["description"]),
                    default: definition.get(key("default")).cloned(),
                    nullable: definition.get(key("nullable")).and_then(Yaml::as_bool),
                    sensitive: definition.get(key("sensitive")).and_then(Yaml::as_bool),
                    definition: definition.clone(),
                });
            }
            for dependency in at(&document, &["spec", "dependencies"])
                .and_then(Yaml::as_sequence)
                .into_iter()
                .flatten()
            {
                let Some(dependency) = dependency.as_mapping() else {
                    continue;
                };
                let Some(for_claim) = string_at(dependency, &["forClaim"]) else {
                    continue;
                };
                let depends_on = at(dependency, &["dependsOn"])
                    .and_then(Yaml::as_sequence)
                    .into_iter()
                    .flatten()
                    .filter_map(|name| name.as_str().map(str::to_string))
                    .collect();
                stack.dependencies.push((for_claim, depends_on));
            }
            stack.locals = at(&document, &["spec", "locals"])
                .and_then(Yaml::as_mapping)
                .cloned()
                .unwrap_or_default();
        }
    }

    (stack, problems)
}

// --- The rules publishing enforces on claims in a stack ------------------------

pub fn check_claim_name(name: &str) -> Result<(), String> {
    let mut chars = name.chars();
    let valid = name.chars().count() >= 2
        && chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    if valid {
        Ok(())
    } else {
        Err(format!(
            "Claim name {name} must only use lowercase characters and numbers."
        ))
    }
}

/// A `{{ Kind::claim::field }}` placeholder.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Placeholder {
    kind: String,
    claim: String,
    field: String,
}

impl Placeholder {
    fn is_stack_variable(&self) -> bool {
        self.kind == "Stack" && self.claim == "variables"
    }

    fn traversal(&self) -> String {
        if self.is_stack_variable() {
            format!("var.{STACK_VARIABLE_PREFIX}{}", self.field.to_snake_case())
        } else {
            format!(
                "module.{}.{}",
                self.claim.to_snake_case(),
                self.field.to_snake_case()
            )
        }
    }
}

enum Piece {
    Text(String),
    Placeholder(Placeholder),
}

/// A `{{ … }}` without three `::` parts stays text, as publishing leaves it.
fn pieces(text: &str) -> Vec<Piece> {
    let mut found = Vec::new();
    let mut rest = text;
    while let Some(open) = rest.find("{{") {
        let Some(close) = rest[open..].find("}}") else {
            break;
        };
        let inner = rest[open + 2..open + close].trim();
        let parts: Vec<&str> = inner.split("::").map(str::trim).collect();
        if let [kind, claim, field] = parts.as_slice() {
            if !rest[..open].is_empty() {
                found.push(Piece::Text(rest[..open].to_string()));
            }
            found.push(Piece::Placeholder(Placeholder {
                kind: kind.to_string(),
                claim: claim.to_string(),
                field: field.to_string(),
            }));
        } else {
            found.push(Piece::Text(rest[..open + close + 2].to_string()));
        }
        rest = &rest[open + close + 2..];
    }
    if !rest.is_empty() {
        found.push(Piece::Text(rest.to_string()));
    }
    found
}

fn placeholders_in(value: &Yaml, found: &mut Vec<Placeholder>) {
    match value {
        Yaml::String(text) => {
            found.extend(pieces(text).into_iter().filter_map(|piece| match piece {
                Piece::Placeholder(placeholder) => Some(placeholder),
                Piece::Text(_) => None,
            }))
        }
        Yaml::Sequence(items) => items.iter().for_each(|item| placeholders_in(item, found)),
        Yaml::Mapping(mapping) => mapping
            .values()
            .for_each(|item| placeholders_in(item, found)),
        _ => {}
    }
}

/// Writes placeholders one way, so differently spaced or cased spellings compare equal.
fn canonical(value: &Yaml) -> Yaml {
    match value {
        Yaml::String(text) => Yaml::String(
            pieces(text)
                .into_iter()
                .map(|piece| match piece {
                    Piece::Text(text) => text,
                    Piece::Placeholder(placeholder) => format!(
                        "{{{{ {}::{}::{} }}}}",
                        placeholder.kind,
                        placeholder.claim,
                        placeholder.field.to_snake_case()
                    ),
                })
                .collect(),
        ),
        Yaml::Sequence(items) => Yaml::Sequence(items.iter().map(canonical).collect()),
        Yaml::Mapping(mapping) => Yaml::Mapping(
            mapping
                .iter()
                .map(|(name, item)| (name.clone(), canonical(item)))
                .collect(),
        ),
        Yaml::Tagged(tagged) => canonical(&tagged.value),
        other => other.clone(),
    }
}

/// `previous` as written when `next` means the same, else `next`.
fn as_written(previous: Option<&Yaml>, next: Yaml) -> Yaml {
    match previous {
        Some(previous) if canonical(previous) == canonical(&next) => previous.clone(),
        _ => next,
    }
}

/// Checks a `stack.yaml` example as publishing does; whether a module has the variable needs the
/// catalog and is left to publishing.
pub fn check_claim_example(stack: &ClaimsStack, example: &Yaml) -> Result<(), String> {
    let Some(groups) = example.as_mapping() else {
        return Err(
            "Example variables must be a mapping of claim name to that claim's variables"
                .to_string(),
        );
    };
    for (group, values) in groups {
        let Some(group) = group.as_str() else {
            return Err("Example claim names must be strings".to_string());
        };
        let claim = stack.claims.iter().find(|claim| claim.name == group);
        if claim.is_none() && group != "stack" {
            return Err(format!(
                "Example variable under claim name {group} does not exist"
            ));
        }
        let Some(values) = values.as_mapping() else {
            return Err(format!(
                "Example variables under {group} must be a mapping of variable name to value"
            ));
        };
        for name in values.keys() {
            let Some(name) = name.as_str() else {
                return Err("Example variable names must be strings".to_string());
            };
            if name != name.to_lower_camel_case() {
                return Err(format!(
                    "Example variable {name} is not camelCase like in the deployment claims"
                ));
            }
            match claim {
                None => {
                    let defined = stack
                        .stack_variables
                        .iter()
                        .any(|variable| variable.name.to_snake_case() == name.to_snake_case());
                    if !defined {
                        return Err(format!(
                            "Example variable {name} does not exist under stack"
                        ));
                    }
                }
                Some(claim) => {
                    // A placeholder value is wired in, not exposed, so no example can set it.
                    let wired = claim.variables.iter().any(|(written, value)| {
                        written
                            .as_str()
                            .is_some_and(|written| written.to_snake_case() == name.to_snake_case())
                            && {
                                let mut found = Vec::new();
                                placeholders_in(value, &mut found);
                                !found.is_empty()
                            }
                    });
                    if wired {
                        return Err(format!(
                            "Example variable {name} does not exist under {group} (or maybe it \
                             is already set in claim?)"
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

/// What needs the catalog (outputs, variables, cycles) is checked on the OpenTofu form instead.
pub fn validate_claims(stack: &ClaimsStack) -> Vec<Diagnostic> {
    let mut found = Vec::new();
    let names: BTreeMap<&str, &Claim> = stack
        .claims
        .iter()
        .map(|claim| (claim.name.as_str(), claim))
        .collect();
    let stack_variables: BTreeSet<String> = stack
        .stack_variables
        .iter()
        .map(|variable| variable.name.to_snake_case())
        .collect();

    let mut seen = BTreeSet::new();
    for claim in &stack.claims {
        let file = &claim.file;
        if !seen.insert(claim.name.as_str()) {
            found.push(error(
                "claim-duplicate",
                file,
                format!(
                    "Claim name {} is used more than once in this stack.",
                    claim.name
                ),
            ));
        }
        if let Err(message) = check_claim_name(&claim.name) {
            found.push(error("claim-name", file, message));
        }
        match claim.region.as_deref() {
            Some(region) if region.eq_ignore_ascii_case("N/A") => {}
            Some(region) => found.push(error(
                "claim-region",
                file,
                format!(
                    "Claim {} has the region \"{region}\" but the value must be set to \"N/A\" \
                     when used inside stacks, since this value is overridden by the Stacks region \
                     parameter when deployed.",
                    claim.name
                ),
            )),
            None => found.push(error(
                "claim-field-missing",
                file,
                format!(
                    "Claim {} needs spec.region: \"N/A\" inside a stack.",
                    claim.name
                ),
            )),
        }
        if claim.module_version.is_none() {
            found.push(error(
                "claim-version-missing",
                file,
                format!("Claim {} needs a spec.moduleVersion.", claim.name),
            ));
        }
        if claim.namespace {
            found.push(error(
                "claim-namespace",
                file,
                format!(
                    "Claim {} sets metadata.namespace, which is ignored inside a stack and not \
                     allowed.",
                    claim.name
                ),
            ));
        }

        for (name, value) in &claim.variables {
            let Some(name) = name.as_str() else { continue };
            let camel = name.to_lower_camel_case();
            if name != camel {
                found.push(error(
                    "claim-variable-casing",
                    file,
                    format!(
                        "Variable name casing mismatch in claim '{}': Provided '{name}', expected \
                         '{camel}'",
                        claim.name
                    ),
                ));
            }
            let mut placeholders = Vec::new();
            placeholders_in(value, &mut placeholders);
            for placeholder in placeholders {
                if placeholder.is_stack_variable() {
                    if !stack_variables.contains(&placeholder.field.to_snake_case()) {
                        found.push(error(
                            "claim-unknown-stack-variable",
                            file,
                            format!(
                                "{name} on claim {} reads the stack variable {}, which \
                                 stack.yaml does not define under stackVariableDefinitions.",
                                claim.name, placeholder.field
                            ),
                        ));
                    }
                    continue;
                }
                match names.get(placeholder.claim.as_str()) {
                    None => found.push(error(
                        "claim-unknown-reference",
                        file,
                        format!(
                            "{name} on claim {} reads from claim {}, which is not in this stack.",
                            claim.name, placeholder.claim
                        ),
                    )),
                    Some(target) if target.kind != placeholder.kind => found.push(error(
                        "claim-reference-kind",
                        file,
                        format!(
                            "{name} on claim {} reads {}::{}, but claim {} is a {}.",
                            claim.name,
                            placeholder.kind,
                            placeholder.claim,
                            placeholder.claim,
                            target.kind
                        ),
                    )),
                    Some(_) if placeholder.claim == claim.name => found.push(error(
                        "claim-self-reference",
                        file,
                        format!("{name} on claim {} reads from itself.", claim.name),
                    )),
                    Some(_) => {}
                }
            }
        }
    }

    for (for_claim, depends_on) in &stack.dependencies {
        for name in std::iter::once(for_claim).chain(depends_on) {
            if !names.contains_key(name.as_str()) {
                found.push(error(
                    "claim-unknown-dependency",
                    STACK_MANIFEST,
                    format!("stack.yaml lists a dependency on claim {name}, which is not in this stack."),
                ));
            }
        }
    }

    found
}

// --- Claims to the canvas's OpenTofu -------------------------------------------

fn escape_template(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '$' | '%' if chars.peek() == Some(&'{') => {
                // `${` and `%{` would start an interpolation or a directive.
                out.push(c);
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}

fn yaml_to_hcl_with(value: &Yaml, reference: &dyn Fn(&Placeholder) -> String) -> String {
    match value {
        Yaml::Null => "null".to_string(),
        Yaml::Bool(flag) => flag.to_string(),
        Yaml::Number(number) => number.to_string(),
        Yaml::String(text) => {
            let parts = pieces(text);
            // A lone placeholder is a plain reference, as publishing writes it.
            if let [Piece::Placeholder(placeholder)] = parts.as_slice() {
                return reference(placeholder);
            }
            let mut out = String::from("\"");
            for part in parts {
                match part {
                    Piece::Text(text) => out.push_str(&escape_template(&text)),
                    Piece::Placeholder(placeholder) => {
                        out.push_str("${");
                        out.push_str(&reference(&placeholder));
                        out.push('}');
                    }
                }
            }
            out.push('"');
            out
        }
        Yaml::Sequence(items) => format!(
            "[{}]",
            items
                .iter()
                .map(|item| yaml_to_hcl_with(item, reference))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Yaml::Mapping(mapping) => {
            let entries: Vec<String> = mapping
                .iter()
                .map(|(name, item)| {
                    let name = match name {
                        Yaml::String(text) => text.clone(),
                        other => serde_yaml::to_string(other)
                            .unwrap_or_default()
                            .trim()
                            .to_string(),
                    };
                    format!(
                        "\"{}\" = {}",
                        escape_template(&name),
                        yaml_to_hcl_with(item, reference)
                    )
                })
                .collect();
            format!("{{ {} }}", entries.join(", "))
        }
        Yaml::Tagged(tagged) => yaml_to_hcl_with(&tagged.value, reference),
    }
}

fn yaml_to_input_with(value: &Yaml, reads: &dyn Fn(&Placeholder) -> String) -> InputValue {
    let mut placeholders = Vec::new();
    placeholders_in(value, &mut placeholders);
    if placeholders.is_empty() {
        if let Ok(json) = serde_json::to_value(value) {
            return InputValue::Literal(json);
        }
    }
    InputValue::Expression(yaml_to_hcl_with(value, reads))
}

/// A claim that cannot be written is reported and left off the canvas rather than drawn wrongly.
pub fn claims_to_tf(
    stack: &ClaimsStack,
    cfg: &ComposeConfig,
) -> (Vec<SourceFile>, Vec<Diagnostic>) {
    write_as_tf(stack, cfg, &|_| None, &Placeholder::traversal)
}

fn write_as_tf(
    stack: &ClaimsStack,
    cfg: &ComposeConfig,
    provider: &dyn Fn(&str) -> Option<String>,
    reads: &dyn Fn(&Placeholder) -> String,
) -> (Vec<SourceFile>, Vec<Diagnostic>) {
    let mut problems = Vec::new();
    let mut main = String::new();

    for claim in &stack.claims {
        let track = claim
            .module_version
            .as_deref()
            .map(track_of_constraint)
            .unwrap_or_else(|| STABLE_TRACK.to_string());
        let module = NewModule {
            name: claim.name.clone(),
            source: module_source(
                cfg,
                &track,
                &claim.kind.to_lowercase(),
                provider(&claim.name).as_deref(),
            ),
            version: claim.module_version.clone(),
            inputs: claim
                .variables
                .iter()
                .filter_map(|(name, value)| {
                    Some((
                        name.as_str()?.to_snake_case(),
                        yaml_to_input_with(value, reads),
                    ))
                })
                .collect(),
        };
        match edit::add_module(&main, &module) {
            Ok(next) => main = next,
            Err(cause) => problems.push(error(
                "claim-not-representable",
                &claim.file,
                format!("Claim {} cannot be shown: {cause}", claim.name),
            )),
        }
    }

    for (for_claim, depends_on) in &stack.dependencies {
        if depends_on.is_empty() {
            continue;
        }
        let list = depends_on
            .iter()
            .map(|name| format!("module.{name}"))
            .collect::<Vec<_>>()
            .join(", ");
        if let Ok(next) = edit::set_block_attribute(
            &main,
            "module",
            for_claim,
            "depends_on",
            &InputValue::Expression(format!("[{list}]")),
        ) {
            main = next;
        }
    }

    let mut files = vec![SourceFile::new("main.tf", main)];

    let mut variables = String::new();
    for variable in &stack.stack_variables {
        let default = variable
            .default
            .as_ref()
            .and_then(|value| serde_json::to_value(value).ok());
        if let Ok(next) = edit::add_variable(
            &variables,
            &format!("{STACK_VARIABLE_PREFIX}{}", variable.name.to_snake_case()),
            variable.variable_type.as_deref().unwrap_or("any"),
            variable.description.as_deref(),
            default.as_ref(),
        ) {
            variables = next;
            // Publishing the claims honours these, so the OpenTofu has to say them.
            let name = format!("{STACK_VARIABLE_PREFIX}{}", variable.name.to_snake_case());
            for (attribute, flag) in [
                ("nullable", variable.nullable),
                ("sensitive", variable.sensitive),
            ] {
                let Some(flag) = flag else { continue };
                if let Ok(next) = edit::set_block_attribute(
                    &variables,
                    "variable",
                    &name,
                    attribute,
                    &InputValue::Literal(serde_json::Value::Bool(flag)),
                ) {
                    variables = next;
                }
            }
        }
    }
    if !variables.is_empty() {
        files.push(SourceFile::new("variables.tf", variables));
    }

    let mut locals = String::new();
    for (name, value) in &stack.locals {
        let Some(name) = name.as_str() else { continue };
        if let Ok(next) = edit::set_local(
            &locals,
            &name.to_snake_case(),
            &yaml_to_input_with(value, reads),
        ) {
            locals = next;
        }
    }
    if !locals.is_empty() {
        files.push(SourceFile::new("locals.tf", locals));
    }

    (files, problems)
}

// --- What the builder shows ----------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct ClaimsView {
    /// The claims as OpenTofu for the canvas; never written anywhere, the claims are the source.
    pub files: Vec<SourceFile>,
    pub diagnostics: Vec<Diagnostic>,
    /// The real file each canvas block is in, by graph id: `module.bucket` → `bucket.yaml`.
    pub locations: BTreeMap<String, String>,
    /// Codes of findings on the OpenTofu form that say nothing about the claims.
    pub not_applicable: Vec<String>,
}

/// A claim without a `moduleVersion` is already reported in the claim's own terms.
const NOT_APPLICABLE: [&str; 1] = ["missing-version"];

pub fn claims_view(files: &[SourceFile], cfg: &ComposeConfig) -> ClaimsView {
    let (stack, mut diagnostics) = parse_claims(files);
    diagnostics.extend(validate_claims(&stack));
    let (tf, problems) = claims_to_tf(&stack, cfg);
    diagnostics.extend(problems);

    // Publishing includes OpenTofu beside the claims, which the canvas does not draw.
    for file in files
        .iter()
        .filter(|file| file.name.ends_with(".tf") && !file.name.contains('/'))
    {
        let mut beside = Diagnostic::new(
            Severity::Warning,
            "claims-beside-opentofu",
            format!(
                "{} is published beside the claims, but the canvas shows only the claims. Edit \
                 it as text, or convert this stack to OpenTofu to see everything in one place.",
                file.name
            ),
        );
        beside.file = Some(file.name.clone());
        diagnostics.push(beside);
    }

    let mut locations = BTreeMap::new();
    for claim in &stack.claims {
        locations.insert(format!("module.{}", claim.name), claim.file.clone());
    }
    for variable in &stack.stack_variables {
        locations.insert(
            format!(
                "var.{STACK_VARIABLE_PREFIX}{}",
                variable.name.to_snake_case()
            ),
            STACK_MANIFEST.to_string(),
        );
    }
    for name in stack.locals.keys().filter_map(Yaml::as_str) {
        locations.insert(
            format!("local.{}", name.to_snake_case()),
            STACK_MANIFEST.to_string(),
        );
    }

    ClaimsView {
        files: tf,
        diagnostics,
        locations,
        not_applicable: NOT_APPLICABLE.iter().map(|code| code.to_string()).collect(),
    }
}

// --- The canvas's OpenTofu back to claims --------------------------------------

fn refused(code: &str, message: impl Into<String>) -> Diagnostic {
    Diagnostic::new(Severity::Error, code, message)
}

fn traversal_to_placeholder(
    traversal: &Traversal,
    kinds: &BTreeMap<String, String>,
    stack_variables: &BTreeMap<String, String>,
) -> Option<String> {
    let Expression::Variable(root) = &traversal.expr else {
        return None;
    };
    let names: Vec<&str> = traversal
        .operators
        .iter()
        .map(|operator| match operator {
            TraversalOperator::GetAttr(name) => Some(name.as_str()),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;

    match (root.as_str(), names.as_slice()) {
        ("module", [claim, output]) => {
            let kind = kinds.get(*claim)?;
            Some(format!(
                "{{{{ {kind}::{claim}::{} }}}}",
                output.to_lower_camel_case()
            ))
        }
        ("var", [variable]) => {
            let name = variable.strip_prefix(STACK_VARIABLE_PREFIX)?;
            let written = stack_variables
                .get(name)
                .cloned()
                .unwrap_or_else(|| name.to_string());
            Some(format!("{{{{ Stack::variables::{written} }}}}"))
        }
        _ => None,
    }
}

fn expr_to_yaml(
    expr: &Expression,
    kinds: &BTreeMap<String, String>,
    stack_variables: &BTreeMap<String, String>,
) -> Option<Yaml> {
    match expr {
        Expression::Null => Some(Yaml::Null),
        Expression::Bool(flag) => Some(Yaml::Bool(*flag)),
        Expression::Number(number) => serde_yaml::to_value(serde_json::to_value(number).ok()?).ok(),
        Expression::String(text) => Some(Yaml::String(text.clone())),
        Expression::Array(items) => items
            .iter()
            .map(|item| expr_to_yaml(item, kinds, stack_variables))
            .collect::<Option<Vec<_>>>()
            .map(Yaml::Sequence),
        Expression::Object(object) => {
            let mut mapping = Mapping::new();
            for (name, value) in object {
                let name = match name {
                    ObjectKey::Identifier(identifier) => identifier.as_str().to_string(),
                    ObjectKey::Expression(Expression::String(text)) => text.clone(),
                    _ => return None,
                };
                mapping.insert(key(&name), expr_to_yaml(value, kinds, stack_variables)?);
            }
            Some(Yaml::Mapping(mapping))
        }
        Expression::Parenthesis(inner) => expr_to_yaml(inner, kinds, stack_variables),
        Expression::Traversal(traversal) => {
            traversal_to_placeholder(traversal, kinds, stack_variables).map(Yaml::String)
        }
        Expression::TemplateExpr(template) => {
            template_to_string(template, kinds, stack_variables).map(Yaml::String)
        }
        _ => None,
    }
}

fn template_to_string(
    template: &TemplateExpr,
    kinds: &BTreeMap<String, String>,
    stack_variables: &BTreeMap<String, String>,
) -> Option<String> {
    let template = Template::from_expr(template).ok()?;
    let mut out = String::new();
    for element in template.elements() {
        match element {
            Element::Literal(text) => out.push_str(text),
            Element::Interpolation(interpolation) => match &interpolation.expr {
                Expression::Traversal(traversal) => out.push_str(&traversal_to_placeholder(
                    traversal,
                    kinds,
                    stack_variables,
                )?),
                _ => return None,
            },
            Element::Directive(_) => return None,
        }
    }
    Some(out)
}

/// `Some(None)` when the attribute is absent, `None` when claims cannot hold its value.
fn attribute_yaml(
    block: &hcl::Block,
    name: &str,
    kinds: &BTreeMap<String, String>,
    stack_variables: &BTreeMap<String, String>,
) -> Option<Option<Yaml>> {
    match block
        .body()
        .attributes()
        .find(|attribute| attribute.key() == name)
    {
        None => Some(None),
        Some(attribute) => expr_to_yaml(attribute.expr(), kinds, stack_variables).map(Some),
    }
}

/// `kinds` maps catalog ids to published names (`s3bucket` → `S3Bucket`) for modules added on the
/// canvas. A claim whose meaning did not change keeps its file byte for byte; anything claims
/// cannot hold is refused, all at once, and nothing is written.
pub fn tf_to_claims(
    parsed: &ParsedStack,
    files: &[SourceFile],
    kinds: &BTreeMap<String, String>,
) -> Result<Vec<SourceFile>, Vec<Diagnostic>> {
    let (previous, _) = parse_claims(files);
    let mut problems = Vec::new();

    for other in &parsed.other {
        problems.push(refused(
            "claims-inexpressible",
            format!(
                "A {} block cannot be written as a claim: claims only call published modules. \
                 Convert this stack to OpenTofu to add one.",
                other.identifier
            ),
        ));
    }
    if !parsed.outputs.is_empty() {
        problems.push(refused(
            "claims-inexpressible",
            "Outputs cannot be declared in a YAML stack: every module output is already handed \
             back as <claim>__<output>. Convert this stack to OpenTofu to name your own.",
        ));
    }

    let previous_by_name: BTreeMap<&str, &Claim> = previous
        .claims
        .iter()
        .map(|claim| (claim.name.as_str(), claim))
        .collect();
    let mut call_kinds: BTreeMap<String, String> = BTreeMap::new();
    for call in &parsed.module_calls {
        let module = call.infraweave_source().map(|source| source.module.clone());
        let kind = previous_by_name
            .get(call.name.as_str())
            .filter(|claim| {
                module
                    .as_deref()
                    .is_none_or(|module| claim.kind.to_lowercase() == module)
            })
            .map(|claim| claim.kind.clone())
            .or_else(|| {
                module
                    .as_ref()
                    .and_then(|module| kinds.get(module).cloned())
            });
        if let Some(kind) = kind {
            call_kinds.insert(call.name.clone(), kind);
        }
    }
    let stack_variable_names: BTreeMap<String, String> = previous
        .stack_variables
        .iter()
        .map(|variable| (variable.name.to_snake_case(), variable.name.clone()))
        .collect();

    // A claim that vanished while one of its kind appeared was renamed, and keeps its file.
    let current_names: BTreeSet<&str> = parsed
        .module_calls
        .iter()
        .map(|call| call.name.as_str())
        .collect();
    let mut vanished: Vec<&Claim> = previous
        .claims
        .iter()
        .filter(|claim| !current_names.contains(claim.name.as_str()))
        .collect();

    let mut claims_out: Vec<SourceFile> = Vec::new();
    for call in &parsed.module_calls {
        let label = &call.name;
        let Some(source) = call.infraweave_source() else {
            problems.push(refused(
                "claims-inexpressible",
                format!(
                    "Module {label} does not call a published InfraWeave module, and a claim can \
                     only instantiate one."
                ),
            ));
            continue;
        };
        if call.meta.repeat_kind().is_some() {
            problems.push(refused(
                "claims-inexpressible",
                format!(
                    "Module {label} repeats with {}, which a claim cannot do. Convert this stack \
                     to OpenTofu to repeat it.",
                    call.meta.repeat_kind().unwrap_or("for_each")
                ),
            ));
            continue;
        }
        if let Err(message) = check_claim_name(label) {
            problems.push(refused("claim-name", message));
            continue;
        }
        let Some(kind) = call_kinds.get(label).cloned() else {
            problems.push(refused(
                "claims-kind-unknown",
                format!(
                    "Module {label} calls {}, whose published name is not known yet — wait for \
                     the catalog to load.",
                    source.module
                ),
            ));
            continue;
        };
        let Some(version) = call.version_constraint().map(str::to_string) else {
            problems.push(refused(
                "claim-version-missing",
                format!("Module {label} needs a version to be written as a claim."),
            ));
            continue;
        };

        let previous_claim = previous_by_name.get(label.as_str()).copied().or_else(|| {
            let position = vanished
                .iter()
                .position(|claim| claim.kind.to_lowercase() == source.module)?;
            Some(vanished.remove(position))
        });

        let previous_keys: BTreeMap<String, String> = previous_claim
            .map(|claim| {
                claim
                    .variables
                    .keys()
                    .filter_map(Yaml::as_str)
                    .map(|name| (name.to_snake_case(), name.to_string()))
                    .collect()
            })
            .unwrap_or_default();

        let mut variables = Mapping::new();
        let mut inexpressible = false;
        for input in &call.inputs {
            match expr_to_yaml(&input.expr, &call_kinds, &stack_variable_names) {
                Some(value) => {
                    let written = previous_keys
                        .get(&input.name)
                        .cloned()
                        .unwrap_or_else(|| input.name.to_lower_camel_case());
                    let before =
                        previous_claim.and_then(|claim| claim.variables.get(key(&written)));
                    variables.insert(key(&written), as_written(before, value));
                }
                None => {
                    inexpressible = true;
                    problems.push(refused(
                        "claims-inexpressible",
                        format!(
                            "{} on module {label} uses an expression a claim cannot hold: only \
                             values, {{{{ Kind::claim::output }}}} and \
                             {{{{ Stack::variables::name }}}}. Convert this stack to OpenTofu to \
                             use it.",
                            input.name
                        ),
                    ));
                }
            }
        }
        if inexpressible {
            continue;
        }

        let mut document = previous_claim
            .map(|claim| claim.document.clone())
            .unwrap_or_else(|| {
                let mut fresh = Mapping::new();
                fresh.insert(key("apiVersion"), key(API_VERSION));
                fresh
            });
        document.insert(key("kind"), key(&kind));
        let mut metadata = document
            .get(key("metadata"))
            .and_then(Yaml::as_mapping)
            .cloned()
            .unwrap_or_default();
        metadata.insert(key("name"), key(label));
        document.insert(key("metadata"), Yaml::Mapping(metadata));
        let mut spec = document
            .get(key("spec"))
            .and_then(Yaml::as_mapping)
            .cloned()
            .unwrap_or_default();
        spec.insert(key("moduleVersion"), key(&version));
        // Only a new claim gets a region; an existing one missing it is reported, not fixed.
        if previous_claim.is_none() && !spec.contains_key(key("region")) {
            spec.insert(key("region"), key("N/A"));
        }
        if !variables.is_empty() || spec.contains_key(key("variables")) {
            spec.insert(key("variables"), Yaml::Mapping(variables));
        }
        document.insert(key("spec"), Yaml::Mapping(spec));

        let file_name = previous_claim
            .map(|claim| claim.file.clone())
            .unwrap_or_else(|| format!("{label}.yaml"));
        let unchanged = previous_claim.is_some_and(|claim| claim.document == document);
        let contents = match (unchanged, files.iter().find(|file| file.name == file_name)) {
            (true, Some(file)) => file.contents.clone(),
            _ => serde_yaml::to_string(&Yaml::Mapping(document)).unwrap_or_default(),
        };
        claims_out.push(SourceFile::new(file_name, contents));
    }

    // `stack.yaml`: stack variables, dependencies and locals.
    let mut stack_variables = Vec::new();
    for variable in &parsed.variables {
        let Some(name) = variable.name.strip_prefix(STACK_VARIABLE_PREFIX) else {
            problems.push(refused(
                "claims-inexpressible",
                format!(
                    "The input {} cannot be written to a YAML stack: its inputs are its stack \
                     variables, named stack__<name>, and every module input a claim leaves unset.",
                    variable.name
                ),
            ));
            continue;
        };
        let before = previous
            .stack_variables
            .iter()
            .find(|candidate| candidate.name.to_snake_case() == name);
        let written = before.map_or_else(|| name.to_string(), |before| before.name.clone());
        // Change only what differs in meaning: `type: any` and no type say the same thing.
        let mut definition = before
            .map(|before| before.definition.clone())
            .unwrap_or_default();
        definition.insert(key("name"), key(&written));
        let declared = variable
            .variable_type
            .as_deref()
            .map(str::trim)
            .filter(|declared| *declared != "any");
        let had = before
            .and_then(|before| before.variable_type.as_deref())
            .map(str::trim)
            .filter(|had| *had != "any");
        if declared != had {
            match declared {
                Some(declared) => {
                    definition.insert(key("type"), key(declared));
                }
                None => {
                    definition.remove(key("type"));
                }
            }
        }
        if variable.description != before.and_then(|before| before.description.clone()) {
            match &variable.description {
                Some(description) => {
                    definition.insert(key("description"), key(description));
                }
                None => {
                    definition.remove(key("description"));
                }
            }
        }
        match attribute_yaml(
            &variable.block,
            "default",
            &call_kinds,
            &stack_variable_names,
        ) {
            Some(value) => {
                let had = before.and_then(|before| before.default.as_ref());
                if serde_json::to_value(&value).ok() != serde_json::to_value(had).ok() {
                    match value {
                        Some(value) => {
                            definition.insert(key("default"), value);
                        }
                        None => {
                            definition.remove(key("default"));
                        }
                    }
                }
            }
            None => problems.push(refused(
                "claims-inexpressible",
                format!("The default of {} is not a plain value.", variable.name),
            )),
        }
        stack_variables.push(Yaml::Mapping(definition));
    }

    let dependencies: Vec<Yaml> = parsed
        .module_calls
        .iter()
        .filter(|call| !call.meta.depends_on.is_empty())
        .map(|call| {
            let mut dependency = Mapping::new();
            dependency.insert(key("forClaim"), key(&call.name));
            dependency.insert(
                key("dependsOn"),
                Yaml::Sequence(
                    call.meta
                        .depends_on
                        .iter()
                        .map(|name| key(name.strip_prefix("module.").unwrap_or(name)))
                        .collect(),
                ),
            );
            Yaml::Mapping(dependency)
        })
        .collect();

    let previous_locals: BTreeMap<String, String> = previous
        .locals
        .keys()
        .filter_map(Yaml::as_str)
        .map(|name| (name.to_snake_case(), name.to_string()))
        .collect();
    let mut locals = Mapping::new();
    for local in &parsed.locals {
        match expr_to_yaml(&local.expr, &call_kinds, &stack_variable_names) {
            Some(value) => {
                let written = previous_locals
                    .get(&local.name)
                    .cloned()
                    .unwrap_or_else(|| local.name.to_lower_camel_case());
                let before = previous.locals.get(key(&written));
                locals.insert(key(&written), as_written(before, value));
            }
            None => problems.push(refused(
                "claims-inexpressible",
                format!(
                    "The local {} is not something stack.yaml can hold.",
                    local.name
                ),
            )),
        }
    }

    let has_manifest = files.iter().any(|file| file.name == STACK_MANIFEST);
    if !has_manifest
        && (!stack_variables.is_empty() || !dependencies.is_empty() || !locals.is_empty())
    {
        problems.push(refused(
            "claims-manifest-missing",
            "Stack variables, dependencies and locals are kept in stack.yaml, and there is none \
             yet. Create it first.",
        ));
    }

    if !problems.is_empty() {
        return Err(problems);
    }

    // An unparseable claim file was not on the canvas, so no edit can have meant to remove it.
    let read: BTreeSet<&str> = previous
        .claims
        .iter()
        .map(|claim| claim.file.as_str())
        .collect();
    let mut out: Vec<SourceFile> = Vec::new();
    for file in files {
        if read.contains(file.name.as_str()) {
            // Kept in place so an edited claim does not move; dropped when it was removed.
            if let Some(position) = claims_out.iter().position(|claim| claim.name == file.name) {
                out.push(claims_out.remove(position));
            }
            continue;
        }
        if file.name == STACK_MANIFEST {
            out.push(SourceFile::new(
                STACK_MANIFEST,
                rewrite_stack_manifest(
                    &file.contents,
                    stack_variables.clone(),
                    dependencies.clone(),
                    locals.clone(),
                ),
            ));
            continue;
        }
        out.push(SourceFile::new(file.name.clone(), file.contents.clone()));
    }
    out.extend(claims_out);
    Ok(out)
}

fn rewrite_stack_manifest(
    contents: &str,
    stack_variables: Vec<Yaml>,
    dependencies: Vec<Yaml>,
    locals: Mapping,
) -> String {
    let Ok(Yaml::Mapping(mut document)) = serde_yaml::from_str::<Yaml>(contents) else {
        return contents.to_string();
    };
    let original = document.clone();
    let mut spec = document
        .get(key("spec"))
        .and_then(Yaml::as_mapping)
        .cloned()
        .unwrap_or_default();
    let mut set = |name: &str, value: Option<Yaml>| match value {
        Some(value) => {
            spec.insert(key(name), value);
        }
        // An empty section says nothing either way, so it is left as written.
        None => {
            let says_something = spec.get(key(name)).is_some_and(|value| match value {
                Yaml::Sequence(items) => !items.is_empty(),
                Yaml::Mapping(entries) => !entries.is_empty(),
                Yaml::Null => false,
                _ => true,
            });
            if says_something {
                spec.remove(key(name));
            }
        }
    };
    set(
        "stackVariableDefinitions",
        (!stack_variables.is_empty()).then(|| Yaml::Sequence(stack_variables)),
    );
    set(
        "dependencies",
        (!dependencies.is_empty()).then(|| Yaml::Sequence(dependencies)),
    );
    set(
        "locals",
        (!locals.is_empty()).then(|| Yaml::Mapping(locals)),
    );
    document.insert(key("spec"), Yaml::Mapping(spec));

    // Rewriting a file whose meaning did not change would only lose its comments.
    if yaml_equal(&original, &document) {
        contents.to_string()
    } else {
        serde_yaml::to_string(&Yaml::Mapping(document)).unwrap_or_else(|_| contents.to_string())
    }
}

fn yaml_equal(a: &Mapping, b: &Mapping) -> bool {
    serde_json::to_value(a).ok() == serde_json::to_value(b).ok()
}

// --- Converting a claims stack to OpenTofu -------------------------------------

/// Optional catalog facts about a claim's module: they give a source its target system and let a
/// placeholder that names another claim's input read that input, as publishing wires it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ClaimModule {
    pub inputs: Vec<String>,
    pub outputs: Vec<String>,
    /// The provider it drives, e.g. `aws-5`.
    pub provider: Option<String>,
}

/// `stack.yaml` gains `interface: modules`, so module inputs and outputs stay exposed as
/// `<claim>__<input>` and `<claim>__<output>` and existing deployment claims keep working.
pub fn convert_to_opentofu(
    files: &[SourceFile],
    cfg: &ComposeConfig,
    modules: &BTreeMap<String, ClaimModule>,
) -> Result<Vec<SourceFile>, Vec<Diagnostic>> {
    let (stack, mut problems) = parse_claims(files);
    problems.extend(validate_claims(&stack));
    if !files.iter().any(|file| file.name == STACK_MANIFEST) {
        problems.push(Diagnostic::new(
            Severity::Error,
            "claims-manifest-missing",
            "Create stack.yaml first: it is where the converted stack keeps the interface its \
             claims give it.",
        ));
    }
    if !problems.is_empty() {
        return Err(problems);
    }

    // Publishing lets a placeholder name another claim's input and wires that input's variable in.
    let reads = |placeholder: &Placeholder| -> String {
        let field = placeholder.field.to_snake_case();
        let names_an_input = !placeholder.is_stack_variable()
            && modules.get(&placeholder.claim).is_some_and(|module| {
                !module.outputs.contains(&field) && module.inputs.contains(&field)
            });
        if names_an_input {
            format!("var.{}__{field}", placeholder.claim.to_snake_case())
        } else {
            placeholder.traversal()
        }
    };
    let provider = |claim: &str| {
        modules
            .get(claim)
            .and_then(|module| module.provider.clone())
    };

    // Publishing skips generating a claim whose module is already written by hand beside it.
    let handwritten: BTreeSet<String> = crate::parse::parse_stack(&root_tf(files), cfg)
        .map(|parsed| {
            parsed
                .module_calls
                .into_iter()
                .map(|call| call.name)
                .collect()
        })
        .unwrap_or_default();
    let mut generated = stack.clone();
    generated
        .claims
        .retain(|claim| !handwritten.contains(&claim.name));
    let (tf, written) = write_as_tf(&generated, cfg, &provider, &reads);
    if !written.is_empty() {
        return Err(written);
    }

    let mut out: Vec<SourceFile> = files
        .iter()
        .filter(|file| !is_claim_file(&file.name))
        .map(|file| {
            let contents = if file.name == STACK_MANIFEST {
                manifest_for_opentofu(&file.contents)
            } else {
                file.contents.clone()
            };
            SourceFile::new(file.name.clone(), contents)
        })
        .collect();
    for file in tf {
        if file.contents.is_empty() {
            continue;
        }
        match out.iter_mut().find(|existing| existing.name == file.name) {
            Some(existing) => existing.contents.push_str(&format!("\n{}", file.contents)),
            None => out.push(file),
        }
    }

    let converted = organize(&out).map_err(|cause| {
        vec![Diagnostic::new(
            Severity::Error,
            "claims-convert",
            format!("The converted stack could not be organised: {cause}"),
        )]
    })?;

    // OpenTofu beside claims gets leniency an OpenTofu stack does not (e.g. a provider configured
    // in the stack), so refuse a conversion that would not publish.
    let blocking: Vec<Diagnostic> = match crate::parse::parse_stack(&root_tf(&converted), cfg) {
        Err(cause) => vec![Diagnostic::new(
            Severity::Error,
            "claims-convert",
            format!("The converted OpenTofu does not parse: {cause}"),
        )],
        Ok(parsed) => {
            let calls: BTreeSet<&str> = parsed
                .module_calls
                .iter()
                .map(|call| call.name.as_str())
                .collect();
            crate::validate::validate(&parsed)
                .into_iter()
                .filter(|diagnostic| diagnostic.severity == Severity::Error)
                // `var.<call>__<input>` is generated at publish from the module's interface.
                .filter(|diagnostic| {
                    diagnostic.code != "unknown-variable-reference"
                        || !reads_call_input(&diagnostic.message, &calls)
                })
                .collect()
        }
    };
    if !blocking.is_empty() {
        let mut refusal = vec![Diagnostic::new(
            Severity::Error,
            "claims-convert-blocked",
            "Nothing was changed: converted, this stack would not publish. Fix these in the \
             OpenTofu beside the claims first.",
        )];
        refusal.extend(blocking);
        return Err(refusal);
    }
    Ok(converted)
}

fn root_tf(files: &[SourceFile]) -> Vec<SourceFile> {
    files
        .iter()
        .filter(|file| file.name.ends_with(".tf") && !file.name.contains('/'))
        .map(|file| SourceFile::new(file.name.clone(), file.contents.clone()))
        .collect()
}

/// Whether an unknown-variable message is about `var.<call>__<input>` for one of `calls`.
fn reads_call_input(message: &str, calls: &BTreeSet<&str>) -> bool {
    message
        .split_once("`var.")
        .and_then(|(_, rest)| rest.split_once('`'))
        .and_then(|(name, _)| name.split_once("__"))
        .is_some_and(|(call, _)| calls.contains(call))
}

/// Examples stay as they are: a stack's examples are claim-shaped however it is written.
fn manifest_for_opentofu(contents: &str) -> String {
    let Ok(Yaml::Mapping(mut document)) = serde_yaml::from_str::<Yaml>(contents) else {
        return contents.to_string();
    };
    let mut spec = document
        .get(key("spec"))
        .and_then(Yaml::as_mapping)
        .cloned()
        .unwrap_or_default();
    for section in ["stackVariableDefinitions", "dependencies", "locals"] {
        spec.remove(key(section));
    }
    spec.insert(key(INTERFACE_FIELD), key("modules"));
    document.insert(key("spec"), Yaml::Mapping(spec));
    serde_yaml::to_string(&Yaml::Mapping(document))
        .unwrap_or_else(|_| contents.to_string())
        .replacen(
            "\n  interface: modules\n",
            "\n  # Every module input stays settable per deployment as <claim>__<input>, and\n  \
             # every module output is still returned as <claim>__<output>, as when this\n  \
             # stack was written as claims.\n  interface: modules\n",
            1,
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse::parse_stack;
    use pretty_assertions::assert_eq;

    fn cfg() -> ComposeConfig {
        ComposeConfig::with_registry_hosts(["registry.test"])
    }

    /// `integration-tests/stacks/bucket-with-policy-reference` plus a stack variable.
    fn fixture() -> Vec<SourceFile> {
        vec![
            SourceFile::new(
                "stack.yaml",
                "apiVersion: infraweave.io/v1\nkind: Stack\nmetadata:\n  name: bucketwithpolicy\n\
                 spec:\n  stackName: BucketWithPolicy\n  description: d\n  reference: r\n\
                 \n  stackVariableDefinitions:\n    - name: environment\n      description: Env\n",
            ),
            SourceFile::new(
                "bucket1.yaml",
                "apiVersion: infraweave.io/v1\nkind: S3Bucket\nmetadata:\n  name: s3bucket\n\
                 spec:\n  moduleVersion: 0.1.2-dev+test.10\n  region: N/A\n  variables:\n    \
                 bucketName: \"{{ Stack::variables::environment }}-bucket\"\n",
            ),
            SourceFile::new(
                "iamrole.yaml",
                "apiVersion: infraweave.io/v1\nkind: IAMRole\nmetadata:\n  name: iamrole\n\
                 spec:\n  moduleVersion: 0.1.0-dev+test.1\n  region: N/A\n  variables:\n    \
                 roleName: test-iam-role\n    bucketArn: \"{{ S3Bucket::s3bucket::bucketArn }}\"\n    \
                 inlinePolicy: |\n      {\"Resource\": \"{{ S3Bucket::s3bucket::bucketArn }}/*\"}\n",
            ),
        ]
    }

    fn canvas(files: &[SourceFile]) -> ParsedStack {
        let (stack, problems) = parse_claims(files);
        assert_eq!(problems, vec![], "the fixture parses");
        let (tf, problems) = claims_to_tf(&stack, &cfg());
        assert_eq!(problems, vec![], "every claim is representable");
        parse_stack(&tf, &cfg()).expect("the canvas form is valid OpenTofu")
    }

    fn kinds() -> BTreeMap<String, String> {
        BTreeMap::from([
            ("s3bucket".to_string(), "S3Bucket".to_string()),
            ("iamrole".to_string(), "IAMRole".to_string()),
        ])
    }

    fn tf_text(parsed_files: &[SourceFile]) -> String {
        parsed_files
            .iter()
            .map(|file| file.contents.clone())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn a_working_set_with_any_claim_is_a_claims_stack() {
        assert_eq!(authoring_mode(&fixture()), AuthoringMode::Claims);
        assert_eq!(
            authoring_mode(&[
                SourceFile::new("main.tf", ""),
                SourceFile::new("stack.yaml", ""),
                SourceFile::new("module.yaml", ""),
            ]),
            AuthoringMode::OpenTofu
        );
    }

    #[test]
    fn claims_become_modules_and_placeholders_become_references() {
        let (stack, _) = parse_claims(&fixture());
        let (tf, _) = claims_to_tf(&stack, &cfg());
        let text = tf_text(&tf);

        assert!(text.contains("module \"s3bucket\""), "{text}");
        assert!(
            text.contains("registry.test/module/s3bucket/infraweave"),
            "{text}"
        );
        assert!(
            text.contains("bucket_arn = module.s3bucket.bucket_arn"),
            "{text}"
        );
        assert!(
            text.contains("\"${var.stack__environment}-bucket\""),
            "{text}"
        );
        assert!(text.contains("${module.s3bucket.bucket_arn}/*"), "{text}");
        assert!(text.contains("variable \"stack__environment\""), "{text}");
    }

    #[test]
    fn the_canvas_sees_the_wiring_between_claims() {
        let parsed = canvas(&fixture());
        let graph = crate::Graph::build(&parsed, &BTreeMap::new());
        assert!(
            graph
                .edges
                .iter()
                .any(|edge| edge.from == "module.s3bucket" && edge.to == "module.iamrole"),
            "{:?}",
            graph.edges
        );
    }

    #[test]
    fn an_untouched_round_trip_changes_no_file() {
        let files = fixture();
        let written = tf_to_claims(&canvas(&files), &files, &kinds()).expect("round trips");
        for file in &files {
            let after = written
                .iter()
                .find(|candidate| candidate.name == file.name)
                .expect("still there");
            assert_eq!(after.contents, file.contents, "{} changed", file.name);
        }
    }

    #[test]
    fn an_edit_rewrites_only_the_claim_it_changed() {
        let files = fixture();
        let (stack, _) = parse_claims(&files);
        let (tf, _) = claims_to_tf(&stack, &cfg());
        let main = &tf
            .iter()
            .find(|file| file.name == "main.tf")
            .unwrap()
            .contents;
        let edited = edit::set_module_input(
            main,
            "iamrole",
            "role_name",
            &InputValue::Literal(serde_json::json!("renamed-role")),
        )
        .expect("edits");
        let mut tf = tf.clone();
        tf.iter_mut()
            .find(|file| file.name == "main.tf")
            .unwrap()
            .contents = edited;
        let parsed = parse_stack(&tf, &cfg()).expect("parses");

        let written = tf_to_claims(&parsed, &files, &kinds()).expect("expressible");
        let file = |name: &str| {
            written
                .iter()
                .find(|f| f.name == name)
                .unwrap()
                .contents
                .clone()
        };

        assert!(
            file("iamrole.yaml").contains("roleName: renamed-role"),
            "{}",
            file("iamrole.yaml")
        );
        assert!(file("iamrole.yaml").contains("{{ S3Bucket::s3bucket::bucketArn }}"));
        assert_eq!(
            file("bucket1.yaml"),
            files[1].contents,
            "the other claim is untouched"
        );
        assert_eq!(
            file("stack.yaml"),
            files[0].contents,
            "and so is stack.yaml"
        );
    }

    #[test]
    fn a_wire_drawn_on_the_canvas_becomes_a_placeholder() {
        let files = fixture();
        let (stack, _) = parse_claims(&files);
        let (mut tf, _) = claims_to_tf(&stack, &cfg());
        let main = tf.iter_mut().find(|file| file.name == "main.tf").unwrap();
        main.contents = edit::set_module_input(
            &main.contents,
            "iamrole",
            "role_name",
            &InputValue::Expression("module.s3bucket.bucket_name".to_string()),
        )
        .expect("wires");
        let written = tf_to_claims(&parse_stack(&tf, &cfg()).unwrap(), &files, &kinds())
            .expect("expressible");
        let role = written.iter().find(|f| f.name == "iamrole.yaml").unwrap();
        assert!(
            role.contents
                .contains("roleName: '{{ S3Bucket::s3bucket::bucketName }}'")
                || role
                    .contents
                    .contains("roleName: \"{{ S3Bucket::s3bucket::bucketName }}\""),
            "{}",
            role.contents
        );
    }

    #[test]
    fn a_module_added_on_the_canvas_becomes_a_new_claim_file() {
        let files = fixture();
        let (stack, _) = parse_claims(&files);
        let (mut tf, _) = claims_to_tf(&stack, &cfg());
        let main = tf.iter_mut().find(|file| file.name == "main.tf").unwrap();
        main.contents = edit::add_module(
            &main.contents,
            &NewModule {
                name: "logs".to_string(),
                source: "registry.test/module/s3bucket/aws".to_string(),
                version: Some("0.1.2-dev+test.10".to_string()),
                inputs: vec![(
                    "bucket_name".to_string(),
                    InputValue::Literal(serde_json::json!("logs")),
                )],
            },
        )
        .expect("adds");
        let written = tf_to_claims(&parse_stack(&tf, &cfg()).unwrap(), &files, &kinds())
            .expect("expressible");
        let logs = written
            .iter()
            .find(|f| f.name == "logs.yaml")
            .expect("a new claim file");
        assert!(
            logs.contents.contains("kind: S3Bucket"),
            "{}",
            logs.contents
        );
        assert!(logs.contents.contains("region: N/A"), "{}", logs.contents);
        assert!(
            logs.contents.contains("bucketName: logs"),
            "{}",
            logs.contents
        );
    }

    #[test]
    fn what_claims_cannot_hold_is_refused_with_the_reason() {
        let files = fixture();
        let (stack, _) = parse_claims(&files);
        let (mut tf, _) = claims_to_tf(&stack, &cfg());
        let main = tf.iter_mut().find(|file| file.name == "main.tf").unwrap();
        main.contents.push_str("\nresource \"aws_s3_bucket_policy\" \"p\" {\n  bucket = \"x\"\n}\n\noutput \"arn\" {\n  value = module.s3bucket.bucket_arn\n}\n");
        main.contents = edit::set_module_input(
            &main.contents,
            "iamrole",
            "role_name",
            &InputValue::Expression("upper(\"x\")".to_string()),
        )
        .expect("edits");

        let refusals = tf_to_claims(&parse_stack(&tf, &cfg()).unwrap(), &files, &kinds())
            .expect_err("refused");
        let messages: Vec<&str> = refusals.iter().map(|d| d.message.as_str()).collect();
        assert!(
            messages
                .iter()
                .any(|m| m.contains("aws_s3_bucket_policy") || m.contains("resource block")),
            "{messages:?}"
        );
        assert!(
            messages
                .iter()
                .any(|m| m.contains("Outputs cannot be declared")),
            "{messages:?}"
        );
        assert!(
            messages
                .iter()
                .any(|m| m.contains("role_name on module iamrole")),
            "{messages:?}"
        );
    }

    #[test]
    fn claim_rules_are_the_ones_publishing_enforces() {
        let files = vec![SourceFile::new(
            "bad.yaml",
            "apiVersion: infraweave.io/v1\nkind: S3Bucket\nmetadata:\n  name: Bad-Name\n  namespace: x\n\
             spec:\n  region: us-west-2\n  variables:\n    bucket_name: x\n    arn: \"{{ S3Bucket::missing::bucketArn }}\"\n",
        )];
        let (stack, _) = parse_claims(&files);
        let codes: Vec<String> = validate_claims(&stack)
            .into_iter()
            .map(|d| d.code)
            .collect();
        assert_eq!(
            codes,
            vec![
                "claim-name",
                "claim-region",
                "claim-version-missing",
                "claim-namespace",
                "claim-variable-casing",
                "claim-unknown-reference",
            ]
        );
        assert_eq!(
            check_claim_name("Bad-Name"),
            Err("Claim name Bad-Name must only use lowercase characters and numbers.".to_string())
        );
    }

    /// `integration-tests/stacks/webapp-example-manual`: stack variables, dependencies and locals.
    fn webapp() -> Vec<SourceFile> {
        vec![
            SourceFile::new(
                "stack.yaml",
                r#"apiVersion: infraweave.io/v1
kind: Stack
metadata:
  name: webapp
spec:
  stackName: WebApp
  description: d
  reference: r
  # Kept when nothing here changes.
  stackVariableDefinitions:
    - name: environment
      type: string
      description: Env
      default: dev
  dependencies:
    - forClaim: app
      dependsOn:
        - eks
  locals:
    kubernetesEndpoint: "{{EKS::eks::kubernetesEndpoint}}"
  examples:
    - name: simple
      description: s
      variables:
        eks:
          nodeCount: 3
        stack:
          environment: prod
"#,
            ),
            SourceFile::new(
                "eks.yaml",
                r#"apiVersion: infraweave.io/v1
kind: EKS
metadata:
  name: eks
spec:
  moduleVersion: 1.0.0
  region: N/A
  variables:
    clusterName: "{{Stack::variables::environment}}-cluster"
    note: 'costs ${x} and %{y} "q" \ back'
"#,
            ),
            SourceFile::new(
                "app.yaml",
                "apiVersion: infraweave.io/v1\nkind: App\nmetadata:\n  name: app\nspec:\n  \
                 moduleVersion: 2.0.0\n  region: N/A\n",
            ),
        ]
    }

    fn webapp_kinds() -> BTreeMap<String, String> {
        BTreeMap::from([
            ("eks".to_string(), "EKS".to_string()),
            ("app".to_string(), "App".to_string()),
        ])
    }

    fn resolved_module(
        id: &str,
        inputs: &[&str],
        outputs: &[&str],
    ) -> crate::compose::ResolvedModule {
        crate::compose::ResolvedModule {
            module: id.to_string(),
            module_name: id.to_string(),
            track: "dev".to_string(),
            version: "0.1.0-dev".to_string(),
            variables: inputs
                .iter()
                .map(|name| {
                    crate::compose::ModuleVariable::optional(*name)
                        .with_default(serde_json::json!(null))
                })
                .collect(),
            outputs: outputs.iter().map(|output| output.to_string()).collect(),
            ..Default::default()
        }
    }

    fn opentofu_of(converted: &[SourceFile]) -> Vec<SourceFile> {
        converted
            .iter()
            .filter(|file| file.name.ends_with(".tf"))
            .map(|file| SourceFile::new(file.name.clone(), file.contents.clone()))
            .collect()
    }

    #[test]
    fn conversion_writes_the_claims_as_they_were_and_keeps_their_interface() {
        let converted =
            convert_to_opentofu(&fixture(), &cfg(), &BTreeMap::new()).expect("converts");
        let names: Vec<&str> = converted.iter().map(|f| f.name.as_str()).collect();
        assert!(
            !names.iter().any(|name| is_claim_file(name)),
            "claim files removed: {names:?}"
        );
        let text = tf_text(&converted);

        assert!(text.contains("module \"iamrole\""), "{text}");
        assert!(text.contains("role_name = \"test-iam-role\""), "{text}");
        assert!(
            text.contains("bucket_arn = module.s3bucket.bucket_arn"),
            "{text}"
        );
        assert!(
            text.contains("\"${var.stack__environment}-bucket\""),
            "{text}"
        );
        assert!(text.contains("variable \"stack__environment\""), "{text}");
        // `<claim>__<input>` is generated at publish, not written into the files.
        assert!(!text.contains("iamrole__role_name"), "{text}");

        let manifest = converted.iter().find(|f| f.name == "stack.yaml").unwrap();
        assert!(
            manifest.contents.contains("interface: modules"),
            "{}",
            manifest.contents
        );
        assert!(
            !manifest.contents.contains("stackVariableDefinitions"),
            "{}",
            manifest.contents
        );
        assert_eq!(
            crate::interface::declared_interface(&manifest.contents),
            Ok(crate::interface::StackInterface::Modules)
        );

        let parsed = parse_stack(&opentofu_of(&converted), &cfg()).expect("valid OpenTofu");
        let resolved = BTreeMap::from([
            (
                "s3bucket".to_string(),
                resolved_module("s3bucket", &["bucket_name", "tags"], &["bucket_arn"]),
            ),
            (
                "iamrole".to_string(),
                resolved_module(
                    "iamrole",
                    &["role_name", "bucket_arn", "inline_policy"],
                    &["role_arn"],
                ),
            ),
        ]);
        let composition = crate::compose::compose_with(
            &parsed,
            &resolved,
            crate::interface::StackInterface::Modules,
        )
        .expect("composes");
        assert!(!composition.has_errors(), "{}", composition.error_report());
        let exposed: Vec<(&str, bool)> = composition
            .exposed_inputs
            .iter()
            .map(|input| (input.variable.as_str(), input.set_by_stack))
            .collect();
        assert_eq!(
            exposed,
            vec![("s3bucket__tags", false), ("iamrole__role_name", true)]
        );
        let returned: Vec<&str> = composition
            .returned_outputs
            .iter()
            .map(|output| output.name.as_str())
            .collect();
        assert_eq!(returned, vec!["s3bucket__bucket_arn", "iamrole__role_arn"]);
    }

    #[test]
    fn examples_stay_written_the_way_claims_are() {
        let mut files = fixture();
        files[0].contents.push_str(
            "  examples:\n    - name: e\n      description: d\n      variables:\n        \
             iamrole:\n          roleName: x\n",
        );
        let converted = convert_to_opentofu(&files, &cfg(), &BTreeMap::new()).expect("converts");
        let manifest = converted.iter().find(|f| f.name == "stack.yaml").unwrap();
        assert!(
            manifest.contents.contains("roleName: x"),
            "{}",
            manifest.contents
        );
    }

    #[test]
    fn how_a_value_is_spelled_is_not_a_change() {
        // The fixture has placeholder spacing, `type: string`, a claim without variables and an
        // escaped `${`, all of which read back differently from OpenTofu.
        let files = webapp();
        let parsed = canvas(&files);
        let written = tf_to_claims(&parsed, &files, &webapp_kinds()).expect("round trips");
        for file in &files {
            let after = written
                .iter()
                .find(|candidate| candidate.name == file.name)
                .expect("still there");
            assert_eq!(after.contents, file.contents, "{} changed", file.name);
        }
    }

    #[test]
    fn the_view_places_each_block_in_its_real_file() {
        let view = claims_view(&webapp(), &cfg());
        assert_eq!(view.diagnostics, vec![]);
        assert_eq!(view.locations["module.eks"], "eks.yaml");
        assert_eq!(view.locations["module.app"], "app.yaml");
        assert_eq!(view.locations["var.stack__environment"], "stack.yaml");
        assert_eq!(view.locations["local.kubernetes_endpoint"], "stack.yaml");
        let text = tf_text(&view.files);
        assert!(text.contains("depends_on = [module.eks]"), "{text}");
        assert!(view
            .not_applicable
            .iter()
            .any(|code| code == "missing-version"));
    }

    #[test]
    fn opentofu_beside_the_claims_is_named_rather_than_hidden() {
        let mut files = webapp();
        files.push(SourceFile::new("extra.tf", "resource \"x\" \"y\" {}\n"));
        let view = claims_view(&files, &cfg());
        assert_eq!(
            view.diagnostics
                .iter()
                .map(|d| (d.code.as_str(), d.file.as_deref()))
                .collect::<Vec<_>>(),
            vec![("claims-beside-opentofu", Some("extra.tf"))]
        );
    }

    #[test]
    fn a_claim_file_that_does_not_parse_survives_an_edit() {
        let mut files = fixture();
        files.push(SourceFile::new("broken.yaml", "kind: [unclosed\n"));
        let (stack, problems) = parse_claims(&files);
        assert_eq!(problems.len(), 1, "{problems:?}");
        let (tf, _) = claims_to_tf(&stack, &cfg());
        let parsed = parse_stack(&tf, &cfg()).unwrap();
        let written = tf_to_claims(&parsed, &files, &kinds()).expect("round trips");
        let broken = written
            .iter()
            .find(|f| f.name == "broken.yaml")
            .expect("kept");
        assert_eq!(broken.contents, "kind: [unclosed\n");
    }

    #[test]
    fn a_dependency_removed_on_the_canvas_leaves_stack_yaml() {
        let files = webapp();
        let view = claims_view(&files, &cfg());
        let mut tf = view.files.clone();
        let main = tf.iter_mut().find(|file| file.name == "main.tf").unwrap();
        main.contents = edit::remove_block_attribute(&main.contents, "module", "app", "depends_on")
            .expect("removes");
        let written = tf_to_claims(&parse_stack(&tf, &cfg()).unwrap(), &files, &webapp_kinds())
            .expect("expressible");
        let manifest = written.iter().find(|f| f.name == "stack.yaml").unwrap();
        assert!(
            !manifest.contents.contains("dependencies"),
            "{}",
            manifest.contents
        );
        assert!(
            manifest.contents.contains("kubernetesEndpoint"),
            "{}",
            manifest.contents
        );
    }

    #[test]
    fn examples_in_a_claims_stack_are_grouped_by_claim() {
        let files = webapp();
        let (stack, _) = parse_claims(&files);
        let check = |yaml: &str| check_claim_example(&stack, &serde_yaml::from_str(yaml).unwrap());

        assert_eq!(
            check("eks:\n  nodeCount: 3\nstack:\n  environment: prod\n"),
            Ok(())
        );
        assert_eq!(
            check("bucket:\n  bucketName: x\n"),
            Err("Example variable under claim name bucket does not exist".to_string())
        );
        assert_eq!(
            check("eks:\n  node_count: 3\n"),
            Err(
                "Example variable node_count is not camelCase like in the deployment claims"
                    .to_string()
            )
        );
        assert_eq!(
            check("stack:\n  region: x\n"),
            Err("Example variable region does not exist under stack".to_string())
        );

        // The manifest check uses this grouped shape for a claims stack.
        let parsed = canvas(&files);
        let codes: Vec<String> = crate::manifest::validate_manifest(&files, Some(&parsed))
            .into_iter()
            .map(|d| d.code)
            .collect();
        assert!(
            !codes.iter().any(|code| code == "manifest-example"),
            "{codes:?}"
        );
    }

    #[test]
    fn a_placeholder_naming_another_claims_input_reads_that_input() {
        let files = vec![
            SourceFile::new(
                "stack.yaml",
                r#"apiVersion: infraweave.io/v1
kind: Stack
metadata:
  name: s
spec:
  stackName: S
  description: d
  reference: r
"#,
            ),
            SourceFile::new(
                "a.yaml",
                r#"apiVersion: infraweave.io/v1
kind: Bucket
metadata:
  name: first
spec:
  moduleVersion: 1.0.0
  region: N/A
"#,
            ),
            SourceFile::new(
                "b.yaml",
                r#"apiVersion: infraweave.io/v1
kind: Bucket
metadata:
  name: second
spec:
  moduleVersion: 1.0.0
  region: N/A
  variables:
    bucketName: "{{ Bucket::first::bucketName }}-copy"
"#,
            ),
        ];
        let bucket = ClaimModule {
            inputs: vec!["bucket_name".to_string()],
            outputs: vec!["bucket_arn".to_string()],
            provider: None,
        };
        let modules = BTreeMap::from([
            ("first".to_string(), bucket.clone()),
            ("second".to_string(), bucket),
        ]);
        let converted = convert_to_opentofu(&files, &cfg(), &modules).expect("converts");
        let text = tf_text(&converted);
        assert!(
            text.contains("\"${var.first__bucket_name}-copy\""),
            "{text}"
        );
        assert!(!text.contains("module.first.bucket_name"), "{text}");

        let resolved = BTreeMap::from([
            (
                "first".to_string(),
                resolved_module("bucket", &["bucket_name"], &["bucket_arn"]),
            ),
            (
                "second".to_string(),
                resolved_module("bucket", &["bucket_name"], &["bucket_arn"]),
            ),
        ]);
        let composition = crate::compose::compose_with(
            &parse_stack(&opentofu_of(&converted), &cfg()).unwrap(),
            &resolved,
            crate::interface::StackInterface::Modules,
        )
        .expect("composes");
        assert!(!composition.has_errors(), "{}", composition.error_report());
    }

    #[test]
    fn an_edit_elsewhere_does_not_repair_a_claim_unseen() {
        // As in `integration-tests/stacks/bucketcollection-missing-region`.
        let mut files = fixture();
        files[1].contents = files[1].contents.replace("  region: N/A\n", "");
        let (stack, _) = parse_claims(&files);
        let (mut tf, _) = claims_to_tf(&stack, &cfg());
        let main = tf.iter_mut().find(|file| file.name == "main.tf").unwrap();
        main.contents = edit::set_module_input(
            &main.contents,
            "iamrole",
            "role_name",
            &InputValue::Literal(serde_json::json!("renamed")),
        )
        .expect("edits");
        let written = tf_to_claims(&parse_stack(&tf, &cfg()).unwrap(), &files, &kinds())
            .expect("expressible");
        let bucket = written.iter().find(|f| f.name == "bucket1.yaml").unwrap();
        assert_eq!(bucket.contents, files[1].contents);
    }

    #[test]
    fn conversion_needs_no_catalog_but_uses_it_for_addresses() {
        let without =
            tf_text(&convert_to_opentofu(&fixture(), &cfg(), &BTreeMap::new()).expect("converts"));
        assert!(
            without.contains("registry.test/module/s3bucket/infraweave"),
            "{without}"
        );
        let modules = BTreeMap::from([(
            "s3bucket".to_string(),
            ClaimModule {
                provider: Some("aws-5".to_string()),
                ..Default::default()
            },
        )]);
        let with = tf_text(&convert_to_opentofu(&fixture(), &cfg(), &modules).expect("converts"));
        assert!(with.contains("registry.test/module/s3bucket/aws"), "{with}");
    }

    #[test]
    fn a_claim_already_written_as_opentofu_is_not_written_twice() {
        // As in `webapp-example-manual`; publishing skips a module the OpenTofu already declares.
        let mut files = fixture();
        files.push(SourceFile::new(
            "manual.tf",
            "module \"iamrole\" {\n  source  = \"registry.test/module/iamrole/aws\"\n  \
             version = \"0.1.0-dev+test.1\"\n  role_name = var.iamrole__role_name\n}\n",
        ));
        let converted = convert_to_opentofu(&files, &cfg(), &BTreeMap::new()).expect("converts");
        let text = tf_text(&converted);
        assert_eq!(text.matches("module \"iamrole\"").count(), 1, "{text}");
        assert!(
            text.contains("role_name = var.iamrole__role_name"),
            "{text}"
        );
    }

    #[test]
    fn opentofu_beside_the_claims_that_would_not_publish_blocks_the_conversion() {
        let mut files = fixture();
        files.push(SourceFile::new(
            "providers.tf",
            "provider \"aws\" {\n  region = \"eu-west-1\"\n}\n",
        ));
        let refusals = convert_to_opentofu(&files, &cfg(), &BTreeMap::new()).expect_err("refused");
        assert_eq!(refusals[0].code, "claims-convert-blocked");
        assert!(
            refusals
                .iter()
                .any(|d| d.code == "provider-config-not-allowed"),
            "{refusals:?}"
        );
    }

    #[test]
    fn conversion_refuses_without_a_stack_manifest() {
        let files: Vec<SourceFile> = fixture()
            .into_iter()
            .filter(|file| file.name != "stack.yaml")
            .collect();
        let refusals = convert_to_opentofu(&files, &cfg(), &BTreeMap::new()).expect_err("refused");
        assert!(
            refusals.iter().any(|d| d.code == "claims-manifest-missing"),
            "{refusals:?}"
        );
    }
}
