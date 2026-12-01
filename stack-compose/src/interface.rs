//! `interface: modules`: a stack whose inputs and outputs are its modules' (`<call>__<input>`,
//! `<call>__<output>`), as a claims stack's are, so its deployments survive the move to OpenTofu.
//! Inputs left unset or set to plain data are exposed; inputs that read something are wired in.

use std::collections::{BTreeMap, BTreeSet};

use hcl::{Attribute, Block, Body, Expression, Structure};
use heck::{ToLowerCamelCase, ToSnakeCase};
use serde::{Deserialize, Serialize};
use serde_yaml::{Mapping, Value as Yaml};

use crate::{
    claims::{authoring_mode, AuthoringMode},
    compose::ResolvedModule,
    manifest::STACK_MANIFEST,
    parse::ParsedStack,
    validate::{Diagnostic, Severity},
    SourceFile,
};

/// Where a stack's inputs and outputs come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StackInterface {
    /// The variables and outputs the stack declares, and nothing else.
    #[default]
    Declared,
    /// Those, plus every module input and output — how a claims stack behaves.
    Modules,
}

/// The `stack.yaml` field that sets it, under `spec`.
pub const INTERFACE_FIELD: &str = "interface";

impl StackInterface {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "declared" => Ok(StackInterface::Declared),
            "modules" => Ok(StackInterface::Modules),
            other => Err(format!(
                "spec.interface is \"{other}\", but it can only be \"modules\" — every module \
                 input can be set per deployment and every module output is returned, as in a \
                 stack written as claims — or \"declared\", the default."
            )),
        }
    }
}

/// A claims stack always has its modules' interface; otherwise `stack.yaml` decides, defaulting to
/// declared.
pub fn stack_interface(files: &[SourceFile]) -> Result<StackInterface, String> {
    if authoring_mode(files) == AuthoringMode::Claims {
        return Ok(StackInterface::Modules);
    }
    match files.iter().find(|file| file.name == STACK_MANIFEST) {
        Some(manifest) => declared_interface(&manifest.contents),
        None => Ok(StackInterface::Declared),
    }
}

/// A manifest that is not YAML counts as declared; the manifest check already reports it.
pub fn declared_interface(manifest: &str) -> Result<StackInterface, String> {
    let Ok(document) = serde_yaml::from_str::<Yaml>(manifest) else {
        return Ok(StackInterface::Declared);
    };
    match document
        .get("spec")
        .and_then(|spec| spec.get(INTERFACE_FIELD))
    {
        None | Some(Yaml::Null) => Ok(StackInterface::Declared),
        Some(Yaml::String(value)) => StackInterface::parse(value),
        Some(other) => Err(format!(
            "spec.interface must be \"modules\" or \"declared\", not {}.",
            serde_yaml::to_string(other).unwrap_or_default().trim()
        )),
    }
}

/// A module input a deployment can set.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExposedInput {
    /// The module block, e.g. `bucket`.
    pub call: String,
    pub input: String,
    /// The stack input it is set through: `bucket__bucket_name`.
    pub variable: String,
    /// Where a deployment claim sets it: `bucket.bucketName`.
    pub claim_path: String,
    /// The module's declared type, or `any`.
    pub variable_type: String,
    pub default: Option<serde_json::Value>,
    /// Whether that default is a value the stack sets, rather than the module's.
    pub set_by_stack: bool,
    pub nullable: bool,
    pub sensitive: bool,
    pub description: String,
}

/// A module output the stack hands back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReturnedOutput {
    pub call: String,
    pub output: String,
    /// The stack output: `bucket__bucket_arn`.
    pub name: String,
    pub description: String,
    pub sensitive: Option<bool>,
}

/// What a stack with its modules' interface exposes, and what stops it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GeneratedInterface {
    pub inputs: Vec<ExposedInput>,
    pub outputs: Vec<ReturnedOutput>,
    pub diagnostics: Vec<Diagnostic>,
}

