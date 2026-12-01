//! Guardrails on a parsed stack: the platform keeps state storage and provider credentials, and
//! mistakes fail here with a file and block rather than in a runner. Checks that need resolved
//! modules live in [`crate::compose`].

use std::collections::{BTreeMap, BTreeSet};

use hcl::Block;
use serde::{Deserialize, Serialize};

use crate::{
    parse::ParsedStack,
    refs::{self, Reference},
    repeat::{self, RepeatKind},
    source::ModuleSource,
};

/// How much a diagnostic matters. Publishing fails on any [`Severity::Error`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Warning,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    pub severity: Severity,
    /// Stable machine-readable identifier, e.g. `backend-not-allowed`.
    pub code: String,
    pub message: String,
    pub file: Option<String>,
    /// The block the problem is in, e.g. `module "bucket"`.
    pub block: Option<String>,
}

impl Diagnostic {
    pub(crate) fn new(severity: Severity, code: &str, message: impl Into<String>) -> Self {
        Diagnostic {
            severity,
            code: code.to_string(),
            message: message.into(),
            file: None,
            block: None,
        }
    }

    pub(crate) fn error(code: &str, message: impl Into<String>) -> Self {
        Diagnostic::new(Severity::Error, code, message)
    }

    pub(crate) fn warning(code: &str, message: impl Into<String>) -> Self {
        Diagnostic::new(Severity::Warning, code, message)
    }

    fn at(mut self, file: impl Into<String>) -> Self {
        self.file = Some(file.into());
        self
    }

    fn in_block(mut self, block: impl Into<String>) -> Self {
        self.block = Some(block.into());
        self
    }
}

pub fn has_errors(diagnostics: &[Diagnostic]) -> bool {
    diagnostics.iter().any(|d| d.severity == Severity::Error)
}

/// Diagnostics are grouped by rule, not file, so a mistake repeated across a stack reads as one
/// cluster.
pub fn validate(parsed: &ParsedStack) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();

    check_platform_owned_blocks(parsed, &mut diagnostics);
    check_module_sources(parsed, &mut diagnostics);
    check_versions(parsed, &mut diagnostics);
    check_duplicates(parsed, &mut diagnostics);
    check_references(parsed, &mut diagnostics);
    check_cycles(parsed, &mut diagnostics);
    check_stray_attributes(parsed, &mut diagnostics);
    check_repeat(parsed, &mut diagnostics);
    check_instance_references(parsed, &mut diagnostics);

    diagnostics
}

/// OpenTofu rejects a bad `for_each` only minutes into a plan; these rules catch it at the block.
fn check_repeat(parsed: &ParsedStack, diagnostics: &mut Vec<Diagnostic>) {
    let env = parsed.type_env();

    for call in &parsed.module_calls {
        let kind = call.meta.repeat_kind().and_then(RepeatKind::parse);

        if let (Some(kind), Some(expr)) = (kind, &call.meta.repeat_expr) {
            for diagnostic in repeat::check(kind, expr, &env).diagnostics {
                diagnostics.push(diagnostic.at(&call.file).in_block(module_label(&call.name)));
            }
        }

        // Without a repetition, `each` and `count` still resolve but are never set.
        for input in &call.inputs {
            for namespace in refs::namespaces(&input.expr) {
                let (expected, hint) = match namespace.as_str() {
                    "each" => (
                        RepeatKind::ForEach,
                        "set `for_each` on this module to loop over a collection",
                    ),
                    "count" => (
                        RepeatKind::Count,
                        "set `count` on this module to make a fixed number of copies",
                    ),
                    _ => continue,
                };
                if kind == Some(expected) {
                    continue;
                }
                diagnostics.push(
                    Diagnostic::error(
                        "repeat-binding-not-in-scope",
                        format!(
                            "input `{}` uses `{namespace}.`, which only exists inside a repeated module; {hint}, or use a value that does not depend on the instance",
                            input.name
                        ),
                    )
                    .at(&call.file)
                    .in_block(module_label(&call.name)),
                );
            }
        }
    }
}

/// A repeated module has no outputs of its own, so a reference to it must name an instance.
fn check_instance_references(parsed: &ParsedStack, diagnostics: &mut Vec<Diagnostic>) {
    let repeated: BTreeMap<&str, &'static str> = parsed
        .module_calls
        .iter()
        .filter_map(|call| {
            call.meta
                .repeat_kind()
                .map(|kind| (call.name.as_str(), kind))
        })
        .collect();
    if repeated.is_empty() {
        return;
    }

    for call in &parsed.module_calls {
        for input in &call.inputs {
            report_unkeyed(
                refs::module_uses(&input.expr),
                &repeated,
                &call.file,
                module_label(&call.name),
                &format!("input `{}`", input.name),
                diagnostics,
            );
        }
    }

    for local in &parsed.locals {
        report_unkeyed(
            refs::module_uses(&local.expr),
            &repeated,
            &local.file,
            "locals".to_string(),
            &format!("local `{}`", local.name),
            diagnostics,
        );
    }

    for output in &parsed.outputs {
        let Some(expr) = output.value_expr() else {
            continue;
        };
        report_unkeyed(
            refs::module_uses(expr),
            &repeated,
            &output.file,
            describe("output", std::slice::from_ref(&output.name)),
            &format!("output `{}`", output.name),
            diagnostics,
        );
    }

    for other in &parsed.other {
        let block = describe(&other.identifier, &other.labels);
        report_unkeyed(
            refs::module_uses_in_body(other.block.body()),
            &repeated,
            &other.file,
            block.clone(),
            &block,
            diagnostics,
        );
    }
}

