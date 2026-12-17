//! Turns a parsed stack plus resolved module versions into a root module: InfraWeave sources
//! point at the vendored directories and `version` is dropped; nothing else is touched.

use std::collections::{BTreeMap, BTreeSet};

use hcl::{Attribute, Block, Body, Expression, Structure};
use serde::{Deserialize, Serialize};

use crate::{
    graph::Graph,
    interface::{self, ExposedInput, GeneratedInterface, ReturnedOutput, StackInterface},
    parse::{ModuleCall, ParsedStack},
    refs::Reference,
    types::{self, Type, TypeEnv},
    validate::{self, Diagnostic, Severity},
};

/// One input of a published module, as recorded in the catalog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleVariable {
    pub name: String,
    pub required: bool,
    /// The declared HCL type as published (e.g. `list(string)`), kept unparsed so constructors
    /// this crate does not model survive the JSON round trip.
    #[serde(default)]
    pub variable_type: Option<String>,
    /// The module's own default, as published; `None` when it declares none.
    #[serde(default)]
    pub default: Option<serde_json::Value>,
    #[serde(default = "default_true")]
    pub nullable: bool,
    #[serde(default)]
    pub sensitive: bool,
    #[serde(default)]
    pub description: String,
}

fn default_true() -> bool {
    true
}

impl ModuleVariable {
    pub fn required(name: impl Into<String>) -> Self {
        ModuleVariable {
            name: name.into(),
            required: true,
            variable_type: None,
            default: None,
            nullable: true,
            sensitive: false,
            description: String::new(),
        }
    }

    pub fn optional(name: impl Into<String>) -> Self {
        ModuleVariable {
            name: name.into(),
            required: false,
            variable_type: None,
            default: None,
            nullable: true,
            sensitive: false,
            description: String::new(),
        }
    }

    pub fn with_default(mut self, default: serde_json::Value) -> Self {
        self.default = Some(default);
        self
    }

    pub fn of_type(mut self, declared: impl Into<String>) -> Self {
        self.variable_type = Some(declared.into());
        self
    }
}

/// Whether a published artifact is a plain module or a stack. A module's zip holds a child module;
/// a stack's zip *is* a root module and has to be adapted before it can be nested.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModuleKind {
    #[default]
    Module,
    Stack,
}

/// A [`crate::ModuleCall`] after the caller has consulted the catalog; this crate never does.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ResolvedModule {
    #[serde(default)]
    pub kind: ModuleKind,
    /// Lowercase catalog id, e.g. `s3bucket`.
    pub module: String,
    /// The module's declared name, e.g. `S3Bucket`; its code unpacks into a directory of this name.
    pub module_name: String,
    pub track: String,
    /// The concrete version chosen, e.g. `0.1.3-dev`.
    pub version: String,
    pub variables: Vec<ModuleVariable>,
    pub outputs: Vec<String>,
    /// Names of the published providers this module needs.
    pub providers: Vec<String>,
    /// `INFRAWEAVE_` variables the artifact declares. The runner sets them only on the root, so a
    /// call must pass them down or the callee silently gets empty strings.
    #[serde(default)]
    pub environment_variables: Vec<String>,
    #[serde(default)]
    pub output_details: BTreeMap<String, OutputDetail>,
    /// The vendored copy's path relative to the root when it is not `./<module_name>-<version>`;
    /// OCI packages are stored by digest (see [`crate::OciSource::vendor_path`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor_path: Option<String>,
}

/// What the catalog records about an output beyond its name.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputDetail {
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub sensitive: Option<bool>,
}

impl ResolvedModule {
    pub fn vendor_dir(&self) -> String {
        self.vendor_path
            .clone()
            .unwrap_or_else(|| format!("./{}-{}", self.module_name, self.version))
    }

    pub fn is_stack(&self) -> bool {
        self.kind == ModuleKind::Stack
    }
}

#[derive(Debug, Clone)]
pub struct Composition {
    /// The user's HCL with module sources rewritten to the vendored directories.
    pub root_body: Body,
    pub graph: Graph,
    /// Publishing must refuse on any [`Severity::Error`].
    pub diagnostics: Vec<Diagnostic>,
    /// Published providers needed by the modules in this stack, sorted.
    pub providers: Vec<String>,
    pub interface: StackInterface,
    /// With [`StackInterface::Modules`], the module inputs deployments can set.
    pub exposed_inputs: Vec<ExposedInput>,
    /// With [`StackInterface::Modules`], the module outputs handed back.
    pub returned_outputs: Vec<ReturnedOutput>,
}

