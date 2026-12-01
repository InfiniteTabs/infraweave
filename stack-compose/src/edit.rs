//! Format-preserving edits to a stack's source. The text is the truth: each visual change is a
//! targeted `hcl-edit` edit, never a regeneration, so comments and hand-written HCL survive.

use hcl::edit::expr::Expression;
use hcl::edit::structure::{Attribute, Block, Body, Structure};
use hcl::edit::{Decorate, Ident};
use serde::{Deserialize, Serialize};
use std::str::FromStr;

/// A value to assign to a module argument.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum InputValue {
    /// A JSON value, rendered as an HCL literal.
    Literal(serde_json::Value),
    /// Raw HCL, e.g. `module.bucket.bucket_arn` or `"${var.name}-assets"`.
    Expression(String),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EditError {
    #[error("the source could not be parsed: {message}")]
    Parse { message: String },
    #[error("no module \"{name}\" is declared in this stack")]
    ModuleNotFound { name: String },
    #[error("no local \"{name}\" is declared in this stack")]
    LocalNotFound { name: String },
    #[error("no output \"{name}\" is declared in this stack")]
    OutputNotFound { name: String },
    #[error("no {identifier} \"{label}\" is declared in this stack")]
    BlockNotFound { identifier: String, label: String },
    #[error("{identifier} \"{label}\" is already declared")]
    BlockExists { identifier: String, label: String },
    #[error("module \"{name}\" is already declared")]
    ModuleExists { name: String },
    #[error("\"{value}\" is not a valid expression: {message}")]
    InvalidExpression { value: String, message: String },
    #[error("\"{name}\" is not a valid identifier")]
    InvalidIdentifier { name: String },
    #[error("\"{kind}\" is not a way to repeat a module; expected \"count\" or \"for_each\"")]
    InvalidRepeat { kind: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewModule {
    pub name: String,
    pub source: String,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub inputs: Vec<(String, InputValue)>,
}

const DEFAULT_INDENT: &str = "  ";

/// The indentation of the block's existing attributes, so an added one lines up. Only the last
/// line of a prefix counts: the rest may be a comment belonging to that attribute.
fn body_indent(body: &Body) -> String {
    body.iter()
        .find_map(|structure| {
            let prefix = match structure {
                Structure::Attribute(attribute) => attribute.decor().prefix()?,
                Structure::Block(block) => block.decor().prefix()?,
            };
            // `RawString` derefs to `str`.
            let raw: &str = prefix;
            let last_line = raw.rsplit('\n').next().unwrap_or("");
            (!last_line.is_empty() && last_line.chars().all(char::is_whitespace))
                .then(|| last_line.to_string())
        })
        .unwrap_or_else(|| DEFAULT_INDENT.to_string())
}

/// The block encoder writes the newlines itself, so the decor carries only the indentation.
fn indented(mut attribute: Attribute, indent: &str) -> Attribute {
    attribute.decor_mut().set_prefix(indent.to_string());
    attribute
}

/// `hcl-edit` renders a body's trailing decor (all of a comment-only file) after every structure,
/// so it moves onto the appended block to keep reading order.
fn append(body: &mut Body, mut block: Block) {
    let trailing = body
        .decor()
        .suffix()
        .map(|raw| raw.to_string())
        .unwrap_or_default();

    if trailing.trim().is_empty() {
        if !body.is_empty() {
            block.decor_mut().set_prefix("\n");
        }
    } else {
        let text = trailing.trim_end_matches(['\n', '\r', ' ', '\t']);
        block.decor_mut().set_prefix(format!("{text}\n\n"));
        body.decor_mut().set_suffix("");
    }

    body.push(block);
}

pub fn set_module_input(
    source: &str,
    module: &str,
    input: &str,
    value: &InputValue,
) -> Result<String, EditError> {
    let expression = to_expression(value)?;
    let key = identifier(input)?;

    let mut body = parse(source)?;
    with_module(&mut body, module, |block| {
        match block.body.get_attribute_mut(input) {
            // Assigning through `AttributeMut` keeps the surrounding formatting.
            Some(mut existing) => *existing.value_mut() = expression,
            None => {
                let indent = body_indent(&block.body);
                block
                    .body
                    .push(indented(Attribute::new(key, expression), &indent));
            }
        }
        Ok(())
    })?;

    Ok(body.to_string())
}

/// Removing an argument that is not set is not an error.
pub fn remove_module_input(source: &str, module: &str, input: &str) -> Result<String, EditError> {
    let mut body = parse(source)?;
    with_module(&mut body, module, |block| {
        block.body.remove_attribute(input);
        Ok(())
    })?;
    Ok(body.to_string())
}

pub fn set_module_version(source: &str, module: &str, version: &str) -> Result<String, EditError> {
    set_module_input(
        source,
        module,
        "version",
        &InputValue::Literal(serde_json::Value::String(version.to_string())),
    )
}

pub fn add_module(source: &str, module: &NewModule) -> Result<String, EditError> {
    let label = identifier(&module.name)?;
    let mut body = parse(source)?;

    if find_module(&body, &module.name).is_some() {
        return Err(EditError::ModuleExists {
            name: module.name.clone(),
        });
    }

    let indent = body_indent(&body);
    let mut block = Block::new(Ident::new("module"));
    block.labels.push(hcl::edit::structure::BlockLabel::from(
        label.as_str().to_string(),
    ));
    block.body.push(indented(
        Attribute::new(
            Ident::new("source"),
            Expression::from(module.source.clone()),
        ),
        &indent,
    ));
    if let Some(version) = &module.version {
        block.body.push(indented(
            Attribute::new(Ident::new("version"), Expression::from(version.clone())),
            &indent,
        ));
    }
    for (name, value) in &module.inputs {
        block.body.push(indented(
            Attribute::new(identifier(name)?, to_expression(value)?),
            &indent,
        ));
    }

    append(&mut body, block);
    Ok(body.to_string())
}

pub fn remove_module(source: &str, module: &str) -> Result<String, EditError> {
    let mut body = parse(source)?;
    let index = find_module(&body, module).ok_or_else(|| EditError::ModuleNotFound {
        name: module.to_string(),
    })?;
    body.remove(index);
    Ok(body.to_string())
}

/// Leaves references for validation to report; text substitution could hit a string literal.
pub fn rename_module(source: &str, from: &str, to: &str) -> Result<String, EditError> {
    let label = identifier(to)?;
    let mut body = parse(source)?;

    if find_module(&body, to).is_some() {
        return Err(EditError::ModuleExists {
            name: to.to_string(),
        });
    }

    with_module(&mut body, from, |block| {
        block.labels.clear();
        block.labels.push(hcl::edit::structure::BlockLabel::from(
            label.as_str().to_string(),
        ));
        Ok(())
    })?;

    Ok(body.to_string())
}

/// Sets `count` or `for_each`, or neither. OpenTofu allows only one, so the other is removed.
pub fn set_module_repeat(
    source: &str,
    module: &str,
    repeat: Option<(&str, &str)>,
) -> Result<String, EditError> {
    let prepared = match repeat {
        Some((kind, expression)) => {
            if kind != "count" && kind != "for_each" {
                return Err(EditError::InvalidRepeat {
                    kind: kind.to_string(),
                });
            }
            Some((identifier(kind)?, expression_from_hcl(expression)?, kind))
        }
        None => None,
    };

    let mut body = parse(source)?;
    with_module(&mut body, module, |block| {
        let keep = prepared.as_ref().map(|(_, _, kind)| *kind);
        for meta in ["count", "for_each"] {
            if Some(meta) != keep {
                block.body.remove_attribute(meta);
            }
        }

        if let Some((key, expression, meta)) = prepared {
            match block.body.get_attribute_mut(meta) {
                Some(mut existing) => *existing.value_mut() = expression,
                None => {
                    let indent = body_indent(&block.body);
                    block
                        .body
                        .push(indented(Attribute::new(key, expression), &indent));
                }
            }
        }
        Ok(())
    })?;

    Ok(body.to_string())
}

pub fn set_block_attribute(
    source: &str,
    identifier: &str,
    label: &str,
    attribute: &str,
    value: &InputValue,
) -> Result<String, EditError> {
    let key = self::identifier(attribute)?;
    let expression = to_expression(value)?;
    let mut body = parse(source)?;

    let index = find_block(&body, identifier, label).ok_or_else(|| EditError::BlockNotFound {
        identifier: identifier.to_string(),
        label: label.to_string(),
    })?;
    let indent = block_at(&body, index)
        .map(|block| body_indent(&block.body))
        .unwrap_or_else(|| DEFAULT_INDENT.to_string());

    let Some(Structure::Block(block)) = body.get_mut(index) else {
        return Err(EditError::BlockNotFound {
            identifier: identifier.to_string(),
            label: label.to_string(),
        });
    };
    match block.body.get_attribute_mut(attribute) {
        Some(mut existing) => *existing.value_mut() = expression,
        None => block
            .body
            .push(indented(Attribute::new(key, expression), &indent)),
    }

    Ok(body.to_string())
}

/// A missing block or attribute is not an error.
pub fn remove_block_attribute(
    source: &str,
    identifier: &str,
    label: &str,
    attribute: &str,
) -> Result<String, EditError> {
    let mut body = parse(source)?;
    let Some(index) = find_block(&body, identifier, label) else {
        return Ok(body.to_string());
    };
    if let Some(Structure::Block(block)) = body.get_mut(index) {
        block.body.remove_attribute(attribute);
    }
    Ok(body.to_string())
}

/// Leaves references for validation to report, as [`rename_module`] does.
pub fn rename_block(
    source: &str,
    identifier: &str,
    from: &str,
    to: &str,
) -> Result<String, EditError> {
    let label = self::identifier(to)?;
    let mut body = parse(source)?;

    if find_block(&body, identifier, to).is_some() {
        return Err(EditError::BlockExists {
            identifier: identifier.to_string(),
            label: to.to_string(),
        });
    }

    let index = find_block(&body, identifier, from).ok_or_else(|| EditError::BlockNotFound {
        identifier: identifier.to_string(),
        label: from.to_string(),
    })?;

    let Some(Structure::Block(block)) = body.get_mut(index) else {
        return Err(EditError::BlockNotFound {
            identifier: identifier.to_string(),
            label: from.to_string(),
        });
    };
    block.labels.clear();
    block.labels.push(hcl::edit::structure::BlockLabel::from(
        label.as_str().to_string(),
    ));

    Ok(body.to_string())
}

pub fn set_output_value(source: &str, name: &str, value: &InputValue) -> Result<String, EditError> {
    set_block_attribute(source, "output", name, "value", value).map_err(|error| match error {
        EditError::BlockNotFound { .. } => EditError::OutputNotFound {
            name: name.to_string(),
        },
        other => other,
    })
}

fn find_block(body: &Body, identifier: &str, label: &str) -> Option<usize> {
    body.iter().position(|structure| match structure {
        Structure::Block(block) => {
            block.ident.as_str() == identifier
                && block.labels.first().map(label_str) == Some(label.to_string())
        }
        Structure::Attribute(_) => false,
    })
}

/// Writes into the `locals` block that declares the name, else the first one, and creates a block
/// only when there is none.
pub fn set_local(source: &str, name: &str, value: &InputValue) -> Result<String, EditError> {
    set_local_expression(source, name, to_expression(value)?)
}

fn set_local_expression(
    source: &str,
    name: &str,
    expression: Expression,
) -> Result<String, EditError> {
    let key = identifier(name)?;
    let mut body = parse(source)?;

    let existing = locals_blocks(&body)
        .into_iter()
        .find(|index| block_at(&body, *index).is_some_and(|b| b.body.has_attribute(name)))
        .or_else(|| locals_blocks(&body).into_iter().next());

    match existing {
        Some(index) => {
            let indent = block_at(&body, index)
                .map(|block| body_indent(&block.body))
                .unwrap_or_else(|| DEFAULT_INDENT.to_string());
            let Some(Structure::Block(block)) = body.get_mut(index) else {
                return Err(EditError::Parse {
                    message: "locals block disappeared".to_string(),
                });
            };
            match block.body.get_attribute_mut(name) {
                Some(mut attribute) => *attribute.value_mut() = expression,
                None => block
                    .body
                    .push(indented(Attribute::new(key, expression), &indent)),
            }
        }
        None => {
            let indent = body_indent(&body);
            let mut block = Block::new(Ident::new("locals"));
            block
                .body
                .push(indented(Attribute::new(key, expression), &indent));
            append(&mut body, block);
        }
    }

    Ok(body.to_string())
}

/// A `locals` block left empty is removed with it.
pub fn remove_local(source: &str, name: &str) -> Result<String, EditError> {
    let mut body = parse(source)?;

    let Some(index) = locals_blocks(&body)
        .into_iter()
        .find(|index| block_at(&body, *index).is_some_and(|b| b.body.has_attribute(name)))
    else {
        return Ok(body.to_string());
    };

    let emptied = match body.get_mut(index) {
        Some(Structure::Block(block)) => {
            block.body.remove_attribute(name);
            block.body.is_empty()
        }
        _ => false,
    };
    if emptied {
        body.remove(index);
    }

    Ok(body.to_string())
}

/// Leaves references for validation to report, as [`rename_module`] does.
pub fn rename_local(source: &str, from: &str, to: &str) -> Result<String, EditError> {
    let body = parse(source)?;
    let Some(index) = locals_blocks(&body)
        .into_iter()
        .find(|index| block_at(&body, *index).is_some_and(|b| b.body.has_attribute(from)))
    else {
        return Err(EditError::LocalNotFound {
            name: from.to_string(),
        });
    };
    let mut expression = block_at(&body, index)
        .and_then(|block| block.body.get_attribute(from))
        .map(|attribute| attribute.value.clone())
        .ok_or_else(|| EditError::LocalNotFound {
            name: from.to_string(),
        })?;
    // The prefix is the gap after `=`; clearing it would emit `leader ="x"`.
    expression.decor_mut().set_prefix(" ");
    expression.decor_mut().set_suffix("");

    let renamed = set_local_expression(source, to, expression)?;
    remove_local(&renamed, from)
}

fn locals_blocks(body: &Body) -> Vec<usize> {
    body.iter()
        .enumerate()
        .filter_map(|(index, structure)| match structure {
            Structure::Block(block) if block.ident.as_str() == "locals" => Some(index),
            _ => None,
        })
        .collect()
}

fn block_at(body: &Body, index: usize) -> Option<&Block> {
    match body.get(index) {
        Some(Structure::Block(block)) => Some(block),
        _ => None,
    }
}

pub fn add_variable(
    source: &str,
    name: &str,
    variable_type: &str,
    description: Option<&str>,
    default: Option<&serde_json::Value>,
) -> Result<String, EditError> {
    let label = identifier(name)?;
    let mut body = parse(source)?;

    let indent = body_indent(&body);
    let mut block = Block::new(Ident::new("variable"));
    block.labels.push(hcl::edit::structure::BlockLabel::from(
        label.as_str().to_string(),
    ));
    // A type is a bare keyword such as `map(string)`, not a quoted string.
    block.body.push(indented(
        Attribute::new(Ident::new("type"), expression_from_hcl(variable_type)?),
        &indent,
    ));
    if let Some(description) = description {
        block.body.push(indented(
            Attribute::new(
                Ident::new("description"),
                Expression::from(description.to_string()),
            ),
            &indent,
        ));
    }
    if let Some(default) = default {
        block.body.push(indented(
            Attribute::new(
                Ident::new("default"),
                to_expression(&InputValue::Literal(default.clone()))?,
            ),
            &indent,
        ));
    }

    append(&mut body, block);
    Ok(body.to_string())
}

pub fn add_output(
    source: &str,
    name: &str,
    value: &InputValue,
    description: Option<&str>,
) -> Result<String, EditError> {
    let label = identifier(name)?;
    let mut body = parse(source)?;

    let indent = body_indent(&body);
    let mut block = Block::new(Ident::new("output"));
    block.labels.push(hcl::edit::structure::BlockLabel::from(
        label.as_str().to_string(),
    ));
    block.body.push(indented(
        Attribute::new(Ident::new("value"), to_expression(value)?),
        &indent,
    ));
    if let Some(description) = description {
        block.body.push(indented(
            Attribute::new(
                Ident::new("description"),
                Expression::from(description.to_string()),
            ),
            &indent,
        ));
    }

    append(&mut body, block);
    Ok(body.to_string())
}

pub fn remove_block(source: &str, identifier: &str, label: &str) -> Result<String, EditError> {
    let mut body = parse(source)?;
    if let Some(index) = find_block(&body, identifier, label) {
        body.remove(index);
    }
    Ok(body.to_string())
}

fn parse(source: &str) -> Result<Body, EditError> {
    Body::from_str(source).map_err(|e| EditError::Parse {
        message: e.to_string(),
    })
}

fn label_str(label: &hcl::edit::structure::BlockLabel) -> String {
    match label {
        hcl::edit::structure::BlockLabel::Ident(ident) => ident.as_str().to_string(),
        hcl::edit::structure::BlockLabel::String(string) => string.value().to_string(),
    }
}

fn find_module(body: &Body, name: &str) -> Option<usize> {
    find_block(body, "module", name)
}

fn with_module<F>(body: &mut Body, name: &str, edit: F) -> Result<(), EditError>
where
    F: FnOnce(&mut Block) -> Result<(), EditError>,
{
    let index = find_module(body, name).ok_or_else(|| EditError::ModuleNotFound {
        name: name.to_string(),
    })?;

    match body.get_mut(index) {
        Some(Structure::Block(block)) => edit(block),
        _ => Err(EditError::ModuleNotFound {
            name: name.to_string(),
        }),
    }
}

fn identifier(name: &str) -> Result<Ident, EditError> {
    Ident::try_new(name).map_err(|_| EditError::InvalidIdentifier {
        name: name.to_string(),
    })
}

fn to_expression(value: &InputValue) -> Result<Expression, EditError> {
    match value {
        // Re-parsing `hcl-rs`'s rendering keeps quoting and escaping in one place.
        InputValue::Literal(json) => expression_from_hcl(&json_to_hcl(json).to_string()),
        InputValue::Expression(raw) => expression_from_hcl(raw),
    }
}

fn expression_from_hcl(raw: &str) -> Result<Expression, EditError> {
    Expression::from_str(raw).map_err(|e| EditError::InvalidExpression {
        value: raw.to_string(),
        message: e.to_string(),
    })
}

/// Keys that are valid identifiers are written bare (`env = "prod"`), as a person would write them.
fn json_to_hcl(value: &serde_json::Value) -> hcl::Expression {
    match value {
        serde_json::Value::Null => hcl::Expression::Null,
        serde_json::Value::Bool(b) => hcl::Expression::Bool(*b),
        serde_json::Value::Number(n) => n
            .as_i64()
            .map(|i| hcl::Expression::Number(i.into()))
            .or_else(|| {
                n.as_f64()
                    .and_then(hcl::Number::from_f64)
                    .map(hcl::Expression::Number)
            })
            .unwrap_or(hcl::Expression::Null),
        serde_json::Value::String(s) => hcl::Expression::String(s.clone()),
        serde_json::Value::Array(items) => {
            hcl::Expression::Array(items.iter().map(json_to_hcl).collect())
        }
        serde_json::Value::Object(map) => {
            hcl::Expression::Object(hcl::Object::from_iter(map.iter().map(|(key, value)| {
                let key = match hcl::Identifier::new(key.clone()) {
                    Ok(identifier) => hcl::ObjectKey::Identifier(identifier),
                    Err(_) => hcl::ObjectKey::Expression(hcl::Expression::String(key.clone())),
                };
                (key, json_to_hcl(value))
            })))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    /// Full of what a regenerating editor would destroy: comments, alignment, a `for` expression.
    const SOURCE: &str = r#"# Networking for the app tier.
variable "name" {
  type = string
}

module "bucket" {
  source  = "infraweave::dev/s3bucket"
  version = "0.1.3"

  # Assets live here.
  bucket_name = "${var.name}-assets"
  tags        = { owner = "platform" }
}

output "ids" {
  value = [for s in module.bucket.subnets : s.id]
}
"#;

    fn literal(value: serde_json::Value) -> InputValue {
        InputValue::Literal(value)
    }

    fn expression(raw: &str) -> InputValue {
        InputValue::Expression(raw.to_string())
    }

    #[test]
    fn setting_an_input_leaves_the_rest_of_the_file_byte_identical() {
        let edited = set_module_input(
            SOURCE,
            "bucket",
            "bucket_name",
            &literal(serde_json::json!("renamed")),
        )
        .expect("edits");

        assert_eq!(
            edited,
            SOURCE.replace(r#""${var.name}-assets""#, r#""renamed""#)
        );
        assert!(edited.contains("# Networking for the app tier."));
        assert!(edited.contains("# Assets live here."));
        assert!(edited.contains("[for s in module.bucket.subnets : s.id]"));
    }

    #[test]
    fn setting_an_absent_input_appends_it() {
        let edited = set_module_input(
            SOURCE,
            "bucket",
            "versioning",
            &literal(serde_json::json!(true)),
        )
        .expect("edits");

        assert!(edited.contains("versioning = true"), "{edited}");
        assert!(edited.contains("# Assets live here."), "{edited}");
        assert!(
            edited.contains(r#"bucket_name = "${var.name}-assets""#),
            "{edited}"
        );
    }

    #[test]
    fn an_expression_input_is_written_as_a_reference_not_a_string() {
        let edited = set_module_input(
            SOURCE,
            "bucket",
            "kms_key_id",
            &expression("aws_kms_key.k.arn"),
        )
        .expect("edits");

        assert!(
            edited.contains("kms_key_id = aws_kms_key.k.arn"),
            "{edited}"
        );
        assert!(!edited.contains(r#""aws_kms_key.k.arn""#), "{edited}");
    }

    #[test]
    fn literal_values_are_quoted_and_escaped() {
        let edited = set_module_input(
            SOURCE,
            "bucket",
            "note",
            &literal(serde_json::json!(r#"has "quotes" and \ backslash"#)),
        )
        .expect("edits");

        Body::from_str(&edited).expect("edited source stays valid HCL");
    }

    #[test]
    fn a_hyphenated_key_stays_bare_because_hcl_allows_it() {
        let edited = set_module_input(
            SOURCE,
            "bucket",
            "tags",
            &literal(serde_json::json!({ "cost-center": "1234" })),
        )
        .expect("edits");

        assert!(edited.contains(r#"cost-center = "1234""#), "{edited}");
        Body::from_str(&edited).expect("valid HCL");
    }

    #[test]
    fn a_key_that_is_not_an_identifier_falls_back_to_quoting() {
        let edited = set_module_input(
            SOURCE,
            "bucket",
            "tags",
            &literal(serde_json::json!({ "has space": "1234" })),
        )
        .expect("edits");

        assert!(edited.contains(r#""has space" = "1234""#), "{edited}");
        Body::from_str(&edited).expect("valid HCL");
    }

    #[test]
    fn collections_are_written_as_hcl_not_json() {
        let edited = set_module_input(
            SOURCE,
            "bucket",
            "tags",
            &literal(serde_json::json!({ "env": "prod", "team": "platform" })),
        )
        .expect("edits");

        assert!(edited.contains("env = \"prod\""), "{edited}");
        Body::from_str(&edited).expect("valid HCL");
    }

    #[test]
    fn removing_an_input_leaves_the_others() {
        let edited = remove_module_input(SOURCE, "bucket", "tags").expect("edits");
        assert!(!edited.contains("tags"), "{edited}");
        assert!(edited.contains("bucket_name"), "{edited}");
        assert!(edited.contains("# Assets live here."), "{edited}");
    }

    #[test]
    fn removing_an_input_that_is_not_set_is_a_no_op() {
        let edited = remove_module_input(SOURCE, "bucket", "never_set").expect("edits");
        assert_eq!(edited, SOURCE);
    }

    #[test]
    fn setting_the_version_updates_in_place() {
        let edited = set_module_version(SOURCE, "bucket", "0.2.0").expect("edits");
        assert!(edited.contains(r#"version = "0.2.0""#), "{edited}");
        assert!(!edited.contains(r#"version = "0.1.3""#), "{edited}");
    }

    #[test]
    fn adding_a_module_appends_a_well_formed_block() {
        let edited = add_module(
            SOURCE,
            &NewModule {
                name: "queue".to_string(),
                source: "registry.acme.com/module/sqsqueue/aws".to_string(),
                version: Some("~> 1.0".to_string()),
                inputs: vec![
                    (
                        "queue_name".to_string(),
                        literal(serde_json::json!("events")),
                    ),
                    (
                        "notification_arn".to_string(),
                        expression("module.bucket.bucket_arn"),
                    ),
                ],
            },
        )
        .expect("edits");

        assert!(edited.contains(r#"module "queue""#), "{edited}");
        assert!(
            edited.contains("notification_arn = module.bucket.bucket_arn"),
            "{edited}"
        );
        assert!(
            edited.contains("# Networking for the app tier."),
            "{edited}"
        );
        Body::from_str(&edited).expect("valid HCL");
    }

    #[test]
    fn an_added_block_is_indented_and_separated() {
        let base = "variable \"name\" {\n  type = string\n}\n";
        let edited = add_module(
            base,
            &NewModule {
                name: "bucket".to_string(),
                source: "infraweave::stable/s3bucket".to_string(),
                version: Some("0.0.56".to_string()),
                inputs: vec![],
            },
        )
        .expect("edits");

        assert_eq!(
            edited,
            concat!(
                "variable \"name\" {\n",
                "  type = string\n",
                "}\n",
                "\n",
                "module \"bucket\" {\n",
                "  source = \"infraweave::stable/s3bucket\"\n",
                "  version = \"0.0.56\"\n",
                "}\n",
            )
        );
    }

    #[test]
    fn an_added_variable_and_output_are_indented_too() {
        let base = "module \"a\" {\n  source = \"./a\"\n}\n";
        let with_variable =
            add_variable(base, "size", "number", None, Some(&serde_json::json!(3))).expect("var");
        assert!(
            with_variable.ends_with("\nvariable \"size\" {\n  type = number\n  default = 3\n}\n"),
            "{with_variable}"
        );

        let with_output = add_output(base, "id", &expression("module.a.id"), None).expect("output");
        assert!(
            with_output.ends_with("\noutput \"id\" {\n  value = module.a.id\n}\n"),
            "{with_output}"
        );
    }

    #[test]
    fn an_appended_argument_matches_the_files_own_indentation() {
        // Four spaces, not this crate's default of two.
        let base = "module \"a\" {\n    source = \"./a\"\n}\n";
        let edited =
            set_module_input(base, "a", "size", &literal(serde_json::json!(3))).expect("edits");
        assert_eq!(
            edited,
            "module \"a\" {\n    source = \"./a\"\n    size = 3\n}\n"
        );
    }

    #[test]
    fn a_leading_comment_is_not_mistaken_for_indentation() {
        let base = "module \"a\" {\n  # why this exists\n  source = \"./a\"\n}\n";
        let edited =
            set_module_input(base, "a", "size", &literal(serde_json::json!(3))).expect("edits");
        assert_eq!(
            edited,
            "module \"a\" {\n  # why this exists\n  source = \"./a\"\n  size = 3\n}\n"
        );
    }

    #[test]
    fn adding_a_module_that_exists_is_refused() {
        assert_eq!(
            add_module(
                SOURCE,
                &NewModule {
                    name: "bucket".to_string(),
                    source: "x".to_string(),
                    version: None,
                    inputs: vec![],
                },
            ),
            Err(EditError::ModuleExists {
                name: "bucket".to_string()
            })
        );
    }

    #[test]
    fn removing_a_module_leaves_the_surrounding_file() {
        let edited = remove_module(SOURCE, "bucket").expect("edits");
        assert!(!edited.contains(r#"module "bucket""#), "{edited}");
        assert!(edited.contains(r#"variable "name""#), "{edited}");
        assert!(
            edited.contains("# Networking for the app tier."),
            "{edited}"
        );
    }

    #[test]
    fn renaming_a_module_changes_only_its_label() {
        let edited = rename_module(SOURCE, "bucket", "assets").expect("edits");
        assert!(edited.contains(r#"module "assets""#), "{edited}");
        // References are left for validation to report.
        assert!(edited.contains("module.bucket.subnets"), "{edited}");
    }

    #[test]
    fn setting_a_local_creates_a_block_when_there_is_none() {
        let base = "variable \"name\" {\n  type = string\n}\n";
        let edited = set_local(base, "prefix", &expression(r#""${var.name}-""#)).expect("edits");
        assert_eq!(
            edited,
            concat!(
                "variable \"name\" {\n",
                "  type = string\n",
                "}\n",
                "\n",
                "locals {\n",
                "  prefix = \"${var.name}-\"\n",
                "}\n",
            )
        );
    }

    #[test]
    fn a_second_local_joins_the_existing_block() {
        let edited = set_local(SOURCE, "prefix", &literal(serde_json::json!("p")))
            .and_then(|s| set_local(&s, "suffix", &literal(serde_json::json!("s"))))
            .expect("edits");

        assert_eq!(edited.matches("locals {").count(), 1);
        assert!(edited.contains("prefix = \"p\""), "{edited}");
        assert!(edited.contains("suffix = \"s\""), "{edited}");
        assert!(edited.contains("# Assets live here."), "{edited}");
        Body::from_str(&edited).expect("valid HCL");
    }

    #[test]
    fn setting_an_existing_local_updates_it_in_place() {
        let base = "locals {\n  # why\n  prefix = \"old\"\n  other  = 1\n}\n";
        let edited = set_local(base, "prefix", &literal(serde_json::json!("new"))).expect("edits");
        assert_eq!(edited, base.replace("\"old\"", "\"new\""));
        assert!(edited.contains("# why"), "{edited}");
    }

    #[test]
    fn a_local_can_reference_a_variable_and_wrap_it() {
        let base = "variable \"name\" {\n  type = string\n}\n";
        let edited = set_local(
            base,
            "bucket",
            &expression(r#""${var.name}-assets-${var.name}""#),
        )
        .expect("edits");
        assert!(
            edited.contains(r#"bucket = "${var.name}-assets-${var.name}""#),
            "{edited}"
        );
        Body::from_str(&edited).expect("valid HCL");
    }

    #[test]
    fn removing_the_last_local_removes_the_block() {
        let base = "locals {\n  only = 1\n}\n\nmodule \"a\" {\n  source = \"./a\"\n}\n";
        let edited = remove_local(base, "only").expect("edits");
        assert!(!edited.contains("locals"), "{edited}");
        assert!(edited.contains(r#"module "a""#), "{edited}");
    }

    #[test]
    fn removing_one_of_several_locals_keeps_the_block() {
        let base = "locals {\n  a = 1\n  b = 2\n}\n";
        let edited = remove_local(base, "a").expect("edits");
        assert!(edited.contains("locals"), "{edited}");
        assert!(!edited.contains("a = 1"), "{edited}");
        assert!(edited.contains("b = 2"), "{edited}");
    }

    #[test]
    fn removing_a_local_that_is_not_declared_is_a_no_op() {
        assert_eq!(remove_local(SOURCE, "nope").expect("edits"), SOURCE);
    }

    #[test]
    fn renaming_a_local_moves_its_value() {
        let base = "locals {\n  prefix = \"${var.name}-\"\n}\n";
        let edited = rename_local(base, "prefix", "leader").expect("edits");
        assert!(edited.contains(r#"leader = "${var.name}-""#), "{edited}");
        assert!(!edited.contains("prefix ="), "{edited}");
    }

    #[test]
    fn renaming_a_local_that_does_not_exist_says_so() {
        assert_eq!(
            rename_local(SOURCE, "nope", "other"),
            Err(EditError::LocalNotFound {
                name: "nope".to_string()
            })
        );
    }

    #[test]
    fn adding_a_variable_writes_the_type_as_a_keyword() {
        let edited = add_variable(
            SOURCE,
            "retention_days",
            "number",
            Some("How long to keep objects"),
            Some(&serde_json::json!(90)),
        )
        .expect("edits");

        assert!(edited.contains("type = number"), "{edited}");
        assert!(!edited.contains(r#"type = "number""#), "{edited}");
        assert!(edited.contains("default = 90"), "{edited}");
        Body::from_str(&edited).expect("valid HCL");
    }

    #[test]
    fn setting_one_kind_of_repeat_removes_the_other() {
        let base = "module \"a\" {\n  source   = \"./a\"\n  for_each = toset([])\n}\n";
        let edited = set_module_repeat(base, "a", Some(("count", "2"))).expect("edits");
        assert!(edited.contains("count = 2"), "{edited}");
        assert!(!edited.contains("for_each"), "{edited}");
    }

    #[test]
    fn clearing_repeat_removes_both() {
        let base = "module \"a\" {\n  source = \"./a\"\n  count  = 2\n}\n";
        let edited = set_module_repeat(base, "a", None).expect("edits");
        assert_eq!(edited, "module \"a\" {\n  source = \"./a\"\n}\n");
    }

    #[test]
    fn changing_the_repeat_expression_keeps_the_kind() {
        let base = "module \"a\" {\n  source   = \"./a\"\n  for_each = toset([])\n}\n";
        let edited = set_module_repeat(base, "a", Some(("for_each", "var.names"))).expect("edits");
        assert_eq!(
            edited,
            "module \"a\" {\n  source   = \"./a\"\n  for_each = var.names\n}\n"
        );
    }

    #[test]
    fn an_unknown_repeat_kind_is_refused() {
        assert_eq!(
            set_module_repeat(SOURCE, "bucket", Some(("whenever", "1"))),
            Err(EditError::InvalidRepeat {
                kind: "whenever".to_string()
            })
        );
    }

    #[test]
    fn a_variables_attributes_can_be_changed() {
        let base = "variable \"name\" {\n  type = string\n}\n";

        let typed = set_block_attribute(base, "variable", "name", "type", &expression("number"))
            .expect("type");
        assert!(typed.contains("type = number"), "{typed}");

        let described = set_block_attribute(
            base,
            "variable",
            "name",
            "description",
            &literal(serde_json::json!("What to call it")),
        )
        .expect("description");
        assert!(
            described.contains(r#"description = "What to call it""#),
            "{described}"
        );
        assert!(described.contains("type = string"), "{described}");
        Body::from_str(&described).expect("valid HCL");
    }

    #[test]
    fn clearing_a_default_removes_the_attribute() {
        let base = "variable \"name\" {\n  type    = string\n  default = \"x\"\n}\n";
        let edited = remove_block_attribute(base, "variable", "name", "default").expect("edits");
        assert!(!edited.contains("default"), "{edited}");
        assert!(edited.contains("type"), "{edited}");
    }

    #[test]
    fn clearing_an_attribute_that_is_not_set_is_a_no_op() {
        let base = "variable \"name\" {\n  type = string\n}\n";
        assert_eq!(
            remove_block_attribute(base, "variable", "name", "default").expect("edits"),
            base
        );
    }

    #[test]
    fn renaming_a_variable_changes_only_its_label() {
        let base = "variable \"name\" {\n  # the app name\n  type = string\n}\n\nmodule \"a\" {\n  source = \"./a\"\n  x      = var.name\n}\n";
        let edited = rename_block(base, "variable", "name", "app").expect("edits");
        assert!(edited.contains(r#"variable "app""#), "{edited}");
        assert!(edited.contains("# the app name"), "{edited}");
        // References are left for validation to report.
        assert!(edited.contains("var.name"), "{edited}");
    }

    #[test]
    fn renaming_onto_an_existing_name_is_refused() {
        let base = "variable \"a\" {\n  type = string\n}\n\nvariable \"b\" {\n  type = string\n}\n";
        assert_eq!(
            rename_block(base, "variable", "a", "b"),
            Err(EditError::BlockExists {
                identifier: "variable".to_string(),
                label: "b".to_string()
            })
        );
    }

    #[test]
    fn editing_a_block_that_does_not_exist_says_which() {
        assert_eq!(
            set_block_attribute(SOURCE, "variable", "nope", "type", &expression("string")),
            Err(EditError::BlockNotFound {
                identifier: "variable".to_string(),
                label: "nope".to_string()
            })
        );
    }

    #[test]
    fn setting_an_output_value_replaces_it_in_place() {
        let base = "output \"arn\" {\n  # exposed for the app\n  value = module.a.old\n}\n";
        let edited = set_output_value(base, "arn", &expression("module.a.new")).expect("edits");
        assert_eq!(edited, base.replace("module.a.old", "module.a.new"));
        assert!(edited.contains("# exposed for the app"), "{edited}");
    }

    #[test]
    fn setting_a_value_on_an_output_that_has_none_adds_it() {
        let base = "output \"arn\" {\n  description = \"the arn\"\n}\n";
        let edited = set_output_value(base, "arn", &expression("module.a.arn")).expect("edits");
        assert!(edited.contains("value = module.a.arn"), "{edited}");
        assert!(edited.contains("description"), "{edited}");
        Body::from_str(&edited).expect("valid HCL");
    }

    #[test]
    fn setting_an_unknown_output_says_so() {
        assert_eq!(
            set_output_value(SOURCE, "nope", &expression("module.a.b")),
            Err(EditError::OutputNotFound {
                name: "nope".to_string()
            })
        );
    }

    #[test]
    fn adding_an_output_writes_a_reference() {
        let edited = add_output(
            SOURCE,
            "arn",
            &expression("module.bucket.bucket_arn"),
            Some("The bucket ARN"),
        )
        .expect("edits");

        assert!(
            edited.contains("value = module.bucket.bucket_arn"),
            "{edited}"
        );
        Body::from_str(&edited).expect("valid HCL");
    }

    #[test]
    fn a_complex_type_is_accepted() {
        let edited = add_variable(SOURCE, "tags", "map(string)", None, None).expect("edits");
        assert!(edited.contains("type = map(string)"), "{edited}");
        Body::from_str(&edited).expect("valid HCL");
    }

    #[test]
    fn editing_an_unknown_module_says_so() {
        assert_eq!(
            set_module_input(SOURCE, "nope", "x", &literal(serde_json::json!(1))),
            Err(EditError::ModuleNotFound {
                name: "nope".to_string()
            })
        );
    }

    #[test]
    fn an_invalid_expression_is_refused_rather_than_written() {
        let error = set_module_input(SOURCE, "bucket", "x", &expression("= = ="))
            .expect_err("should refuse");
        assert!(
            matches!(error, EditError::InvalidExpression { .. }),
            "{error:?}"
        );
    }

    #[test]
    fn an_invalid_identifier_is_refused() {
        assert_eq!(
            set_module_input(
                SOURCE,
                "bucket",
                "not a name",
                &literal(serde_json::json!(1))
            ),
            Err(EditError::InvalidIdentifier {
                name: "not a name".to_string()
            })
        );
    }

    #[test]
    fn unparseable_source_is_reported_not_silently_rewritten() {
        let error = set_module_input("module {{{", "b", "x", &literal(serde_json::json!(1)))
            .expect_err("should fail");
        assert!(matches!(error, EditError::Parse { .. }), "{error:?}");
    }

    #[test]
    fn a_sequence_of_edits_composes() {
        let mut source = SOURCE.to_string();
        source = add_variable(
            &source,
            "env",
            "string",
            None,
            Some(&serde_json::json!("dev")),
        )
        .expect("var");
        source = set_module_input(
            &source,
            "bucket",
            "bucket_name",
            &expression(r#""${var.name}-${var.env}""#),
        )
        .expect("input");
        source = add_module(
            &source,
            &NewModule {
                name: "queue".to_string(),
                source: "infraweave::dev/sqsqueue".to_string(),
                version: Some("1.0.0".to_string()),
                inputs: vec![(
                    "notification_arn".to_string(),
                    expression("module.bucket.bucket_arn"),
                )],
            },
        )
        .expect("module");

        Body::from_str(&source).expect("valid HCL after a session of edits");
        assert!(source.contains("# Assets live here."), "{source}");
        assert!(
            source.contains("# Networking for the app tier."),
            "{source}"
        );
        assert!(source.contains(r#"variable "env""#), "{source}");
        assert!(source.contains(r#"module "queue""#), "{source}");
    }

    #[test]
    fn a_block_appended_to_a_comment_only_file_goes_below_the_comment() {
        let header = "# Every module here is published in the catalog.\n";
        let edited = add_module(
            header,
            &NewModule {
                name: "bucket".to_string(),
                source: "infraweave::dev/s3bucket".to_string(),
                version: Some("0.1.3".to_string()),
                inputs: vec![],
            },
        )
        .expect("appends");

        assert_eq!(
            edited,
            "# Every module here is published in the catalog.\n\nmodule \"bucket\" {\n  source = \"infraweave::dev/s3bucket\"\n  version = \"0.1.3\"\n}\n"
        );
    }

    #[test]
    fn a_trailing_comment_stays_above_what_is_appended_after_it() {
        let source = "variable \"name\" {\n  type = string\n}\n\n# Anything below is generated.\n";
        let edited = add_variable(source, "region", "string", None, None).expect("appends");
        assert_eq!(
            edited,
            "variable \"name\" {\n  type = string\n}\n\n# Anything below is generated.\n\nvariable \"region\" {\n  type = string\n}\n"
        );
    }
}