/// Blocks that would take state or credentials out of the platform's hands.
fn check_platform_owned_blocks(parsed: &ParsedStack, diagnostics: &mut Vec<Diagnostic>) {
    for other in &parsed.other {
        match other.identifier.as_str() {
            "terraform" => {
                for nested in other.block.body().blocks() {
                    match nested.identifier() {
                        "backend" => diagnostics.push(
                            Diagnostic::error(
                                "backend-not-allowed",
                                "a stack must not declare a `backend`; InfraWeave configures state storage per deployment",
                            )
                            .at(&other.file),
                        ),
                        "cloud" => diagnostics.push(
                            Diagnostic::error(
                                "cloud-backend-not-allowed",
                                "a stack must not declare a `cloud` block; InfraWeave configures state storage per deployment",
                            )
                            .at(&other.file),
                        ),
                        "required_providers" => diagnostics.push(
                            Diagnostic::warning(
                                "manual-required-providers",
                                "`required_providers` is merged from the published providers of the modules this stack uses; declaring it by hand is usually unnecessary and may conflict",
                            )
                            .at(&other.file),
                        ),
                        _ => {}
                    }
                }
            }
            "provider" => diagnostics.push(
                Diagnostic::error(
                    "provider-config-not-allowed",
                    format!(
                        "a stack must not configure provider \"{}\"; provider configuration comes from the published provider so that credentials, region and default tags stay platform-managed",
                        other.labels.first().map(String::as_str).unwrap_or("")
                    ),
                )
                .at(&other.file),
            ),
            "data" if other.labels.first().map(String::as_str) == Some("terraform_remote_state") => {
                diagnostics.push(
                    Diagnostic::error(
                        "remote-state-not-allowed",
                        "`terraform_remote_state` is not allowed; depend on another deployment through the claim's `dependencies` instead of reading its state directly",
                    )
                    .at(&other.file),
                )
            }
            _ => {}
        }

        for provisioner in find_nested(&other.block, &["provisioner", "connection"]) {
            diagnostics.push(
                Diagnostic::error(
                    "provisioner-not-allowed",
                    format!(
                        "`{provisioner}` blocks are not allowed; the runner is a sandboxed, network-restricted environment and cannot run arbitrary local or remote commands"
                    ),
                )
                .at(&other.file)
                .in_block(describe(&other.identifier, &other.labels)),
            );
        }
    }
}

/// A four-segment source on an unknown host is most likely an unconfigured private registry, so
/// the message names the setting.
fn foreign_source_message(raw: &str, config: &crate::ComposeConfig) -> String {
    let segments: Vec<&str> = raw.split('/').collect();
    if segments.len() == 4 && segments[0].contains('.') && !segments[0].contains(':') {
        // The host is ours, so only the shape is wrong; say which part.
        if config.is_registry_host(segments[0]) {
            return format!(
                "source \"{raw}\" is on this installation's registry, but a module is addressed \
                 as \"{}/{}/{}/<system>\" — the second segment is always `{}`. The release track \
                 is not part of the address any more; it comes from the version, so \
                 `version = \"1.2.3-{}\"` asks for the {} track and `version = \"1.2.3\"` asks \
                 for stable.",
                segments[0],
                crate::source::MODULE_NAMESPACE,
                segments[2],
                crate::source::MODULE_NAMESPACE,
                segments[1],
                segments[1],
            );
        }

        let known = if config.registry_hosts.is_empty() {
            "none are configured".to_string()
        } else {
            format!("configured: {}", config.registry_hosts.join(", "))
        };
        return format!(
            "source \"{raw}\" looks like a module registry source, but \"{}\" is not a known \
             InfraWeave registry host ({known}). If it is your registry, add it to the \
             {} environment variable. Otherwise the module has to be published to InfraWeave \
             or vendored into this stack: the runner has no network access during \
             `tofu init`.",
            segments[0],
            crate::REGISTRY_HOSTS_ENV,
        );
    }

    format!(
        "source \"{raw}\" is not an InfraWeave module or a path inside this stack. The runner \
         has no network access during `tofu init`, so every module must either be published \
         to InfraWeave (`<registry-host>/module/<name>/<system>` with a `version`, or \
         `infraweave::<track>/<module>`) or vendored into the stack directory"
    )
}

/// Depth-first search for nested blocks with any of `identifiers`.
fn find_nested(block: &Block, identifiers: &[&str]) -> Vec<String> {
    let mut found = Vec::new();
    for nested in block.body().blocks() {
        if identifiers.contains(&nested.identifier()) {
            found.push(nested.identifier().to_string());
        }
        found.extend(find_nested(nested, identifiers));
    }
    found
}