impl Composition {
    pub fn has_errors(&self) -> bool {
        validate::has_errors(&self.diagnostics)
    }

    pub fn render(&self) -> Result<String, ComposeError> {
        hcl::format::to_string(&self.root_body).map_err(|e| ComposeError::Render {
            message: e.to_string(),
        })
    }

    pub fn error_report(&self) -> String {
        self.diagnostics
            .iter()
            .filter(|d| d.severity == Severity::Error)
            .map(|d| {
                let location = match (&d.file, &d.block) {
                    (Some(file), Some(block)) => format!("{file}: {block}: "),
                    (Some(file), None) => format!("{file}: "),
                    (None, Some(block)) => format!("{block}: "),
                    (None, None) => String::new(),
                };
                format!("  [{}] {location}{}", d.code, d.message)
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// A stack that cannot be composed at all, as opposed to one with problems to report.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ComposeError {
    #[error("module \"{name}\" was never resolved; the caller must resolve every InfraWeave module call before composing")]
    Unresolved { name: String },
    #[error("failed to render the composed root module: {message}")]
    Render { message: String },
}

/// Returns `Err` only when the inputs are inconsistent with each other; problems with the stack
/// itself come back as diagnostics so a caller can show all of them at once.
pub fn compose(
    parsed: &ParsedStack,
    resolved: &BTreeMap<String, ResolvedModule>,
) -> Result<Composition, ComposeError> {
    compose_with(parsed, resolved, StackInterface::Declared)
}

/// With [`StackInterface::Modules`] the root module also exposes its modules' inputs and returns
/// their outputs, as a claims stack does (see [`crate::interface`]).
pub fn compose_with(
    parsed: &ParsedStack,
    resolved: &BTreeMap<String, ResolvedModule>,
    interface: StackInterface,
) -> Result<Composition, ComposeError> {
    let mut diagnostics = validate::validate(parsed);

    for call in &parsed.module_calls {
        if call.infraweave_source().is_some() && !resolved.contains_key(&call.name) {
            // A stack that failed validation may have unresolved calls.
            if validate::has_errors(&diagnostics) {
                continue;
            }
            return Err(ComposeError::Unresolved {
                name: call.name.clone(),
            });
        }
    }

    let generated = match interface {
        StackInterface::Declared => GeneratedInterface::default(),
        StackInterface::Modules => interface::generated_interface(parsed, resolved),
    };
    if interface == StackInterface::Modules {
        // A generated input is declared, so a value reading it (as a claim placeholder can read
        // another claim's input) is not a typo.
        let names: Vec<String> = generated
            .inputs
            .iter()
            .map(|input| format!("`var.{}`, but", input.variable))
            .collect();
        diagnostics.retain(|diagnostic| {
            diagnostic.code != "unknown-variable-reference"
                || !names.iter().any(|name| diagnostic.message.contains(name))
        });
    }

    check_module_inputs(parsed, resolved, interface, &mut diagnostics);
    check_module_outputs(parsed, resolved, &mut diagnostics);
    diagnostics.extend(generated.diagnostics.iter().cloned());

    let providers: BTreeSet<String> = resolved
        .values()
        .flat_map(|r| r.providers.iter().cloned())
        .collect();

    Ok(Composition {
        root_body: interface::apply(
            &rewrite_sources(&parsed.body, resolved, interface),
            &generated,
        ),
        graph: Graph::build(parsed, resolved),
        diagnostics,
        providers: providers.into_iter().collect(),
        interface,
        exposed_inputs: generated.inputs,
        returned_outputs: generated.outputs,
    })
}

/// Catches misspelled and omitted arguments before the runner spends minutes reaching
/// `tofu validate`.
fn check_module_inputs(
    parsed: &ParsedStack,
    resolved: &BTreeMap<String, ResolvedModule>,
    interface: StackInterface,
    diagnostics: &mut Vec<Diagnostic>,
) {
    for call in &parsed.module_calls {
        let Some(resolution) = resolved.get(&call.name) else {
            continue;
        };

        let known: BTreeSet<&str> = resolution
            .variables
            .iter()
            .map(|v| v.name.as_str())
            .collect();
        let given: BTreeSet<&str> = call.inputs.iter().map(|i| i.name.as_str()).collect();

        let env = call_env(parsed, call);
        for input in &call.inputs {
            if !known.contains(input.name.as_str()) {
                diagnostics.push(unknown_input(call, resolution, &input.name, &known));
                continue;
            }
            if let Some(mismatch) = type_mismatch(call, resolution, input, &env) {
                diagnostics.push(mismatch);
            }
        }

        // With the modules' interface, an input left open is the stack's input, not a missing one.
        if interface == StackInterface::Modules {
            continue;
        }
        for variable in resolution.variables.iter().filter(|v| v.required) {
            if !given.contains(variable.name.as_str()) {
                diagnostics.push(Diagnostic {
                    severity: Severity::Error,
                    code: "missing-required-input".to_string(),
                    message: format!(
                        "`{}` is required by {}@{} but was not given",
                        variable.name, resolution.module, resolution.version
                    ),
                    file: Some(call.file.clone()),
                    block: Some(format!("module \"{}\"", call.name)),
                });
            }
        }
    }
}

/// The scope an argument of `call` is evaluated in: a repeated module binds `each` or `count`, so
/// `each.value` has the type of one element, not of the collection.
fn call_env(parsed: &ParsedStack, call: &ModuleCall) -> TypeEnv {
    let env = parsed.type_env();
    match (call.meta.repeat_kind(), &call.meta.repeat_expr) {
        (Some("for_each"), Some(expr)) => env.with_each(&types::infer(expr, &env)),
        (Some("count"), _) => env.with_count(),
        _ => env,
    }
}

/// Reports only mismatches OpenTofu would refuse. `any` and objects merely missing attributes pass:
/// this model drops `optional(...)`, and a false error is worse than a missed one.
fn type_mismatch(
    call: &ModuleCall,
    resolution: &ResolvedModule,
    input: &crate::parse::ModuleInput,
    env: &TypeEnv,
) -> Option<Diagnostic> {
    let declared = resolution
        .variables
        .iter()
        .find(|variable| variable.name == input.name)?
        .variable_type
        .as_deref()
        .map(Type::parse)?;
    if declared.is_unknown() {
        return None;
    }

    let given = types::infer(&input.expr, env);
    if given.is_unknown() || given.convertible_to(&declared) {
        return None;
    }
    if !given.missing_attributes(&declared).is_empty() {
        return None;
    }

    Some(Diagnostic {
        severity: Severity::Error,
        code: "input-type-mismatch".to_string(),
        message: format!(
            "`{}` of {}@{} is declared `{declared}`, but this is `{given}`",
            input.name, resolution.module, resolution.version
        ),
        file: Some(call.file.clone()),
        block: Some(format!("module \"{}\"", call.name)),
    })
}

fn unknown_input(
    call: &crate::parse::ModuleCall,
    resolution: &ResolvedModule,
    name: &str,
    known: &BTreeSet<&str>,
) -> Diagnostic {
    let mut message = format!(
        "`{name}` is not an input of {}@{}",
        resolution.module, resolution.version
    );
    if let Some(suggestion) = closest(name, known) {
        message.push_str(&format!("; did you mean `{suggestion}`?"));
    }
    Diagnostic {
        severity: Severity::Error,
        code: "unknown-module-input".to_string(),
        message,
        file: Some(call.file.clone()),
        block: Some(format!("module \"{}\"", call.name)),
    }
}

fn check_module_outputs(
    parsed: &ParsedStack,
    resolved: &BTreeMap<String, ResolvedModule>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let mut check = |reference: &Reference, file: &str, block: String, context: Option<&str>| {
        let Reference::Module {
            name,
            attr: Some(attr),
        } = reference
        else {
            return;
        };
        let Some(resolution) = resolved.get(name) else {
            return;
        };
        if resolution.outputs.iter().any(|o| o == attr) {
            return;
        }

        let known: BTreeSet<&str> = resolution.outputs.iter().map(String::as_str).collect();
        let mut message = match context {
            Some(input) => format!("input `{input}` reads `module.{name}.{attr}`, but "),
            None => format!("reads `module.{name}.{attr}`, but "),
        };
        message.push_str(&format!(
            "{}@{} has no output `{attr}`",
            resolution.module, resolution.version
        ));
        if let Some(suggestion) = closest(attr, &known) {
            message.push_str(&format!("; did you mean `{suggestion}`?"));
        }

        diagnostics.push(Diagnostic {
            severity: Severity::Error,
            code: "unknown-module-output".to_string(),
            message,
            file: Some(file.to_string()),
            block: Some(block),
        });
    };

    for call in &parsed.module_calls {
        for input in &call.inputs {
            for reference in &input.references {
                check(
                    reference,
                    &call.file,
                    format!("module \"{}\"", call.name),
                    Some(&input.name),
                );
            }
        }
    }

    for output in &parsed.outputs {
        for reference in &output.references {
            check(
                reference,
                &output.file,
                format!("output \"{}\"", output.name),
                None,
            );
        }
    }

    for local in &parsed.locals {
        for reference in &local.references {
            check(
                reference,
                &local.file,
                format!("local `{}`", local.name),
                None,
            );
        }
    }

    // Resources and data sources read module outputs too.
    for other in &parsed.other {
        let label = if other.labels.is_empty() {
            other.identifier.clone()
        } else {
            format!(
                "{} {}",
                other.identifier,
                other
                    .labels
                    .iter()
                    .map(|l| format!("\"{l}\""))
                    .collect::<Vec<_>>()
                    .join(" ")
            )
        };
        for reference in &other.references {
            check(reference, &other.file, label.clone(), None);
        }
    }
}

/// The closest candidate within a third of `name`'s length, so unrelated names are never offered.
fn closest<'a>(name: &str, candidates: &BTreeSet<&'a str>) -> Option<&'a str> {
    let budget = (name.chars().count() / 3).max(1);
    candidates
        .iter()
        .map(|candidate| (edit_distance(name, candidate), *candidate))
        .filter(|(distance, _)| *distance <= budget)
        .min_by_key(|(distance, candidate)| (*distance, candidate.len()))
        .map(|(_, candidate)| candidate)
}

/// Levenshtein distance, two rows at a time.
fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.is_empty() {
        return b.len();
    }