/// Only resolved calls take part; an unresolved one is already reported.
pub fn generated_interface(
    parsed: &ParsedStack,
    resolved: &BTreeMap<String, ResolvedModule>,
) -> GeneratedInterface {
    let mut generated = GeneratedInterface::default();
    let declared_variables: BTreeSet<&str> = parsed
        .variables
        .iter()
        .map(|variable| variable.name.as_str())
        .collect();
    let declared_outputs: BTreeSet<&str> = parsed
        .outputs
        .iter()
        .map(|output| output.name.as_str())
        .collect();

    for call in &parsed.module_calls {
        let Some(module) = resolved.get(&call.name) else {
            continue;
        };
        let block = format!("module \"{}\"", call.name);

        // Deployments name the call in camelCase and the platform turns it back into snake_case;
        // a label that does not survive the round trip cannot be set.
        if call.name.contains("__") || call.name.to_lower_camel_case().to_snake_case() != call.name
        {
            generated.diagnostics.push(located(
                "interface-call-name",
                &call.file,
                &block,
                format!(
                    "`{}` cannot be part of the stack's interface: deployments set its inputs \
                     under `{}`, which does not turn back into `{}`. Use lowercase words \
                     separated by single underscores.",
                    call.name,
                    call.name.to_lower_camel_case(),
                    call.name
                ),
            ));
            continue;
        }

        for variable in &module.variables {
            if variable.name.starts_with("INFRAWEAVE_") {
                continue;
            }
            let assigned = call.inputs.iter().find(|input| input.name == variable.name);
            let own_variable = format!("var.{}__{}", call.name, variable.name);
            let (default, set_by_stack) = match assigned {
                None => (variable.default.clone(), false),
                // Reading its own interface variable, as OpenTofu beside claims does, is the
                // interface itself, not a wire.
                Some(input) if input.expression.trim() == own_variable => {
                    (variable.default.clone(), false)
                }
                Some(input) => match &input.literal {
                    Some(value) => (Some(value.clone()), true),
                    // It reads something, as a claim placeholder does: wired.
                    None => continue,
                },
            };

            let name = format!("{}__{}", call.name, variable.name);
            if declared_variables.contains(name.as_str()) {
                generated.diagnostics.push(located(
                    "interface-name-taken",
                    &call.file,
                    &block,
                    format!(
                        "The variable `{name}` is declared in this stack, but the stack's \
                         interface already sets `{}` on module `{}` through that name. Rename \
                         the variable.",
                        variable.name, call.name
                    ),
                ));
                continue;
            }

            generated.inputs.push(ExposedInput {
                call: call.name.clone(),
                input: variable.name.clone(),
                claim_path: claim_path(&name),
                variable: name,
                variable_type: variable
                    .variable_type
                    .clone()
                    .unwrap_or_else(|| "any".to_string()),
                default,
                set_by_stack,
                nullable: variable.nullable,
                sensitive: variable.sensitive,
                description: variable.description.clone(),
            });
        }

        for output in &module.outputs {
            let name = format!("{}__{output}", call.name);
            if declared_outputs.contains(name.as_str()) {
                generated.diagnostics.push(located(
                    "interface-name-taken",
                    &call.file,
                    &block,
                    format!(
                        "The output `{name}` is declared in this stack, but the stack's \
                         interface already returns `{output}` of module `{}` under that name. \
                         Rename the output.",
                        call.name
                    ),
                ));
                continue;
            }
            let detail = module.output_details.get(output);
            generated.outputs.push(ReturnedOutput {
                call: call.name.clone(),
                output: output.clone(),
                name,
                description: detail
                    .map(|detail| detail.description.clone())
                    .unwrap_or_default(),
                sensitive: detail.and_then(|detail| detail.sensitive),
            });
        }
    }

    generated
}

/// Where a deployment claim sets a stack input: `bucket__bucket_name` is `bucket.bucketName`.
pub fn claim_path(variable: &str) -> String {
    match variable.split_once("__") {
        Some((group, name)) => format!(
            "{}.{}",
            group.to_lower_camel_case(),
            name.to_lower_camel_case()
        ),
        None => variable.to_lower_camel_case(),
    }
}

/// The stack inputs a claim's variables set, as deploying reads them: `bucket: { bucketName: x }`
/// sets `bucket__bucket_name`, but a key that is itself a stack input is taken whole.
pub fn claim_variables(
    values: &Mapping,
    is_input: &dyn Fn(&str) -> bool,
) -> Result<BTreeMap<String, Yaml>, String> {
    let mut flat = BTreeMap::new();
    for (key, value) in values {
        let key = key
            .as_str()
            .ok_or_else(|| "Example variable names must be strings".to_string())?;
        let group = key.to_snake_case();
        match value {
            Yaml::Mapping(children) if !is_input(&group) => {
                for (child, child_value) in children {
                    let child = child
                        .as_str()
                        .ok_or_else(|| "Example variable names must be strings".to_string())?;
                    flat.insert(
                        format!("{group}__{}", child.to_snake_case()),
                        child_value.clone(),
                    );
                }
            }
            other => {
                flat.insert(group, other.clone());
            }
        }
    }
    Ok(flat)
}