fn describe(identifier: &str, labels: &[String]) -> String {
    if labels.is_empty() {
        return identifier.to_string();
    }
    let labels = labels
        .iter()
        .map(|l| format!("\"{l}\""))
        .collect::<Vec<_>>()
        .join(" ");
    format!("{identifier} {labels}")
}

fn module_label(name: &str) -> String {
    format!("module \"{name}\"")
}

/// Every module must come from the catalog or from inside the stack directory;
/// anything else would need network access during `tofu init`.
fn check_module_sources(parsed: &ParsedStack, diagnostics: &mut Vec<Diagnostic>) {
    for call in &parsed.module_calls {
        if let ModuleSource::Foreign(raw) = &call.source {
            diagnostics.push(
                Diagnostic::error(
                    "foreign-module-source",
                    foreign_source_message(raw, &parsed.config),
                )
                .at(&call.file)
                .in_block(module_label(&call.name)),
            );
        }

        // Invalid in OpenTofu, and reachable by hand in the code view.
        if call.meta.count.is_some() && call.meta.for_each.is_some() {
            diagnostics.push(
                Diagnostic::error(
                    "count-and-for-each",
                    "`count` and `for_each` cannot both be set; a module is repeated one way or the other",
                )
                .at(&call.file)
                .in_block(module_label(&call.name)),
            );
        }
    }
}

fn check_versions(parsed: &ParsedStack, diagnostics: &mut Vec<Diagnostic>) {
    for call in &parsed.module_calls {
        match &call.source {
            ModuleSource::InfraWeave(source) => {
                if source.inline_version.is_some() && call.version.is_some() {
                    diagnostics.push(
                        Diagnostic::error(
                            "conflicting-version",
                            format!(
                                "version is given twice: \"{}\" in the source and \"{}\" in the `version` argument. Use one or the other",
                                source.inline_version.as_deref().unwrap_or_default(),
                                call.version.as_deref().unwrap_or_default()
                            ),
                        )
                        .at(&call.file)
                        .in_block(module_label(&call.name)),
                    );
                } else if call.version_constraint().is_none() {
                    diagnostics.push(
                        Diagnostic::error(
                            "missing-version",
                            "an InfraWeave module needs a version; add a `version` argument or use the `infraweave::<track>/<module>/<version>` form",
                        )
                        .at(&call.file)
                        .in_block(module_label(&call.name)),
                    );
                }
            }
            ModuleSource::Oci(_) if call.version.is_some() => diagnostics.push(
                Diagnostic::error(
                    "version-on-oci-source",
                    "`version` does not apply to an OCI source; pin it in the address with `?tag=` or `?digest=`",
                )
                .at(&call.file)
                .in_block(module_label(&call.name)),
            ),
            ModuleSource::Local(_) if call.version.is_some() => diagnostics.push(
                Diagnostic::error(
                    "version-on-local-source",
                    "`version` is only meaningful for published modules; a local source is whatever is in the directory",
                )
                .at(&call.file)
                .in_block(module_label(&call.name)),
            ),
            _ => {}
        }
    }
}

fn check_duplicates(parsed: &ParsedStack, diagnostics: &mut Vec<Diagnostic>) {
    report_duplicates(
        "duplicate-module",
        "module",
        parsed.module_calls.iter().map(|c| (&c.name, &c.file)),
        diagnostics,
    );
    report_duplicates(
        "duplicate-variable",
        "variable",
        parsed.variables.iter().map(|v| (&v.name, &v.file)),
        diagnostics,
    );
    report_duplicates(
        "duplicate-output",
        "output",
        parsed.outputs.iter().map(|o| (&o.name, &o.file)),
        diagnostics,
    );
    report_duplicates(
        "duplicate-local",
        "local",
        parsed.locals.iter().map(|l| (&l.name, &l.file)),
        diagnostics,
    );
}