    let mut previous: Vec<usize> = (0..=a.len()).collect();
    let mut current = vec![0; a.len() + 1];

    for (j, bc) in b.iter().enumerate() {
        current[0] = j + 1;
        for (i, ac) in a.iter().enumerate() {
            let substitution = previous[i] + usize::from(ac != bc);
            current[i + 1] = substitution.min(previous[i + 1] + 1).min(current[i] + 1);
        }
        std::mem::swap(&mut previous, &mut current);
    }

    previous[a.len()]
}

fn rewrite_sources(
    body: &Body,
    resolved: &BTreeMap<String, ResolvedModule>,
    interface: StackInterface,
) -> Body {
    let structures = body.iter().map(|structure| match structure {
        Structure::Block(block) if block.identifier() == "module" => match block.labels() {
            [label] => match resolved.get(label.as_str()) {
                Some(resolution) => Structure::Block(vendor(block, resolution, interface)),
                None => structure.clone(),
            },
            _ => structure.clone(),
        },
        _ => structure.clone(),
    });

    Body::builder().add_structures(structures).build()
}

fn vendor(block: &Block, resolution: &ResolvedModule, interface: StackInterface) -> Block {
    let mut builder = Block::builder(block.identifier.clone()).add_labels(block.labels.clone());
    let already_set: BTreeSet<&str> = block
        .body()
        .attributes()
        .map(|attribute| attribute.key())
        .collect();

    for structure in block.body().iter() {
        match structure {
            Structure::Attribute(attribute) if attribute.key() == "source" => {
                builder = builder.add_attribute(Attribute::new(
                    "source",
                    Expression::String(resolution.vendor_dir()),
                ));
            }
            // A local path takes no version; leaving it would fail `tofu init`.
            Structure::Attribute(attribute) if attribute.key() == "version" => {}
            other => builder = builder.add_structure(other.clone()),
        }
    }

    // The runner sets these on the root only; passing them down keeps deployment id, track and
    // drift metadata correct. A stack with its claims' interface passes none, as claims stacks do.
    let platform_values: &[String] = match interface {
        StackInterface::Declared => &resolution.environment_variables,
        StackInterface::Modules => &[],
    };
    for name in platform_values {
        if already_set.contains(name.as_str()) {
            continue;
        }
        builder = builder.add_attribute(Attribute::new(
            name.clone(),
            Expression::from(
                hcl::expr::Traversal::builder(hcl::expr::Variable::new("var").unwrap())
                    .attr(name.clone())
                    .build(),
            ),
        ));
    }

    builder.build()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{parse::parse_stack, ComposeConfig, SourceFile};
    use pretty_assertions::assert_eq;

    fn parse(contents: &str) -> ParsedStack {
        parse_stack(
            &[SourceFile::new("main.tf", contents)],
            &ComposeConfig::default(),
        )
        .expect("parses")
    }

    fn bucket() -> ResolvedModule {
        ResolvedModule {
            vendor_path: None,
            kind: ModuleKind::Module,
            environment_variables: vec![],
            output_details: Default::default(),
            module: "s3bucket".to_string(),
            module_name: "S3Bucket".to_string(),
            track: "dev".to_string(),
            version: "0.1.3-dev".to_string(),
            variables: vec![
                ModuleVariable::required("bucket_name").of_type("string"),
                ModuleVariable::optional("tags").of_type("map(string)"),
            ],
            outputs: vec!["bucket_arn".to_string()],
            providers: vec!["aws-6".to_string()],
        }
    }

    fn queue() -> ResolvedModule {
        ResolvedModule {
            vendor_path: None,
            kind: ModuleKind::Module,
            environment_variables: vec![],
            output_details: Default::default(),
            module: "sqsqueue".to_string(),
            module_name: "SqsQueue".to_string(),
            track: "dev".to_string(),
            version: "1.0.0-dev".to_string(),
            variables: vec![ModuleVariable::optional("notification_arn")],
            outputs: vec!["queue_url".to_string()],
            providers: vec!["aws-6".to_string()],
        }
    }

    fn resolved(
        entries: impl IntoIterator<Item = (&'static str, ResolvedModule)>,
    ) -> BTreeMap<String, ResolvedModule> {
        entries
            .into_iter()
            .map(|(name, module)| (name.to_string(), module))
            .collect()
    }

    const STACK: &str = r#"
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

output "arn" { value = module.bucket.bucket_arn }
"#;

    fn compose_stack(contents: &str) -> Composition {
        compose(
            &parse(contents),
            &resolved([("bucket", bucket()), ("queue", queue())]),
        )
        .expect("composes")
    }

    #[test]
    fn rewrites_sources_to_the_vendored_directories() {
        let composition = compose_stack(STACK);
        let rendered = hcl::format::to_string(&composition.root_body).expect("formats");

        assert!(
            rendered.contains(r#"source = "./S3Bucket-0.1.3-dev""#),
            "{rendered}"
        );
        assert!(
            rendered.contains(r#"source = "./SqsQueue-1.0.0-dev""#),
            "{rendered}"
        );
        assert!(!rendered.contains("version ="), "{rendered}");
    }

    #[test]
    fn leaves_everything_else_untouched() {
        let composition = compose_stack(STACK);
        let rendered = hcl::format::to_string(&composition.root_body).expect("formats");

        assert!(
            rendered.contains(r#"bucket_name = "${var.name}-assets""#),
            "{rendered}"
        );
        assert!(
            rendered.contains("notification_arn = module.bucket.bucket_arn"),
            "{rendered}"
        );
        assert!(rendered.contains(r#"variable "name""#), "{rendered}");
        assert!(rendered.contains(r#"output "arn""#), "{rendered}");
    }

    #[test]
    fn a_local_module_source_is_left_alone() {
        let composition = compose(
            &parse(r#"module "a" { source = "./helper" }"#),
            &BTreeMap::new(),
        )
        .expect("composes");
        let rendered = hcl::format::to_string(&composition.root_body).expect("formats");
        assert!(rendered.contains(r#"source = "./helper""#), "{rendered}");
    }

    #[test]
    fn render_produces_parseable_opentofu() {
        let rendered = compose_stack(STACK).render().expect("renders");
        assert!(
            rendered.contains(r#"source = "./S3Bucket-0.1.3-dev""#),
            "{rendered}"
        );
        hcl::parse(&rendered).expect("rendered output is valid HCL");
    }

    #[test]
    fn a_clean_stack_produces_no_diagnostics() {
        let composition = compose_stack(STACK);
        assert_eq!(composition.diagnostics, vec![]);
        assert!(!composition.has_errors());
    }

    #[test]
    fn collects_the_providers_the_modules_need() {
        assert_eq!(compose_stack(STACK).providers, vec!["aws-6".to_string()]);
    }

    #[test]
    fn catches_an_input_that_does_not_exist_and_suggests_the_real_one() {
        let composition = compose(
            &parse(
                r#"module "bucket" {
  source      = "infraweave::dev/s3bucket/0.1.3"
  bucket_nmae = "typo"
}"#,
            ),
            &resolved([("bucket", bucket())]),
        )
        .expect("composes");

        let diagnostic = composition
            .diagnostics
            .iter()
            .find(|d| d.code == "unknown-module-input")
            .expect("reported");
        assert_eq!(
            diagnostic.message,
            "`bucket_nmae` is not an input of s3bucket@0.1.3-dev; did you mean `bucket_name`?"
        );
        assert_eq!(diagnostic.block.as_deref(), Some("module \"bucket\""));
    }

    #[test]
    fn catches_a_missing_required_input() {
        let composition = compose(
            &parse(r#"module "bucket" { source = "infraweave::dev/s3bucket/0.1.3" }"#),
            &resolved([("bucket", bucket())]),
        )
        .expect("composes");

        let diagnostic = composition
            .diagnostics
            .iter()
            .find(|d| d.code == "missing-required-input")
            .expect("reported");
        assert_eq!(
            diagnostic.message,
            "`bucket_name` is required by s3bucket@0.1.3-dev but was not given"
        );
    }

    #[test]
    fn an_optional_input_may_be_omitted() {
        let composition = compose(
            &parse(r#"module "queue" { source = "infraweave::dev/sqsqueue/1.0.0" }"#),
            &resolved([("queue", queue())]),
        )
        .expect("composes");
        assert!(!composition.has_errors(), "{:?}", composition.diagnostics);
    }

    #[test]
    fn catches_a_reference_to_an_output_that_does_not_exist() {
        let composition = compose(
            &parse(
                r#"
module "bucket" {
  source      = "infraweave::dev/s3bucket/0.1.3"
  bucket_name = "b"
}
module "queue" {
  source           = "infraweave::dev/sqsqueue/1.0.0"
  notification_arn = module.bucket.bukcet_arn
}
"#,
            ),
            &resolved([("bucket", bucket()), ("queue", queue())]),
        )
        .expect("composes");

        let diagnostic = composition
            .diagnostics
            .iter()
            .find(|d| d.code == "unknown-module-output")
            .expect("reported");
        assert_eq!(
            diagnostic.message,
            "input `notification_arn` reads `module.bucket.bukcet_arn`, but s3bucket@0.1.3-dev has no output `bukcet_arn`; did you mean `bucket_arn`?"
        );
    }

    #[test]
    fn catches_an_unknown_output_referenced_from_a_stack_output() {
        let composition = compose(
            &parse(
                r#"
module "bucket" {
  source      = "infraweave::dev/s3bucket/0.1.3"
  bucket_name = "b"
}
output "o" { value = module.bucket.nope }
"#,
            ),
            &resolved([("bucket", bucket())]),
        )
        .expect("composes");

        let diagnostic = composition
            .diagnostics
            .iter()
            .find(|d| d.code == "unknown-module-output")
            .expect("reported");
        assert_eq!(diagnostic.block.as_deref(), Some("output \"o\""));
        assert!(
            !diagnostic.message.contains("did you mean"),
            "{}",
            diagnostic.message
        );
    }

    #[test]
    fn an_unresolved_module_in_an_otherwise_valid_stack_is_an_error() {
        let error = compose(
            &parse(
                r#"module "bucket" {
  source      = "infraweave::dev/s3bucket/0.1.3"
  bucket_name = "b"
}"#,
            ),
            &BTreeMap::new(),
        )
        .expect_err("cannot compose");
        assert_eq!(
            error,
            ComposeError::Unresolved {
                name: "bucket".to_string()
            }
        );
    }

    #[test]
    fn validation_errors_are_reported_rather_than_masked_by_resolution() {
        let composition = compose(
            &parse(r#"module "bucket" { source = "infraweave::dev/s3bucket" }"#),
            &BTreeMap::new(),
        )
        .expect("composes");
        assert_eq!(
            composition
                .diagnostics
                .iter()
                .map(|d| d.code.as_str())
                .collect::<Vec<_>>(),
            vec!["missing-version"]
        );
    }

    #[test]
    fn the_error_report_names_file_and_block() {
        let composition = compose(
            &parse(r#"module "bucket" { source = "infraweave::dev/s3bucket" }"#),
            &BTreeMap::new(),
        )
        .expect("composes");
        assert!(
            composition
                .error_report()
                .starts_with("  [missing-version] main.tf: module \"bucket\": "),
            "{}",
            composition.error_report()
        );
    }

    #[test]
    fn edit_distance_basics() {
        assert_eq!(edit_distance("", "abc"), 3);
        assert_eq!(edit_distance("abc", ""), 3);
        assert_eq!(edit_distance("abc", "abc"), 0);
        assert_eq!(edit_distance("bucket_nmae", "bucket_name"), 2);
    }

    #[test]
    fn suggestions_stay_within_a_sane_distance() {
        let candidates = BTreeSet::from(["bucket_name", "tags"]);
        assert_eq!(closest("bucket_nmae", &candidates), Some("bucket_name"));
        assert_eq!(closest("completely_different", &candidates), None);
    }

    /// Composes `contents` against the bucket module and returns the diagnostic codes.
    fn codes_for(contents: &str) -> Vec<String> {
        let parsed = parse(contents);
        let composition = compose(&parsed, &resolved([("bucket", bucket())])).expect("composes");
        composition
            .diagnostics
            .into_iter()
            .map(|diagnostic| diagnostic.code)
            .collect()
    }

    #[test]
    fn an_argument_of_the_wrong_shape_is_caught_against_the_published_type() {
        let found = codes_for(
            r#"
variable "names" { type = list(string) }

module "bucket" {
  source      = "infraweave::dev/s3bucket"
  version     = "0.1.3"
  bucket_name = var.names
}
"#,
        );
        assert_eq!(found, vec!["input-type-mismatch".to_string()]);
    }

    #[test]
    fn a_value_opentofu_would_convert_is_left_alone() {
        // A number is a usable string, and a literal object is a usable map.
        assert_eq!(
            codes_for(
                r#"
module "bucket" {
  source      = "infraweave::dev/s3bucket"
  version     = "0.1.3"
  bucket_name = 3
  tags        = { Environment = "prod" }
}
"#
            ),
            Vec::<String>::new()
        );
    }

    #[test]
    fn an_argument_of_a_repeated_module_is_checked_per_instance() {
        assert_eq!(
            codes_for(
                r#"
variable "names" { type = list(string) }

module "bucket" {
  source      = "infraweave::dev/s3bucket"
  version     = "0.1.3"
  for_each    = toset(var.names)
  bucket_name = each.value
}
"#
            ),
            Vec::<String>::new()
        );

        assert_eq!(
            codes_for(
                r#"
variable "names" { type = list(string) }

module "bucket" {
  source      = "infraweave::dev/s3bucket"
  version     = "0.1.3"
  for_each    = toset(var.names)
  bucket_name = var.names
}
"#
            ),
            vec!["input-type-mismatch".to_string()]
        );
    }

    #[test]
    fn an_unknown_value_is_never_a_type_error() {
        for value in [
            "var.undeclared",
            "some_unmodelled_function(1)",
            "module.other.name",
        ] {
            assert!(
                !codes_for(&format!(
                    r#"
module "bucket" {{
  source      = "infraweave::dev/s3bucket"
  version     = "0.1.3"
  bucket_name = {value}
}}
"#
                ))
                .contains(&"input-type-mismatch".to_string()),
                "{value} must not be a type error"
            );
        }
    }
}