/// The root module with the interface written into it: each exposed input read
/// from its stack input, and the generated variables and outputs declared.
pub(crate) fn apply(body: &Body, generated: &GeneratedInterface) -> Body {
    if generated.inputs.is_empty() && generated.outputs.is_empty() {
        return body.clone();
    }

    let mut by_call: BTreeMap<&str, Vec<&ExposedInput>> = BTreeMap::new();
    for input in &generated.inputs {
        by_call.entry(input.call.as_str()).or_default().push(input);
    }

    let mut builder = Body::builder();
    for structure in body.iter() {
        let exposed = match structure {
            Structure::Block(block) if block.identifier() == "module" => match block.labels() {
                [label] => by_call.get(label.as_str()),
                _ => None,
            },
            _ => None,
        };
        builder = match (structure, exposed) {
            (Structure::Block(block), Some(inputs)) => {
                builder.add_block(read_from_variables(block, inputs))
            }
            _ => builder.add_structure(structure.clone()),
        };
    }
    for input in &generated.inputs {
        builder = builder.add_block(variable_block(input));
    }
    for output in &generated.outputs {
        builder = builder.add_block(output_block(output));
    }
    builder.build()
}

fn read_from_variables(block: &Block, inputs: &[&ExposedInput]) -> Block {
    let mut builder = Block::builder(block.identifier.clone()).add_labels(block.labels.clone());
    let mut written: BTreeSet<&str> = BTreeSet::new();
    for structure in block.body().iter() {
        let exposed = match structure {
            Structure::Attribute(attribute) => {
                inputs.iter().find(|input| input.input == attribute.key())
            }
            _ => None,
        };
        builder = match exposed {
            Some(input) => {
                written.insert(input.input.as_str());
                builder.add_attribute(Attribute::new(
                    input.input.clone(),
                    traversal("var", &[&input.variable]),
                ))
            }
            None => builder.add_structure(structure.clone()),
        };
    }
    for input in inputs
        .iter()
        .filter(|input| !written.contains(input.input.as_str()))
    {
        builder = builder.add_attribute(Attribute::new(
            input.input.clone(),
            traversal("var", &[&input.variable]),
        ));
    }
    builder.build()
}

/// The `variable` block for an exposed input, as the claims publisher writes one.
fn variable_block(input: &ExposedInput) -> Block {
    let declared: Expression = input
        .variable_type
        .parse::<hcl::edit::expr::Expression>()
        .map(Into::into)
        .unwrap_or_else(|_| traversal("any", &[]));
    let mut builder = Block::builder("variable")
        .add_label(input.variable.clone())
        .add_attribute(Attribute::new("type", declared))
        .add_attribute(Attribute::new(
            "description",
            Expression::String(input.description.clone()),
        ));
    if let Some(default) = &input.default {
        builder = builder.add_attribute(Attribute::new(
            "default",
            hcl::to_expression(default).unwrap_or(Expression::Null),
        ));
    }
    builder
        .add_attribute(Attribute::new("nullable", Expression::Bool(input.nullable)))
        .add_attribute(Attribute::new(
            "sensitive",
            Expression::Bool(input.sensitive),
        ))
        .build()
}

/// The `output` block for a returned output, as the claims publisher writes one.
fn output_block(output: &ReturnedOutput) -> Block {
    let mut builder = Block::builder("output")
        .add_label(output.name.clone())
        .add_attribute(Attribute::new(
            "description",
            Expression::String(output.description.clone()),
        ))
        .add_attribute(Attribute::new(
            "value",
            traversal("module", &[&output.call, &output.output]),
        ));
    if let Some(sensitive) = output.sensitive {
        builder = builder.add_attribute(Attribute::new("sensitive", Expression::Bool(sensitive)));
    }
    builder.build()
}

/// `root.a.b`, or just `root` with nothing after it.
fn traversal(root: &str, attributes: &[&str]) -> Expression {
    let variable = hcl::expr::Variable::unchecked(root);
    if attributes.is_empty() {
        return Expression::Variable(variable);
    }
    let mut builder = hcl::expr::Traversal::builder(variable);
    for attribute in attributes {
        builder = builder.attr(attribute.to_string());
    }
    Expression::from(builder.build())
}