/// One diagnostic per name declared more than once, naming every file it appears in.
fn report_duplicates<'a>(
    code: &str,
    identifier: &str,
    declarations: impl Iterator<Item = (&'a String, &'a String)>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let mut by_name: BTreeMap<&String, Vec<&String>> = BTreeMap::new();
    for (name, file) in declarations {
        by_name.entry(name).or_default().push(file);
    }

    for (name, files) in by_name {
        if files.len() > 1 {
            diagnostics.push(
                Diagnostic::error(
                    code,
                    format!(
                        "{identifier} \"{name}\" is declared {} times (in {})",
                        files.len(),
                        files
                            .iter()
                            .map(|f| f.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                )
                .in_block(describe(identifier, std::slice::from_ref(name))),
            );
        }
    }
}

/// Names available to be referenced anywhere in the stack.
struct Scope {
    modules: BTreeSet<String>,
    variables: BTreeSet<String>,
    locals: BTreeSet<String>,
    data: BTreeSet<String>,
    resources: BTreeSet<String>,
}

impl Scope {
    fn of(parsed: &ParsedStack) -> Self {
        Scope {
            modules: parsed.module_calls.iter().map(|c| c.name.clone()).collect(),
            variables: parsed.variables.iter().map(|v| v.name.clone()).collect(),
            locals: parsed
                .locals
                .iter()
                .map(|local| local.name.clone())
                .collect(),
            data: parsed
                .other
                .iter()
                .filter(|b| b.identifier == "data" && b.labels.len() == 2)
                .map(|b| format!("{}.{}", b.labels[0], b.labels[1]))
                .collect(),
            resources: parsed
                .other
                .iter()
                .filter(|b| b.identifier == "resource" && b.labels.len() == 2)
                .map(|b| format!("{}.{}", b.labels[0], b.labels[1]))
                .collect(),
        }
    }

    /// Returns a diagnostic if `reference` names something that does not exist.
    fn check(&self, reference: &Reference) -> Option<(&'static str, String)> {
        match reference {
            Reference::Module { name, .. } if !self.modules.contains(name) => Some((
                "unknown-module-reference",
                format!("refers to `module.{name}`, but no module \"{name}\" is declared in this stack"),
            )),
            Reference::Var { name } if !self.variables.contains(name) => Some((
                "unknown-variable-reference",
                format!("refers to `var.{name}`, but no variable \"{name}\" is declared in this stack"),
            )),
            Reference::Local { name } if !self.locals.contains(name) => Some((
                "unknown-local-reference",
                format!("refers to `local.{name}`, but no local of that name is declared in this stack"),
            )),
            Reference::Data { data_type, name } if !self.data.contains(&format!("{data_type}.{name}")) => Some((
                "unknown-data-reference",
                format!("refers to `data.{data_type}.{name}`, but no such data source is declared in this stack"),
            )),
            Reference::Resource { resource_type, name } if !self.resources.contains(&format!("{resource_type}.{name}")) => Some((
                "unknown-resource-reference",
                format!("refers to `{resource_type}.{name}`, but no such resource is declared in this stack"),
            )),
            _ => None,
        }
    }
}

fn check_references(parsed: &ParsedStack, diagnostics: &mut Vec<Diagnostic>) {
    let scope = Scope::of(parsed);

    for call in &parsed.module_calls {
        for input in &call.inputs {
            for reference in &input.references {
                if let Reference::Module { name, .. } = reference {
                    if name == &call.name {
                        diagnostics.push(
                            Diagnostic::error(
                                "self-reference",
                                format!(
                                    "input `{}` refers to `module.{}`, which is this module itself",
                                    input.name, name
                                ),
                            )
                            .at(&call.file)
                            .in_block(module_label(&call.name)),
                        );
                        continue;
                    }
                }
                if let Some((code, message)) = scope.check(reference) {
                    diagnostics.push(
                        Diagnostic::error(code, format!("input `{}` {message}", input.name))
                            .at(&call.file)
                            .in_block(module_label(&call.name)),
                    );
                }
            }
        }

        for reference in &call.meta.repeat_references {
            if let Some((code, message)) = scope.check(reference) {
                let meta = call.meta.repeat_kind().unwrap_or("for_each");
                diagnostics.push(
                    Diagnostic::error(code, format!("`{meta}` {message}"))
                        .at(&call.file)
                        .in_block(module_label(&call.name)),
                );
            }
        }

        for dependency in &call.meta.depends_on {
            if !scope.modules.contains(dependency) {
                diagnostics.push(
                    Diagnostic::error(
                        "unknown-module-reference",
                        format!("`depends_on` names `module.{dependency}`, but no module \"{dependency}\" is declared in this stack"),
                    )
                    .at(&call.file)
                    .in_block(module_label(&call.name)),
                );
            }
        }
    }

    for output in &parsed.outputs {
        for reference in &output.references {
            if let Some((code, message)) = scope.check(reference) {
                diagnostics.push(
                    Diagnostic::error(code, message)
                        .at(&output.file)
                        .in_block(describe("output", std::slice::from_ref(&output.name))),
                );
            }
        }
    }

    for local in &parsed.locals {
        for reference in &local.references {
            if let Some((code, message)) = scope.check(reference) {
                diagnostics.push(
                    Diagnostic::error(code, format!("local `{}` {message}", local.name))
                        .at(&local.file)
                        .in_block("locals"),
                );
            }
        }
    }

    // `data` and the `resource` blocks that extend a stack's modules.
    for other in &parsed.other {
        for reference in &other.references {
            if let Some((code, message)) = scope.check(reference) {
                diagnostics.push(
                    Diagnostic::error(code, message)
                        .at(&other.file)
                        .in_block(describe(&other.identifier, &other.labels)),
                );
            }
        }
    }
}

/// Reports every use of a repeated module that did not name an instance.
fn report_unkeyed(
    used: Vec<refs::ModuleUse>,
    repeated: &BTreeMap<&str, &'static str>,
    file: &str,
    block: String,
    context: &str,
    diagnostics: &mut Vec<Diagnostic>,
) {
    for module in used {
        let Some(kind) = repeated.get(module.name.as_str()) else {
            continue;
        };
        let (Some(attr), false) = (module.attr.as_deref(), module.keyed) else {
            continue;
        };
        let example = if *kind == "for_each" {
            format!("module.{}[\"<key>\"].{attr}", module.name)
        } else {
            format!("module.{}[0].{attr}", module.name)
        };
        diagnostics.push(
            Diagnostic::error(
                "repeated-module-needs-an-instance",
                format!(
                    "{context} reads `module.{name}.{attr}`, but \"{name}\" is repeated with `{kind}` and so has no outputs of its own — only its instances do. Name one (`{example}`), or collect them all with `[for instance in module.{name} : instance.{attr}]`",
                    name = module.name
                ),
            )
            .at(file)
            .in_block(block.clone()),
        );
    }
}

/// OpenTofu catches module cycles too, but only minutes later in the runner, with a worse message.
fn check_cycles(parsed: &ParsedStack, diagnostics: &mut Vec<Diagnostic>) {
    let declared: BTreeSet<&str> = parsed
        .module_calls
        .iter()
        .map(|c| c.name.as_str())
        .collect();

    let mut edges: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for call in &parsed.module_calls {
        let dependencies = edges.entry(call.name.as_str()).or_default();
        let referenced = call
            .inputs
            .iter()
            .flat_map(|input| input.references.iter())
            .filter_map(|reference| match reference {
                Reference::Module { name, .. } => Some(name.as_str()),
                _ => None,
            })
            .chain(call.meta.depends_on.iter().map(String::as_str));
        for dependency in referenced {
            if dependency != call.name && declared.contains(dependency) {
                dependencies.insert(dependency);
            }
        }
    }

    if let Some(cycle) = find_cycle(&edges) {
        diagnostics.push(Diagnostic::error(
            "dependency-cycle",
            format!(
                "these modules depend on each other in a cycle: {}",
                cycle.join(" -> ")
            ),
        ));
    }
}

/// Returns one cycle as a path that ends where it began, or `None`.
fn find_cycle(edges: &BTreeMap<&str, BTreeSet<&str>>) -> Option<Vec<String>> {
    #[derive(Clone, Copy, PartialEq)]
    enum Mark {
        Visiting,
        Done,
    }

    fn visit<'a>(
        node: &'a str,
        edges: &BTreeMap<&'a str, BTreeSet<&'a str>>,
        marks: &mut BTreeMap<&'a str, Mark>,
        stack: &mut Vec<&'a str>,
    ) -> Option<Vec<String>> {
        marks.insert(node, Mark::Visiting);
        stack.push(node);

        for next in edges.get(node).into_iter().flatten() {
            match marks.get(next) {
                Some(Mark::Done) => {}
                Some(Mark::Visiting) => {
                    let start = stack.iter().position(|n| n == next).unwrap_or(0);
                    let mut cycle: Vec<String> =
                        stack[start..].iter().map(|n| n.to_string()).collect();
                    cycle.push(next.to_string());
                    return Some(cycle);
                }
                None => {
                    if let Some(cycle) = visit(next, edges, marks, stack) {
                        return Some(cycle);
                    }
                }
            }
        }

        stack.pop();
        marks.insert(node, Mark::Done);
        None
    }

    let mut marks = BTreeMap::new();
    for node in edges.keys() {
        if marks.contains_key(node) {
            continue;
        }
        if let Some(cycle) = visit(node, edges, &mut marks, &mut Vec::new()) {
            return Some(cycle);
        }
    }
    None
}

