//! Parses a stack's `.tf` files into an unresolved model. No I/O, so it runs unchanged in the
//! browser; resolving versions and downloading modules is the caller's job.

use hcl::{Block, Body, Expression, Structure};
use serde::{Deserialize, Serialize};

use crate::{
    refs::{self, Reference},
    source::{parse_module_source, ModuleSource, SourceError},
    ComposeConfig,
};

/// One `.tf` file; `name` is used only in diagnostics.
#[derive(Debug, Clone)]
pub struct SourceFile {
    pub name: String,
    pub contents: String,
}

impl SourceFile {
    pub fn new(name: impl Into<String>, contents: impl Into<String>) -> Self {
        SourceFile {
            name: name.into(),
            contents: contents.into(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ParsedStack {
    pub module_calls: Vec<ModuleCall>,
    pub variables: Vec<DeclaredVariable>,
    pub outputs: Vec<DeclaredOutput>,
    pub locals: Vec<DeclaredLocal>,
    pub other: Vec<OtherBlock>,
    /// All files merged into one body; [`crate::compose`] rewrites module sources in a clone.
    pub body: Body,
    /// Kept so diagnostics can explain why a source was not recognised.
    pub config: ComposeConfig,
}

#[derive(Debug, Clone)]
pub struct ModuleCall {
    pub name: String,
    pub file: String,
    pub source: ModuleSource,
    pub source_raw: String,
    pub version: Option<String>,
    /// Excludes meta-arguments.
    pub inputs: Vec<ModuleInput>,
    pub meta: MetaArguments,
}

impl ModuleCall {
    /// The `version` argument, or the version inline in a three-segment shorthand source.
    pub fn version_constraint(&self) -> Option<&str> {
        if let Some(version) = &self.version {
            return Some(version);
        }
        match &self.source {
            ModuleSource::InfraWeave(source) => source.inline_version.as_deref(),
            _ => None,
        }
    }

    /// The shorthand names its track; a registry address takes it from the version, so
    /// `0.3.4-dev` asks for the dev track and `~> 0.1` for stable.
    pub fn track(&self) -> String {
        if let ModuleSource::InfraWeave(source) = &self.source {
            if let Some(track) = &source.track {
                return track.clone();
            }
        }
        crate::version::track_of_constraint(self.version_constraint().unwrap_or_default())
    }

    pub fn infraweave_source(&self) -> Option<&crate::source::InfraWeaveSource> {
        match &self.source {
            ModuleSource::InfraWeave(source) => Some(source),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ModuleInput {
    pub name: String,
    pub references: Vec<Reference>,
    /// The value as written, e.g. `var.name` or `"my-bucket"`.
    pub expression: String,
    /// Plain data when the value is a literal; `None` for references, templates and other HCL.
    pub literal: Option<serde_json::Value>,
    /// Kept for type inference rather than re-parsing the rendered text.
    pub expr: Expression,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetaArguments {
    pub count: Option<String>,
    pub for_each: Option<String>,
    /// Module names in `depends_on`.
    pub depends_on: Vec<String>,
    pub providers: bool,
    pub repeat_references: Vec<Reference>,
    /// Not serialised: callers across the wasm boundary read the rendered text instead.
    #[serde(skip)]
    pub repeat_expr: Option<Expression>,
}

impl MetaArguments {
    pub fn repeat_kind(&self) -> Option<&'static str> {
        if self.for_each.is_some() {
            Some("for_each")
        } else if self.count.is_some() {
            Some("count")
        } else {
            None
        }
    }
}

#[derive(Debug, Clone)]
pub struct DeclaredVariable {
    pub name: String,
    pub file: String,
    pub block: Block,
    pub variable_type: Option<String>,
    pub description: Option<String>,
    /// `None` means the variable is required.
    pub default: Option<String>,
}

/// One named value inside a `locals` block.
#[derive(Debug, Clone)]
pub struct DeclaredLocal {
    pub name: String,
    pub file: String,
    pub expression: String,
    pub expr: Expression,
    pub references: Vec<Reference>,
}

#[derive(Debug, Clone)]
pub struct DeclaredOutput {
    pub name: String,
    pub file: String,
    pub block: Block,
    pub references: Vec<Reference>,
    pub value: Option<String>,
    pub description: Option<String>,
}

impl DeclaredOutput {
    pub fn value_expr(&self) -> Option<&Expression> {
        self.block
            .body()
            .attributes()
            .find(|attribute| attribute.key() == "value")
            .map(|attribute| attribute.expr())
    }
}

/// Any other top-level block, such as `data`, `resource` or `terraform`.
#[derive(Debug, Clone)]
pub struct OtherBlock {
    pub identifier: String,
    pub labels: Vec<String>,
    pub file: String,
    pub block: Block,
    /// Found anywhere in the block, nested blocks and `depends_on` included.
    pub references: Vec<Reference>,
    /// The subset of `references` that appear only in `depends_on`.
    pub depends_on: Vec<Reference>,
}

impl OtherBlock {
    pub fn reference_id(&self) -> Option<String> {
        match (self.identifier.as_str(), self.labels.as_slice()) {
            ("data", [data_type, name]) => Some(format!("data.{data_type}.{name}")),
            ("resource", [resource_type, name]) => Some(format!("{resource_type}.{name}")),
            _ => None,
        }
    }
}

/// Only what leaves nothing to model; anything merely disallowed is a validation diagnostic.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ParseError {
    #[error("{file}: {message}")]
    Hcl { file: String, message: String },
    #[error("{file}: module block must have exactly one label, found {found}")]
    ModuleLabels { file: String, found: usize },
    #[error("{file}: module \"{name}\" is missing a source argument")]
    MissingSource { file: String, name: String },
    #[error("{file}: module \"{name}\" has a source that is not a literal string; OpenTofu requires a constant here")]
    NonLiteralSource { file: String, name: String },
    #[error("{file}: module \"{name}\": {source}")]
    Source {
        file: String,
        name: String,
        source: SourceError,
    },
    #[error("{file}: {identifier} block must have exactly one label, found {found}")]
    BlockLabels {
        file: String,
        identifier: String,
        found: usize,
    },
}

/// Files are merged in the order given; sort them first for deterministic output.
pub fn parse_stack(files: &[SourceFile], cfg: &ComposeConfig) -> Result<ParsedStack, ParseError> {
    let mut parsed = ParsedStack {
        module_calls: Vec::new(),
        variables: Vec::new(),
        outputs: Vec::new(),
        locals: Vec::new(),
        other: Vec::new(),
        body: Body::builder().build(),
        config: cfg.clone(),
    };
    let mut structures: Vec<Structure> = Vec::new();

    for file in files {
        let body = hcl::parse(&file.contents).map_err(|e| ParseError::Hcl {
            file: file.name.clone(),
            message: e.to_string(),
        })?;

        for structure in body.into_iter() {
            let block = match structure {
                Structure::Block(block) => block,
                // Not valid OpenTofu; kept so validation can say so.
                Structure::Attribute(attribute) => {
                    structures.push(Structure::Attribute(attribute));
                    continue;
                }
            };

            match block.identifier() {
                "module" => parsed
                    .module_calls
                    .push(parse_module_call(&block, &file.name, cfg)?),
                "variable" => parsed.variables.push(DeclaredVariable {
                    name: single_label(&block, &file.name)?,
                    file: file.name.clone(),
                    variable_type: attribute_source(&block, "type"),
                    description: attribute_string(&block, "description"),
                    default: attribute_source(&block, "default"),
                    block: block.clone(),
                }),
                "output" => {
                    let references = block
                        .body()
                        .attributes()
                        .find(|a| a.key() == "value")
                        .map(|a| refs::collect(a.expr()))
                        .unwrap_or_default();
                    parsed.outputs.push(DeclaredOutput {
                        name: single_label(&block, &file.name)?,
                        file: file.name.clone(),
                        references,
                        value: attribute_source(&block, "value"),
                        description: attribute_string(&block, "description"),
                        block: block.clone(),
                    });
                }
                "locals" => {
                    for attribute in block.body().attributes() {
                        parsed.locals.push(DeclaredLocal {
                            name: attribute.key().to_string(),
                            file: file.name.clone(),
                            expression: render_expression(attribute.expr()),
                            expr: attribute.expr().clone(),
                            references: refs::collect(attribute.expr()),
                        });
                    }
                }
                identifier => {
                    let references = refs::collect_in_body(block.body());
                    let flows = refs::collect_in_body_except(block.body(), &["depends_on"]);
                    let depends_on = references
                        .iter()
                        .filter(|reference| !flows.contains(reference))
                        .cloned()
                        .collect();
                    parsed.other.push(OtherBlock {
                        identifier: identifier.to_string(),
                        labels: block
                            .labels()
                            .iter()
                            .map(|l| l.as_str().to_string())
                            .collect(),
                        file: file.name.clone(),
                        references,
                        depends_on,
                        block: block.clone(),
                    });
                }
            }

            structures.push(Structure::Block(block));
        }
    }

    parsed.body = Body::builder().add_structures(structures).build();
    Ok(parsed)
}

fn attribute_source(block: &Block, key: &str) -> Option<String> {
    block
        .body()
        .attributes()
        .find(|attribute| attribute.key() == key)
        .map(|attribute| render_expression(attribute.expr()))
}

fn attribute_string(block: &Block, key: &str) -> Option<String> {
    block
        .body()
        .attributes()
        .find(|attribute| attribute.key() == key)
        .and_then(|attribute| match attribute.expr() {
            Expression::String(text) => Some(text.clone()),
            _ => None,
        })
}

pub(crate) fn render_expression(expr: &Expression) -> String {
    hcl::format::to_string(expr).unwrap_or_else(|_| String::new())
}

fn as_literal(expr: &Expression) -> Option<serde_json::Value> {
    match expr {
        Expression::Null => Some(serde_json::Value::Null),
        Expression::Bool(value) => Some(serde_json::Value::Bool(*value)),
        Expression::Number(number) => serde_json::to_value(number).ok(),
        Expression::String(value) => Some(serde_json::Value::String(value.clone())),
        Expression::Array(items) => items
            .iter()
            .map(as_literal)
            .collect::<Option<Vec<_>>>()
            .map(serde_json::Value::Array),
        Expression::Object(object) => {
            let mut map = serde_json::Map::with_capacity(object.len());
            for (key, value) in object.iter() {
                let key = match key {
                    hcl::ObjectKey::Identifier(identifier) => identifier.as_str().to_string(),
                    hcl::ObjectKey::Expression(Expression::String(text)) => text.clone(),
                    _ => return None,
                };
                map.insert(key, as_literal(value)?);
            }
            Some(serde_json::Value::Object(map))
        }
        _ => None,
    }
}

fn single_label(block: &Block, file: &str) -> Result<String, ParseError> {
    match block.labels() {
        [label] => Ok(label.as_str().to_string()),
        labels => Err(ParseError::BlockLabels {
            file: file.to_string(),
            identifier: block.identifier().to_string(),
            found: labels.len(),
        }),
    }
}

const META_ARGUMENTS: [&str; 6] = [
    "source",
    "version",
    "count",
    "for_each",
    "depends_on",
    "providers",
];

fn parse_module_call(
    block: &Block,
    file: &str,
    cfg: &ComposeConfig,
) -> Result<ModuleCall, ParseError> {
    let name = match block.labels() {
        [label] => label.as_str().to_string(),
        labels => {
            return Err(ParseError::ModuleLabels {
                file: file.to_string(),
                found: labels.len(),
            })
        }
    };

    let source_expr = block
        .body()
        .attributes()
        .find(|a| a.key() == "source")
        .map(|a| a.expr())
        .ok_or_else(|| ParseError::MissingSource {
            file: file.to_string(),
            name: name.clone(),
        })?;

    let Expression::String(source_raw) = source_expr else {
        return Err(ParseError::NonLiteralSource {
            file: file.to_string(),
            name,
        });
    };

    let source = parse_module_source(source_raw, cfg).map_err(|source| ParseError::Source {
        file: file.to_string(),
        name: name.clone(),
        source,
    })?;

    let version = block
        .body()
        .attributes()
        .find(|a| a.key() == "version")
        .and_then(|a| match a.expr() {
            Expression::String(version) => Some(version.clone()),
            _ => None,
        });

    let mut meta = MetaArguments::default();
    let mut inputs = Vec::new();

    for attribute in block.body().attributes() {
        match attribute.key() {
            "count" => {
                meta.count = Some(render_expression(attribute.expr()));
                meta.repeat_expr = Some(attribute.expr().clone());
                meta.repeat_references
                    .extend(refs::collect(attribute.expr()));
            }
            "for_each" => {
                meta.for_each = Some(render_expression(attribute.expr()));
                meta.repeat_expr = Some(attribute.expr().clone());
                meta.repeat_references
                    .extend(refs::collect(attribute.expr()));
            }
            "providers" => meta.providers = true,
            "depends_on" => {
                meta.depends_on = refs::collect(attribute.expr())
                    .into_iter()
                    .filter_map(|reference| match reference {
                        Reference::Module { name, .. } => Some(name),
                        _ => None,
                    })
                    .collect();
            }
            key if META_ARGUMENTS.contains(&key) => {}
            key => inputs.push(ModuleInput {
                name: key.to_string(),
                references: refs::collect(attribute.expr()),
                expression: render_expression(attribute.expr()),
                literal: as_literal(attribute.expr()),
                expr: attribute.expr().clone(),
            }),
        }
    }

    Ok(ModuleCall {
        name,
        file: file.to_string(),
        source,
        source_raw: source_raw.clone(),
        version,
        inputs,
        meta,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn cfg() -> ComposeConfig {
        ComposeConfig::default()
    }

    fn parse(contents: &str) -> ParsedStack {
        parse_stack(&[SourceFile::new("main.tf", contents)], &cfg()).expect("parses")
    }

    #[test]
    fn parses_a_module_call() {
        let parsed = parse(
            r#"
module "bucket" {
  source  = "infraweave::dev/s3bucket"
  version = "0.1.3"

  bucket_name = "${var.name}-assets"
  tags        = var.tags
}
"#,
        );

        assert_eq!(parsed.module_calls.len(), 1);
        let call = &parsed.module_calls[0];
        assert_eq!(call.name, "bucket");
        assert_eq!(call.version.as_deref(), Some("0.1.3"));
        assert_eq!(call.version_constraint(), Some("0.1.3"));
        assert_eq!(
            call.inputs
                .iter()
                .map(|i| i.name.as_str())
                .collect::<Vec<_>>(),
            vec!["bucket_name", "tags"]
        );
        assert_eq!(call.infraweave_source().unwrap().module, "s3bucket");
    }

    #[test]
    fn inline_version_is_used_when_no_version_argument() {
        let parsed = parse(r#"module "b" { source = "infraweave::dev/s3bucket/0.1.3" }"#);
        assert_eq!(parsed.module_calls[0].version_constraint(), Some("0.1.3"));
    }

    #[test]
    fn the_version_argument_wins_over_an_inline_version() {
        // Validation rejects this; parsing still has to be predictable.
        let parsed = parse(
            r#"module "b" {
  source  = "infraweave::dev/s3bucket/0.1.3"
  version = "0.2.0"
}"#,
        );
        assert_eq!(parsed.module_calls[0].version_constraint(), Some("0.2.0"));
    }

    #[test]
    fn records_cross_module_references_per_input() {
        let parsed = parse(
            r#"
module "queue" {
  source           = "infraweave::dev/sqsqueue"
  version          = "1.0.0"
  notification_arn = module.bucket.bucket_arn
}
"#,
        );
        let input = &parsed.module_calls[0].inputs[0];
        assert_eq!(input.name, "notification_arn");
        assert_eq!(
            input.references,
            vec![Reference::Module {
                name: "bucket".to_string(),
                attr: Some("bucket_arn".to_string())
            }]
        );
    }

    #[test]
    fn what_a_module_iterates_over_is_a_reference_like_any_other() {
        let parsed = parse(
            r#"
module "eks" {
  source   = "infraweave::dev/eks/1.0.0"
  for_each = toset(var.clusters)
}
"#,
        );
        let meta = &parsed.module_calls[0].meta;
        assert_eq!(meta.repeat_kind(), Some("for_each"));
        assert_eq!(
            meta.repeat_references,
            vec![Reference::Var {
                name: "clusters".to_string()
            }]
        );
    }

    #[test]
    fn records_what_each_input_is_set_to() {
        let parsed = parse(
            r#"
module "eks" {
  source       = "infraweave::dev/eks"
  version      = "0.1.6-dev"
  cluster_name = var.name
  node_count   = 3
  labels       = { team = "platform" }
  prefixed     = "${var.name}-suffix"
}
"#,
        );
        let inputs = &parsed.module_calls[0].inputs;
        let by_name = |name: &str| inputs.iter().find(|i| i.name == name).expect(name);

        assert_eq!(by_name("cluster_name").expression, "var.name");
        assert_eq!(by_name("cluster_name").literal, None);

        assert_eq!(by_name("node_count").literal, Some(serde_json::json!(3)));
        assert_eq!(
            by_name("labels").literal,
            Some(serde_json::json!({ "team": "platform" }))
        );

        assert_eq!(by_name("prefixed").literal, None);
        assert!(by_name("prefixed").expression.contains("var.name"));
    }

    #[test]
    fn a_string_literal_round_trips_without_its_quotes() {
        let parsed = parse(
            r#"module "a" {
  source = "./a"
  name   = "plain"
}"#,
        );
        let input = &parsed.module_calls[0].inputs[0];
        assert_eq!(input.literal, Some(serde_json::json!("plain")));
        assert_eq!(input.expression, "\"plain\"");
    }

    #[test]
    fn records_meta_arguments() {
        let parsed = parse(
            r#"
module "a" {
  source     = "infraweave::dev/s3bucket"
  version    = "1.0.0"
  count      = 2
  depends_on = [module.b]
  providers  = { aws = aws.eu }
}
"#,
        );
        let meta = &parsed.module_calls[0].meta;
        assert_eq!(meta.count.as_deref(), Some("2"));
        assert_eq!(meta.for_each, None);
        assert_eq!(meta.repeat_kind(), Some("count"));
        assert!(meta.providers);
        assert_eq!(meta.depends_on, vec!["b".to_string()]);
        assert!(parsed.module_calls[0].inputs.is_empty());
    }

    #[test]
    fn sorts_blocks_into_the_right_buckets() {
        let parsed = parse(
            r#"
variable "name" { type = string }
output "arn" { value = module.bucket.arn }
locals { prefix = "p" }
data "aws_region" "current" {}
module "bucket" {
  source = "infraweave::dev/s3bucket"
  version = "1.0.0"
}
"#,
        );
        assert_eq!(parsed.variables.len(), 1);
        assert_eq!(parsed.variables[0].name, "name");
        assert_eq!(parsed.outputs.len(), 1);
        assert_eq!(
            parsed.outputs[0].references,
            vec![Reference::Module {
                name: "bucket".to_string(),
                attr: Some("arn".to_string())
            }]
        );
        assert_eq!(parsed.module_calls.len(), 1);
        assert_eq!(
            parsed
                .other
                .iter()
                .map(|b| b.identifier.as_str())
                .collect::<Vec<_>>(),
            vec!["data"]
        );
        assert_eq!(
            parsed
                .locals
                .iter()
                .map(|l| l.name.as_str())
                .collect::<Vec<_>>(),
            vec!["prefix"]
        );
    }

    #[test]
    fn records_references_made_from_a_resource() {
        let parsed = parse(
            r#"
resource "aws_s3_bucket_lifecycle_configuration" "expire" {
  bucket = module.bucket.bucket_id

  rule {
    id = var.rule_id
  }
}
"#,
        );
        let resource = &parsed.other[0];
        assert_eq!(
            resource.reference_id().as_deref(),
            Some("aws_s3_bucket_lifecycle_configuration.expire")
        );
        assert_eq!(
            resource.references,
            vec![
                Reference::Module {
                    name: "bucket".to_string(),
                    attr: Some("bucket_id".to_string())
                },
                Reference::Var {
                    name: "rule_id".to_string()
                },
            ]
        );
    }

    #[test]
    fn blocks_that_are_not_referenced_by_name_have_no_reference_id() {
        let parsed =
            parse("locals {\n  a = 1\n}\nterraform {\n  required_version = \">= 1.0\"\n}\n");
        assert!(parsed.other.iter().all(|b| b.reference_id().is_none()));
    }

    #[test]
    fn a_variables_declaration_is_readable() {
        let parsed = parse(
            r#"
variable "name" {
  type        = string
  description = "Application name"
}

variable "tags" {
  type    = map(string)
  default = {}
}
"#,
        );

        assert_eq!(parsed.variables[0].variable_type.as_deref(), Some("string"));
        assert_eq!(
            parsed.variables[0].description.as_deref(),
            Some("Application name")
        );
        assert_eq!(parsed.variables[0].default, None);

        assert_eq!(
            parsed.variables[1].variable_type.as_deref(),
            Some("map(string)")
        );
        assert_eq!(parsed.variables[1].description, None);
        assert!(parsed.variables[1].default.is_some());
    }

    #[test]
    fn locals_are_flattened_into_named_declarations() {
        let parsed = parse(
            r#"
variable "name" {
  type = string
}

locals {
  prefix = "${var.name}-"
  suffix = "-prod"
}
"#,
        );

        assert_eq!(
            parsed
                .locals
                .iter()
                .map(|l| l.name.as_str())
                .collect::<Vec<_>>(),
            vec!["prefix", "suffix"]
        );
        assert_eq!(
            parsed.locals[0].references,
            vec![Reference::Var {
                name: "name".to_string()
            }]
        );
        assert!(parsed.locals[0].expression.contains("var.name"));
        assert_eq!(parsed.locals[1].references, vec![]);
        assert!(parsed.other.iter().all(|b| b.identifier != "locals"));
    }

    #[test]
    fn merges_multiple_files_in_order() {
        let parsed = parse_stack(
            &[
                SourceFile::new("a.tf", r#"module "a" { source = "./a" }"#),
                SourceFile::new("b.tf", r#"module "b" { source = "./b" }"#),
            ],
            &cfg(),
        )
        .expect("parses");
        assert_eq!(
            parsed
                .module_calls
                .iter()
                .map(|m| (m.name.as_str(), m.file.as_str()))
                .collect::<Vec<_>>(),
            vec![("a", "a.tf"), ("b", "b.tf")]
        );
    }

    #[test]
    fn reports_the_file_for_a_syntax_error() {
        let error = parse_stack(&[SourceFile::new("broken.tf", "module {{{")], &cfg())
            .expect_err("should fail");
        assert!(matches!(error, ParseError::Hcl { file, .. } if file == "broken.tf"));
    }

    #[test]
    fn rejects_a_module_without_a_source() {
        let error = parse_stack(
            &[SourceFile::new(
                "main.tf",
                r#"module "a" { version = "1.0.0" }"#,
            )],
            &cfg(),
        )
        .expect_err("should fail");
        assert_eq!(
            error,
            ParseError::MissingSource {
                file: "main.tf".to_string(),
                name: "a".to_string()
            }
        );
    }

    #[test]
    fn rejects_an_interpolated_source() {
        let error = parse_stack(
            &[SourceFile::new(
                "main.tf",
                r#"module "a" { source = "infraweave::dev/${var.m}" }"#,
            )],
            &cfg(),
        )
        .expect_err("should fail");
        assert_eq!(
            error,
            ParseError::NonLiteralSource {
                file: "main.tf".to_string(),
                name: "a".to_string()
            }
        );
    }

    #[test]
    fn a_registry_address_takes_its_track_from_the_version() {
        let cfg = ComposeConfig::with_registry_hosts(["registry.acme.com"]);
        let track_of = |version: &str| {
            let source = format!(
                "module \"eks\" {{\n  source  = \"registry.acme.com/module/eks/aws\"\n  version = \"{version}\"\n}}\n"
            );
            parse_stack(&[SourceFile::new("main.tf", source)], &cfg)
                .expect("parses")
                .module_calls[0]
                .track()
        };

        assert_eq!(track_of("0.3.4-dev"), "dev");
        assert_eq!(track_of("0.3.4-dev+abc"), "dev");
        assert_eq!(track_of("~> 0.1-dev"), "dev");
        assert_eq!(track_of("0.0.2"), "stable");
        assert_eq!(track_of("~> 0.1"), "stable");
    }

    #[test]
    fn the_shorthand_still_names_its_own_track() {
        let parsed = parse(
            r#"
module "eks" {
  source  = "infraweave::dev/eks"
  version = "0.3.4"
}
"#,
        );
        assert_eq!(parsed.module_calls[0].track(), "dev");
    }
}