fn located(code: &str, file: &str, block: &str, message: String) -> Diagnostic {
    let mut diagnostic = Diagnostic::new(Severity::Error, code, message);
    diagnostic.file = Some(file.to_string());
    diagnostic.block = Some(block.to_string());
    diagnostic
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        compose::{compose_with, ModuleKind, ModuleVariable, OutputDetail},
        parse::parse_stack,
        ComposeConfig,
    };
    use pretty_assertions::assert_eq;
    use serde_json::json;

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
            module: "s3bucket".to_string(),
            module_name: "S3Bucket".to_string(),
            track: "dev".to_string(),
            version: "0.1.3-dev".to_string(),
            variables: vec![
                ModuleVariable::required("bucket_name").of_type("string"),
                ModuleVariable::optional("tags")
                    .of_type("map(string)")
                    .with_default(json!({})),
                ModuleVariable::optional("enabled")
                    .of_type("bool")
                    .with_default(json!(true)),
            ],
            outputs: vec!["bucket_arn".to_string()],
            output_details: BTreeMap::from([(
                "bucket_arn".to_string(),
                OutputDetail {
                    description: "The ARN".to_string(),
                    sensitive: None,
                },
            )]),
            providers: vec!["aws-6".to_string()],
            environment_variables: vec!["INFRAWEAVE_DEPLOYMENT_ID".to_string()],
        }
    }

    const STACK: &str = r#"
variable "stack__environment" {
  type = string
}

module "site" {
  source      = "infraweave::dev/s3bucket/0.1.3-dev"
  bucket_name = "site"
}