fn check_stray_attributes(parsed: &ParsedStack, diagnostics: &mut Vec<Diagnostic>) {
    for attribute in parsed.body.attributes() {
        diagnostics.push(Diagnostic::error(
            "top-level-attribute",
            format!(
                "`{}` is assigned at the top level; an OpenTofu module has no top-level attributes, did you mean a `locals` block?",
                attribute.key()
            ),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{parse::parse_stack, ComposeConfig, SourceFile};
    use pretty_assertions::assert_eq;

    fn diagnose(contents: &str) -> Vec<Diagnostic> {
        let parsed = parse_stack(
            &[SourceFile::new("main.tf", contents)],
            &ComposeConfig::default(),
        )
        .expect("parses");
        validate(&parsed)
    }

    fn codes(contents: &str) -> Vec<String> {
        diagnose(contents).into_iter().map(|d| d.code).collect()
    }

    const VALID: &str = r#"
variable "name" { type = string }

module "bucket" {
  source      = "infraweave::dev/s3bucket"
  version     = "0.1.3"
  bucket_name = "${var.name}-assets"
}

module "queue" {
  source           = "infraweave::dev/sqsqueue"
  version          = "1.0.0"
  notification_arn = module.bucket.bucket_arn
}

output "bucket_arn" { value = module.bucket.bucket_arn }
"#;

    #[test]
    fn a_well_formed_stack_is_clean() {
        assert_eq!(codes(VALID), Vec::<String>::new());
        assert!(!has_errors(&diagnose(VALID)));
    }

    #[test]
    fn rejects_a_backend() {
        assert_eq!(
            codes("terraform {\n  backend \"s3\" {\n    bucket = \"b\"\n  }\n}\n"),
            vec!["backend-not-allowed"]
        );
    }

    #[test]
    fn rejects_a_cloud_block() {
        assert_eq!(
            codes("terraform {\n  cloud {\n    organization = \"o\"\n  }\n}\n"),
            vec!["cloud-backend-not-allowed"]
        );
    }

    #[test]
    fn rejects_provider_configuration() {
        let diagnostics = diagnose(r#"provider "aws" { region = "us-west-2" }"#);
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].code, "provider-config-not-allowed");
        assert!(diagnostics[0].message.contains("\"aws\""));
    }

    #[test]
    fn rejects_remote_state() {
        assert_eq!(
            codes(r#"data "terraform_remote_state" "other" { backend = "s3" }"#),
            vec!["remote-state-not-allowed"]
        );
    }

    #[test]
    fn rejects_provisioners_nested_in_a_resource() {
        assert_eq!(
            codes(
                "resource \"null_resource\" \"r\" {\n  provisioner \"local-exec\" {\n    command = \"echo\"\n  }\n}\n"
            ),
            vec!["provisioner-not-allowed"]
        );
    }

    #[test]
    fn warns_about_hand_written_required_providers() {
        let diagnostics =
            diagnose("terraform {\n  required_providers {\n    aws = { source = \"hashicorp/aws\" }\n  }\n}\n");
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].severity, Severity::Warning);
        assert!(!has_errors(&diagnostics));
    }

    #[test]
    fn rejects_a_foreign_module_source() {
        let diagnostics = diagnose(r#"module "a" { source = "git::https://example.com/a.git" }"#);
        assert_eq!(diagnostics[0].code, "foreign-module-source");
        assert_eq!(diagnostics[0].block.as_deref(), Some("module \"a\""));
        assert_eq!(diagnostics[0].file.as_deref(), Some("main.tf"));
    }

    #[test]
    fn an_unconfigured_registry_host_says_how_to_configure_it() {
        let diagnostics =
            diagnose(r#"module "a" { source = "registry.acme.com/dev/s3bucket/aws" }"#);
        assert_eq!(diagnostics[0].code, "foreign-module-source");
        let message = &diagnostics[0].message;
        assert!(
            message.contains("looks like a module registry source"),
            "{message}"
        );
        assert!(message.contains("registry.acme.com"), "{message}");
        assert!(message.contains("INFRAWEAVE_REGISTRY_HOSTS"), "{message}");
        assert!(message.contains("none are configured"), "{message}");
    }

    #[test]
    fn a_configured_registry_host_is_listed_when_another_is_used() {
        let parsed = parse_stack(
            &[SourceFile::new(
                "main.tf",
                r#"module "a" { source = "registry.other.com/dev/s3bucket/aws" }"#,
            )],
            &ComposeConfig::with_registry_hosts(["registry.acme.com"]),
        )
        .expect("parses");
        let diagnostics = validate(&parsed);
        assert!(
            diagnostics[0]
                .message
                .contains("configured: registry.acme.com"),
            "{}",
            diagnostics[0].message
        );
    }

    #[test]
    fn a_non_registry_source_keeps_the_general_message() {
        let diagnostics = diagnose(r#"module "a" { source = "git::https://example.com/a.git" }"#);
        assert!(
            !diagnostics[0].message.contains("INFRAWEAVE_REGISTRY_HOSTS"),
            "{}",
            diagnostics[0].message
        );
        assert!(
            diagnostics[0].message.contains("vendored"),
            "{}",
            diagnostics[0].message
        );
    }

    #[test]
    fn allows_a_local_module_source() {
        assert_eq!(
            codes(r#"module "a" { source = "./vendored" }"#),
            Vec::<String>::new()
        );
    }

    #[test]
    fn rejects_count_and_for_each_together() {
        assert_eq!(
            codes(
                "module \"a\" {\n  source   = \"./a\"\n  count    = 1\n  for_each = toset([])\n}\n"
            ),
            vec!["count-and-for-each"]
        );
    }

    #[test]
    fn a_typo_in_for_each_is_reported() {
        let diagnostics = diagnose(
            r#"
variable "clusters" {
  type = set(string)
}

module "eks" {
  source   = "infraweave::dev/eks/1.0.0"
  for_each = toset(var.clusters2)
}
"#,
        );
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].code, "unknown-variable-reference");
        assert!(
            diagnostics[0].message.starts_with("`for_each`"),
            "{}",
            diagnostics[0].message
        );
        assert_eq!(diagnostics[0].block.as_deref(), Some("module \"eks\""));
    }

    #[test]
    fn a_module_may_be_repeated() {
        assert_eq!(
            codes("module \"a\" {\n  source = \"infraweave::dev/m/1.0.0\"\n  count  = 2\n}\n"),
            Vec::<String>::new()
        );
        assert_eq!(
            codes(
                "module \"a\" {\n  source   = \"infraweave::dev/m/1.0.0\"\n  for_each = toset([])\n}\n"
            ),
            Vec::<String>::new()
        );
    }

    #[test]
    fn an_indexed_reference_to_a_repeated_module_resolves() {
        assert_eq!(
            codes(
                r#"
module "a" {
  source   = "infraweave::dev/m/1.0.0"
  for_each = toset(["eu"])
}

output "ids" {
  value = module.a["eu"].id
}
"#
            ),
            Vec::<String>::new()
        );
    }

    #[test]
    fn allows_count_on_a_local_module() {
        assert_eq!(
            codes("module \"a\" {\n  source = \"./a\"\n  count  = 2\n}\n"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn requires_a_version_for_published_modules() {
        assert_eq!(
            codes(r#"module "a" { source = "infraweave::dev/s3bucket" }"#),
            vec!["missing-version"]
        );
    }

    #[test]
    fn rejects_a_version_given_twice() {
        assert_eq!(
            codes("module \"a\" {\n  source  = \"infraweave::dev/m/1.0.0\"\n  version = \"2.0.0\"\n}\n"),
            vec!["conflicting-version"]
        );
    }

    #[test]
    fn rejects_a_version_on_a_local_source() {
        assert_eq!(
            codes("module \"a\" {\n  source  = \"./a\"\n  version = \"1.0.0\"\n}\n"),
            vec!["version-on-local-source"]
        );
    }

    #[test]
    fn an_oci_source_is_pinned_in_its_address_not_by_version() {
        assert_eq!(
            codes(
                r#"
module "site" {
  source  = "oci://registry.acme.example/modules/static-site"
  version = "1.2.0"
}
"#
            ),
            vec!["version-on-oci-source"]
        );
        assert!(codes(
            r#"module "site" { source = "oci://registry.acme.example/modules/static-site?tag=1.2.0" }"#
        )
        .is_empty());
    }

    #[test]
    fn reports_duplicate_declarations() {
        assert_eq!(
            codes(
                r#"
module "a" { source = "./x" }
module "a" { source = "./y" }
variable "v" {}
variable "v" {}
output "o" { value = 1 }
output "o" { value = 2 }
"#
            ),
            vec!["duplicate-module", "duplicate-variable", "duplicate-output"]
        );
    }

    #[test]
    fn reports_unknown_references() {
        let diagnostics = diagnose(
            "module \"a\" {\n  source = \"./a\"\n  x = module.nope.id\n  y = var.nope\n  z = local.nope\n}\n",
        );
        assert_eq!(
            diagnostics
                .iter()
                .map(|d| d.code.as_str())
                .collect::<Vec<_>>(),
            vec![
                "unknown-module-reference",
                "unknown-variable-reference",
                "unknown-local-reference"
            ]
        );
        assert!(diagnostics[0].message.contains("input `x`"));
    }

    #[test]
    fn accepts_references_to_declared_locals_and_data() {
        assert_eq!(
            codes(
                r#"
locals { prefix = "p" }
data "aws_region" "current" {}
module "a" {
  source = "./a"
  x = local.prefix
  y = data.aws_region.current.name
}
"#
            ),
            Vec::<String>::new()
        );
    }

    #[test]
    fn reports_an_unknown_module_in_depends_on() {
        assert_eq!(
            codes("module \"a\" {\n  source     = \"./a\"\n  depends_on = [module.nope]\n}\n"),
            vec!["unknown-module-reference"]
        );
    }

    #[test]
    fn reports_a_self_reference() {
        assert_eq!(
            codes("module \"a\" {\n  source = \"./a\"\n  x = module.a.id\n}\n"),
            vec!["self-reference"]
        );
    }

    #[test]
    fn reports_a_dependency_cycle() {
        let diagnostics = diagnose(
            r#"
module "a" {
  source = "./a"
  x = module.b.id
}
module "b" {
  source = "./b"
  x = module.c.id
}
module "c" {
  source = "./c"
  x = module.a.id
}
"#,
        );
        let cycle = diagnostics
            .iter()
            .find(|d| d.code == "dependency-cycle")
            .expect("cycle reported");
        assert_eq!(
            cycle.message,
            "these modules depend on each other in a cycle: a -> b -> c -> a"
        );
    }

    #[test]
    fn a_diamond_is_not_a_cycle() {
        assert_eq!(
            codes(
                r#"
module "a" { source = "./a" }
module "b" {
  source = "./b"
  x = module.a.id
}
module "c" {
  source = "./c"
  x = module.a.id
}
module "d" {
  source = "./d"
  x = module.b.id
  y = module.c.id
}
"#
            ),
            Vec::<String>::new()
        );
    }

    #[test]
    fn a_resource_extending_a_module_is_valid() {
        assert_eq!(
            codes(
                r#"
variable "days" {
  type = number
}

module "bucket" {
  source  = "infraweave::stable/s3bucket"
  version = "1.2.0"
}

resource "aws_s3_bucket_lifecycle_configuration" "expire" {
  bucket = module.bucket.bucket_id

  rule {
    id     = "expire"
    status = "Enabled"

    expiration {
      days = var.days
    }
  }
}
"#
            ),
            Vec::<String>::new()
        );
    }

    #[test]
    fn catches_a_typo_in_a_reference_made_from_a_resource() {
        let diagnostics = diagnose(
            r#"
module "bucket" {
  source  = "infraweave::stable/s3bucket"
  version = "1.2.0"
}

resource "aws_s3_bucket_lifecycle_configuration" "expire" {
  bucket = module.bukcet.bucket_id
}
"#,
        );
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].code, "unknown-module-reference");
        assert_eq!(
            diagnostics[0].block.as_deref(),
            Some("resource \"aws_s3_bucket_lifecycle_configuration\" \"expire\"")
        );
    }

    #[test]
    fn catches_a_reference_to_a_resource_that_is_not_declared() {
        assert_eq!(
            codes(
                r#"
module "bucket" {
  source     = "infraweave::stable/s3bucket"
  version    = "1.2.0"
  kms_key_id = aws_kms_key.missing.arn
}
"#
            ),
            vec!["unknown-resource-reference"]
        );
    }

    #[test]
    fn a_module_may_consume_a_resource_the_stack_declares() {
        assert_eq!(
            codes(
                r#"
resource "aws_kms_key" "k" {
}

module "bucket" {
  source     = "infraweave::stable/s3bucket"
  version    = "1.2.0"
  kms_key_id = aws_kms_key.k.arn
}
"#
            ),
            Vec::<String>::new()
        );
    }

    #[test]
    fn catches_a_typo_in_a_local() {
        assert_eq!(
            codes(
                r#"
variable "name" {
  type = string
}

locals {
  prefix = "${var.nmae}-app"
}
"#
            ),
            vec!["unknown-variable-reference"]
        );
    }

    #[test]
    fn reports_a_stray_top_level_attribute() {
        assert_eq!(
            codes("region = \"us-west-2\"\n"),
            vec!["top-level-attribute"]
        );
    }

    #[test]
    fn reports_an_unknown_reference_in_an_output() {
        let diagnostics = diagnose(r#"output "o" { value = module.nope.id }"#);
        assert_eq!(diagnostics[0].code, "unknown-module-reference");
        assert_eq!(diagnostics[0].block.as_deref(), Some("output \"o\""));
    }

    #[test]
    fn a_string_cannot_be_looped_over() {
        let found = codes(
            r#"
variable "name" { type = string }

module "bucket" {
  source   = "infraweave::dev/s3bucket"
  version  = "0.1.3"
  for_each = var.name
}
"#,
        );
        assert_eq!(found, vec!["for-each-not-a-collection".to_string()]);
    }

    #[test]
    fn a_list_in_for_each_is_reported_before_opentofu_would() {
        let found = codes(
            r#"
variable "clusters" { type = list(string) }

module "bucket" {
  source   = "infraweave::dev/s3bucket"
  version  = "0.1.3"
  for_each = var.clusters
}
"#,
        );
        assert_eq!(found, vec!["for-each-needs-a-set".to_string()]);
    }

    #[test]
    fn wrapping_the_same_list_in_toset_is_clean() {
        assert_eq!(
            codes(
                r#"
variable "clusters" { type = list(string) }

module "bucket" {
  source      = "infraweave::dev/s3bucket"
  version     = "0.1.3"
  for_each    = toset(var.clusters)
  bucket_name = each.value
}
"#
            ),
            Vec::<String>::new()
        );
    }

    #[test]
    fn each_only_exists_inside_a_repeated_module() {
        let found = codes(
            r#"
module "bucket" {
  source      = "infraweave::dev/s3bucket"
  version     = "0.1.3"
  bucket_name = each.value
}
"#,
        );
        assert_eq!(found, vec!["repeat-binding-not-in-scope".to_string()]);
    }

    #[test]
    fn count_index_needs_a_count() {
        // `count.index` under a `for_each` is bound to nothing at all.
        let found = codes(
            r#"
module "bucket" {
  source      = "infraweave::dev/s3bucket"
  version     = "0.1.3"
  for_each    = toset(["a"])
  bucket_name = "b-${count.index}"
}
"#,
        );
        assert_eq!(found, vec!["repeat-binding-not-in-scope".to_string()]);
    }

    #[test]
    fn an_output_of_a_repeated_module_has_to_name_an_instance() {
        let found = codes(
            r#"
module "bucket" {
  source   = "infraweave::dev/s3bucket"
  version  = "0.1.3"
  for_each = toset(["a", "b"])
}

module "queue" {
  source           = "infraweave::dev/sqsqueue"
  version          = "0.2.0"
  notification_arn = module.bucket.bucket_arn
}
"#,
        );
        assert_eq!(found, vec!["repeated-module-needs-an-instance".to_string()]);
    }

    #[test]
    fn naming_an_instance_of_a_repeated_module_is_fine() {
        for reference in [
            r#"module.bucket["a"].bucket_arn"#,
            r#"join(",", [for b in module.bucket : b.bucket_arn])"#,
            r#"module.bucket["a"]"#,
        ] {
            assert_eq!(
                codes(&format!(
                    r#"
module "bucket" {{
  source   = "infraweave::dev/s3bucket"
  version  = "0.1.3"
  for_each = toset(["a", "b"])
}}

module "queue" {{
  source           = "infraweave::dev/sqsqueue"
  version          = "0.2.0"
  notification_arn = {reference}
}}
"#
                )),
                Vec::<String>::new(),
                "for {reference}"
            );
        }
    }

    #[test]
    fn a_stack_output_reading_a_repeated_module_is_caught_too() {
        let found = codes(
            r#"
module "bucket" {
  source   = "infraweave::dev/s3bucket"
  version  = "0.1.3"
  count    = 2
}

output "arn" {
  value = module.bucket.bucket_arn
}
"#,
        );
        assert_eq!(found, vec!["repeated-module-needs-an-instance".to_string()]);
    }

    #[test]
    fn a_module_that_is_not_repeated_is_referenced_plainly() {
        assert_eq!(
            codes(
                r#"
module "bucket" {
  source  = "infraweave::dev/s3bucket"
  version = "0.1.3"
}

output "arn" {
  value = module.bucket.bucket_arn
}
"#
            ),
            Vec::<String>::new()
        );
    }
}