module "logs" {
  source      = "infraweave::dev/s3bucket/0.1.3-dev"
  bucket_name = "${var.stack__environment}-logs"
  tags        = { copy_of = module.site.bucket_arn }
}
"#;

    fn resolved() -> BTreeMap<String, ResolvedModule> {
        BTreeMap::from([
            ("site".to_string(), bucket()),
            ("logs".to_string(), bucket()),
        ])
    }

    #[test]
    fn inputs_are_exposed_by_the_rules_claims_have_always_had() {
        let generated = generated_interface(&parse(STACK), &resolved());
        let summary: Vec<(&str, Option<serde_json::Value>, bool)> = generated
            .inputs
            .iter()
            .map(|input| {
                (
                    input.variable.as_str(),
                    input.default.clone(),
                    input.set_by_stack,
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                // Set to plain data: exposed, with the stack's value as default.
                ("site__bucket_name", Some(json!("site")), true),
                // Not set: exposed, with the module's default.
                ("site__tags", Some(json!({})), false),
                ("site__enabled", Some(json!(true)), false),
                // `logs__bucket_name` and `logs__tags` read something: wired.
                ("logs__enabled", Some(json!(true)), false),
            ]
        );
        assert_eq!(generated.inputs[0].claim_path, "site.bucketName");
        assert_eq!(
            generated
                .outputs
                .iter()
                .map(|output| output.name.as_str())
                .collect::<Vec<_>>(),
            vec!["site__bucket_arn", "logs__bucket_arn"]
        );
        assert_eq!(generated.diagnostics, vec![]);
    }

    #[test]
    fn the_root_module_reads_every_exposed_input_from_its_variable() {
        let composition =
            compose_with(&parse(STACK), &resolved(), StackInterface::Modules).expect("composes");
        assert_eq!(composition.diagnostics, vec![]);
        let tofu = composition.render().expect("renders");

        assert!(
            tofu.contains("bucket_name = var.site__bucket_name"),
            "{tofu}"
        );
        assert!(tofu.contains("tags = var.site__tags"), "{tofu}");
        // What reads something is left as written.
        assert!(
            tofu.contains("\"${var.stack__environment}-logs\""),
            "{tofu}"
        );
        assert!(tofu.contains("variable \"site__bucket_name\""), "{tofu}");
        assert!(tofu.contains("default = \"site\""), "{tofu}");
        assert!(tofu.contains("output \"logs__bucket_arn\""), "{tofu}");
        assert!(tofu.contains("value = module.logs.bucket_arn"), "{tofu}");
        // Platform values are not passed, as in a claims stack.
        assert!(!tofu.contains("INFRAWEAVE_DEPLOYMENT_ID ="), "{tofu}");
        assert!(!tofu.contains("site__INFRAWEAVE"), "{tofu}");
    }

    #[test]
    fn a_required_input_left_open_is_an_input_not_a_mistake() {
        let stack = "module \"site\" {\n  source = \"infraweave::dev/s3bucket/0.1.3-dev\"\n}\n";
        let codes = |interface| {
            compose_with(&parse(stack), &resolved(), interface)
                .expect("composes")
                .diagnostics
                .into_iter()
                .map(|d| d.code)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            codes(StackInterface::Declared),
            vec!["missing-required-input"]
        );
        assert_eq!(codes(StackInterface::Modules), Vec::<String>::new());
    }

    #[test]
    fn a_value_may_read_another_calls_exposed_input() {
        // A claim placeholder can name another claim's input.
        let stack = "module \"site\" {\n  source = \"infraweave::dev/s3bucket/0.1.3-dev\"\n}\n\n\
                     module \"logs\" {\n  source = \"infraweave::dev/s3bucket/0.1.3-dev\"\n  \
                     bucket_name = \"${var.site__bucket_name}-logs\"\n}\n";
        let composition =
            compose_with(&parse(stack), &resolved(), StackInterface::Modules).expect("composes");
        assert_eq!(composition.diagnostics, vec![]);
        // Without the interface there is no such variable.
        let declared =
            compose_with(&parse(stack), &resolved(), StackInterface::Declared).expect("composes");
        assert!(declared
            .diagnostics
            .iter()
            .any(|d| d.code == "unknown-variable-reference"));
    }

    #[test]
    fn an_input_that_reads_its_own_interface_variable_stays_exposed() {
        // OpenTofu written beside claims reads `var.<call>__<input>`.
        let stack = "module \"site\" {\n  source = \"infraweave::dev/s3bucket/0.1.3-dev\"\n  \
                     bucket_name = var.site__bucket_name\n}\n";
        let composition =
            compose_with(&parse(stack), &resolved(), StackInterface::Modules).expect("composes");
        assert_eq!(composition.diagnostics, vec![]);
        assert!(composition
            .exposed_inputs
            .iter()
            .any(|input| input.variable == "site__bucket_name" && !input.set_by_stack));
    }

    #[test]
    fn a_name_the_interface_needs_cannot_also_be_declared() {
        let stack = format!("{STACK}\nvariable \"site__tags\" {{\n  type = any\n}}\n");
        let codes: Vec<String> = compose_with(&parse(&stack), &resolved(), StackInterface::Modules)
            .expect("composes")
            .diagnostics
            .into_iter()
            .map(|d| d.code)
            .collect();
        assert_eq!(codes, vec!["interface-name-taken"]);
    }

    #[test]
    fn a_call_no_deployment_could_address_is_refused() {
        let stack =
            "module \"site__main\" {\n  source = \"infraweave::dev/s3bucket/0.1.3-dev\"\n  \
                     bucket_name = \"x\"\n}\n";
        let resolved = BTreeMap::from([("site__main".to_string(), bucket())]);
        let codes: Vec<String> = compose_with(&parse(stack), &resolved, StackInterface::Modules)
            .expect("composes")
            .diagnostics
            .into_iter()
            .map(|d| d.code)
            .collect();
        assert_eq!(codes, vec!["interface-call-name"]);
    }

    #[test]
    fn the_manifest_says_which_interface_and_claims_always_have_the_modules() {
        let manifest = |extra: &str| {
            SourceFile::new(
                "stack.yaml",
                format!("kind: Stack\nspec:\n  stackName: S\n{extra}"),
            )
        };
        assert_eq!(
            stack_interface(&[manifest("")]),
            Ok(StackInterface::Declared)
        );
        assert_eq!(
            stack_interface(&[manifest("  interface: modules\n")]),
            Ok(StackInterface::Modules)
        );
        assert!(stack_interface(&[manifest("  interface: everything\n")]).is_err());
        assert_eq!(
            stack_interface(&[
                manifest(""),
                SourceFile::new("bucket.yaml", "kind: S3Bucket\n"),
            ]),
            Ok(StackInterface::Modules)
        );
    }

    #[test]
    fn a_claim_is_read_the_way_deploying_reads_it() {
        let values: Mapping = serde_yaml::from_str(
            "bucket:\n  bucketName: b\ntags:\n  team: a\nstack:\n  environment: prod\nregion: x\n",
        )
        .unwrap();
        let flat = claim_variables(&values, &|name| name == "tags").unwrap();
        assert_eq!(
            flat.keys().map(String::as_str).collect::<Vec<_>>(),
            vec![
                "bucket__bucket_name",
                "region",
                "stack__environment",
                "tags"
            ]
        );
        assert_eq!(claim_path("bucket__bucket_name"), "bucket.bucketName");
        assert_eq!(claim_path("index_document"), "indexDocument");
    }
}
