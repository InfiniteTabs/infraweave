//! What `count` and `for_each` accept, checked while editing rather than when OpenTofu plans, and
//! what a module could be repeated over. An unknown type is never a complaint.

use crate::{
    parse::ParsedStack,
    types::{Type, TypeEnv},
    validate::Diagnostic,
};
use hcl::expr::Expression;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepeatKind {
    Count,
    ForEach,
}

impl RepeatKind {
    pub fn as_str(self) -> &'static str {
        match self {
            RepeatKind::Count => "count",
            RepeatKind::ForEach => "for_each",
        }
    }

    pub fn parse(name: &str) -> Option<RepeatKind> {
        match name {
            "count" => Some(RepeatKind::Count),
            "for_each" => Some(RepeatKind::ForEach),
            _ => None,
        }
    }
}

/// A change that would make an expression work, ready to apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepeatFix {
    /// What the button says, e.g. `Wrap in toset()`.
    pub label: String,
    pub expression: String,
    /// A fix may move a block from `count` to `for_each`.
    pub kind: RepeatKind,
}

#[derive(Debug, Clone, Default)]
pub struct RepeatCheck {
    pub type_name: Option<String>,
    pub diagnostics: Vec<Diagnostic>,
    /// Instance keys, when the expression is a literal.
    pub instances: Option<Vec<String>>,
    pub fix: Option<RepeatFix>,
    /// Names the repetition brings into scope, e.g. `each.value.name`.
    pub bindings: Vec<Binding>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binding {
    pub expression: String,
    pub type_name: String,
    pub detail: String,
}

impl RepeatCheck {
    pub fn ok(&self) -> bool {
        !crate::validate::has_errors(&self.diagnostics)
    }
}

/// Attribute names conventionally unique in OpenTofu configurations, best first.
const KEY_ATTRIBUTES: [&str; 5] = ["name", "id", "key", "identifier", "slug"];

pub fn check(kind: RepeatKind, expr: &Expression, env: &TypeEnv) -> RepeatCheck {
    let inferred = crate::types::infer(expr, env);
    let rendered = crate::parse::render_expression(expr);

    let mut check = RepeatCheck {
        type_name: (!inferred.is_unknown()).then(|| inferred.to_string()),
        ..RepeatCheck::default()
    };

    match kind {
        RepeatKind::ForEach => {
            check.instances = static_keys(expr);
            check_for_each(&inferred, &rendered, &mut check);
        }
        RepeatKind::Count => check_count(&inferred, &rendered, &mut check),
    }
    check.bindings = bindings(kind, &inferred);

    check
}

pub fn check_source(parsed: &ParsedStack, kind: RepeatKind, expression: &str) -> RepeatCheck {
    check_expression(kind, expression, &parsed.type_env())
}

pub fn check_expression(kind: RepeatKind, expression: &str, env: &TypeEnv) -> RepeatCheck {
    if expression.trim().is_empty() {
        return RepeatCheck {
            diagnostics: vec![Diagnostic::error(
                "repeat-expression-missing",
                format!("`{}` needs something to repeat over", kind.as_str()),
            )],
            ..RepeatCheck::default()
        };
    }

    let Some(expr) = parse_expression(expression) else {
        return RepeatCheck {
            diagnostics: vec![Diagnostic::error(
                "repeat-expression-invalid",
                format!("`{expression}` is not a valid expression"),
            )],
            ..RepeatCheck::default()
        };
    };

    check(kind, &expr, env)
}

fn parse_expression(expression: &str) -> Option<Expression> {
    let body = hcl::parse(&format!("__expr = {expression}\n")).ok()?;
    body.attributes()
        .next()
        .map(|attribute| attribute.expr().clone())
}

/// Names a block repeated over `collection` can read; object elements are expanded one level.
pub fn bindings(kind: RepeatKind, collection: &Type) -> Vec<Binding> {
    if kind == RepeatKind::Count {
        return vec![Binding {
            expression: "count.index".to_string(),
            type_name: "number".to_string(),
            detail: "Which copy this is, counting from 0".to_string(),
        }];
    }

    let key_type = match collection {
        Type::Set(element) => (**element).clone(),
        Type::Map(_) | Type::Object(_) => Type::String,
        _ => Type::Any,
    };
    let element = collection.element().unwrap_or(Type::Any);

    let mut bindings = vec![
        Binding {
            expression: "each.key".to_string(),
            type_name: key_type.to_string(),
            detail: "The key of this instance".to_string(),
        },
        Binding {
            expression: "each.value".to_string(),
            type_name: element.to_string(),
            detail: "The element this instance came from".to_string(),
        },
    ];

    if let Type::Object(fields) = &element {
        for (name, field) in fields {
            bindings.push(Binding {
                expression: format!("each.value.{name}"),
                type_name: field.to_string(),
                detail: format!("`{name}` of this instance's element"),
            });
        }
    }

    bindings
}

fn check_for_each(inferred: &Type, rendered: &str, check: &mut RepeatCheck) {
    match inferred {
        Type::Any => {}

        // The two shapes OpenTofu accepts.
        Type::Map(_) | Type::Object(_) => {}
        Type::Set(element) if **element == Type::String || element.is_unknown() => {}

        Type::Set(element) => {
            check.diagnostics.push(Diagnostic::error(
                "for-each-keys-must-be-strings",
                format!(
                    "`for_each` names each instance after the element it came from, so a set has to hold strings; this is a set of {element}. Build a map instead, so the keys are ones you chose"
                ),
            ));
            check.fix = map_from_elements(rendered, element);
        }

        Type::List(_) | Type::Tuple(_) => {
            let element = inferred.element().unwrap_or(Type::Any);
            if element == Type::String || element.is_unknown() {
                check.diagnostics.push(Diagnostic::error(
                    "for-each-needs-a-set",
                    "`for_each` will not take a list: instances would be keyed by position, and every position after a removed element would shift, destroying and recreating resources that did not change. Wrap it in `toset(...)` to key each instance by its own value".to_string(),
                ));
                check.fix = Some(RepeatFix {
                    label: "Wrap in toset()".to_string(),
                    expression: format!("toset({rendered})"),
                    kind: RepeatKind::ForEach,
                });
            } else {
                check.diagnostics.push(Diagnostic::error(
                    "for-each-needs-a-set",
                    format!(
                        "`for_each` takes a map or a set of strings, and this is a list of {element}. Turn it into a map so each instance gets a stable key of your choosing"
                    ),
                ));
                check.fix = map_from_elements(rendered, &element);
            }
        }

        scalar => {
            check.diagnostics.push(Diagnostic::error(
                "for-each-not-a-collection",
                format!(
                    "`for_each` needs something with elements — a map, or a set of strings — and this is {}. For a fixed number of copies use `count`; to loop over several values, declare the input as `set(string)` or `list(string)`",
                    article(scalar)
                ),
            ));
        }
    }
}

fn check_count(inferred: &Type, rendered: &str, check: &mut RepeatCheck) {
    match inferred {
        Type::Any | Type::Number => {}

        Type::Bool => {
            check.diagnostics.push(Diagnostic::error(
                "count-not-a-number",
                "`count` is a number of copies, not a switch. Use a conditional to turn a flag into a count".to_string(),
            ));
            check.fix = Some(RepeatFix {
                label: "Use a conditional".to_string(),
                expression: format!("{rendered} ? 1 : 0"),
                kind: RepeatKind::Count,
            });
        }

        collection if collection.is_collection() => {
            check.diagnostics.push(Diagnostic::error(
                "count-not-a-number",
                format!(
                    "`count` is a number of copies, and this is {}. `for_each` is what loops over a collection, and it keys each instance by its element, so removing one does not renumber the rest",
                    article(collection)
                ),
            ));
            check.fix = for_each_from(collection, rendered);
        }

        Type::String => {
            // OpenTofu converts a numeric string, so this is a warning rather than an error.
            check.diagnostics.push(Diagnostic::warning(
                "count-from-a-string",
                "`count` is a number, and this is a string. It works only while the string holds a number, and fails at plan time when it does not".to_string(),
            ));
        }

        _ => {}
    }
}

/// `a list of string`, `a string` — for messages that read as sentences.
fn article(t: &Type) -> String {
    match t {
        Type::List(inner) => format!("a list of {inner}"),
        Type::Set(inner) => format!("a set of {inner}"),
        Type::Map(inner) => format!("a map of {inner}"),
        Type::Tuple(_) => "a list".to_string(),
        Type::Object(_) => "an object".to_string(),
        Type::Any => "of unknown type".to_string(),
        other => format!("a {other}"),
    }
}

fn map_from_elements(rendered: &str, element: &Type) -> Option<RepeatFix> {
    let key = key_attribute(element)?;
    Some(RepeatFix {
        label: format!("Key by {key}"),
        expression: format!("{{ for item in {rendered} : item.{key} => item }}"),
        kind: RepeatKind::ForEach,
    })
}

fn for_each_from(collection: &Type, rendered: &str) -> Option<RepeatFix> {
    match collection {
        Type::Map(_) | Type::Object(_) => Some(RepeatFix {
            label: "Switch to for_each".to_string(),
            expression: rendered.to_string(),
            kind: RepeatKind::ForEach,
        }),
        Type::Set(element) | Type::List(element) if **element == Type::String => Some(RepeatFix {
            label: "Switch to for_each".to_string(),
            expression: format!("toset({rendered})"),
            kind: RepeatKind::ForEach,
        }),
        Type::List(element) | Type::Set(element) => map_from_elements(rendered, element),
        Type::Tuple(_) => Some(RepeatFix {
            label: "Switch to for_each".to_string(),
            expression: format!("toset({rendered})"),
            kind: RepeatKind::ForEach,
        }),
        _ => None,
    }
}

/// An instance key for `element`: a conventional name, then a suffixed one such as
/// `cluster_name`, then any string attribute.
fn key_attribute(element: &Type) -> Option<&str> {
    let Type::Object(fields) = element else {
        return None;
    };
    let keyable = |candidate: &Type| matches!(candidate, Type::String | Type::Number);

    if let Some((name, _)) = KEY_ATTRIBUTES
        .iter()
        .find_map(|candidate| fields.get_key_value(*candidate))
        .filter(|(_, declared)| keyable(declared))
    {
        return Some(name.as_str());
    }

    if let Some((name, _)) = fields.iter().find(|(name, declared)| {
        keyable(declared)
            && KEY_ATTRIBUTES
                .iter()
                .any(|candidate| name.ends_with(&format!("_{candidate}")))
    }) {
        return Some(name.as_str());
    }

    fields
        .iter()
        .find(|(_, declared)| **declared == Type::String)
        .map(|(name, _)| name.as_str())
}

/// Reads the keys straight off a literal expression, e.g. `toset(["a", "b"])`.
pub fn static_keys(expr: &Expression) -> Option<Vec<String>> {
    match expr {
        Expression::Array(items) => items
            .iter()
            .map(|item| match item {
                Expression::String(text) => Some(text.clone()),
                Expression::Number(number) => Some(number.to_string()),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()
            .map(dedup),
        Expression::Object(object) => object
            .iter()
            .map(|(key, _)| match key {
                hcl::ObjectKey::Identifier(identifier) => Some(identifier.as_str().to_string()),
                hcl::ObjectKey::Expression(Expression::String(text)) => Some(text.clone()),
                _ => None,
            })
            .collect::<Option<Vec<_>>>(),
        Expression::FuncCall(call) => match call.name.to_string().as_str() {
            // These all preserve the elements; only the shape changes.
            "toset" | "tolist" | "sort" | "distinct" | "compact" | "keys" => {
                call.args.first().and_then(static_keys)
            }
            _ => None,
        },
        Expression::Parenthesis(inner) => static_keys(inner),
        _ => None,
    }
}

fn dedup(mut keys: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::BTreeSet::new();
    keys.retain(|key| seen.insert(key.clone()));
    keys
}

/// Where a suggestion came from, so an editor can group them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Variable,
    Local,
    Module,
    /// A shape to fill in, not a reference to anything that exists yet.
    Pattern,
}

impl Origin {
    pub fn as_str(self) -> &'static str {
        match self {
            Origin::Variable => "variable",
            Origin::Local => "local",
            Origin::Module => "module",
            Origin::Pattern => "pattern",
        }
    }
}

/// Something the author could repeat this module over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion {
    pub kind: RepeatKind,
    /// The expression to write, e.g. `toset(var.regions)`.
    pub expression: String,
    /// What is looped over, e.g. `var.regions`.
    pub label: String,
    pub detail: String,
    pub type_name: String,
    pub origin: Origin,
}

/// What this stack offers to repeat `call` over, best first, each shaped into a valid expression:
/// a list wrapped in `toset(...)`, a list of objects keyed by a `for`.
pub fn suggestions(parsed: &ParsedStack, call: &str) -> Vec<Suggestion> {
    let env = parsed.type_env();
    let mut suggestions = Vec::new();

    for variable in &parsed.variables {
        let declared = env
            .variables
            .get(&variable.name)
            .cloned()
            .unwrap_or(Type::Any);
        suggestions.extend(from_candidate(
            &format!("var.{}", variable.name),
            &declared,
            Origin::Variable,
        ));
    }

    for local in &parsed.locals {
        let inferred = env.locals.get(&local.name).cloned().unwrap_or(Type::Any);
        suggestions.extend(from_candidate(
            &format!("local.{}", local.name),
            &inferred,
            Origin::Local,
        ));
    }

    // A `for_each` module is a map of its instances, so looping over it pairs two modules up.
    for other in &parsed.module_calls {
        if other.name == call {
            continue;
        }
        if other.meta.repeat_kind() == Some("for_each") {
            suggestions.push(Suggestion {
                kind: RepeatKind::ForEach,
                expression: format!("module.{}", other.name),
                label: format!("module.{}", other.name),
                detail: format!(
                    "One instance for each instance of module \"{}\", with the same keys",
                    other.name
                ),
                type_name: "map(object)".to_string(),
                origin: Origin::Module,
            });
        }
    }

    // Starting points for a stack that declares nothing that fits yet.
    suggestions.push(Suggestion {
        kind: RepeatKind::ForEach,
        expression: r#"toset(["first", "second"])"#.to_string(),
        label: "A fixed set of names".to_string(),
        detail: "One instance per name, keyed by the name itself".to_string(),
        type_name: "set(string)".to_string(),
        origin: Origin::Pattern,
    });
    suggestions.push(Suggestion {
        kind: RepeatKind::ForEach,
        expression: r#"{ first = { }, second = { } }"#.to_string(),
        label: "A map you fill in".to_string(),
        detail: "One instance per key, with per-instance settings in each value".to_string(),
        type_name: "map(object)".to_string(),
        origin: Origin::Pattern,
    });
    suggestions.push(Suggestion {
        kind: RepeatKind::Count,
        expression: "2".to_string(),
        label: "A fixed number".to_string(),
        detail: "That many copies, addressed by position".to_string(),
        type_name: "number".to_string(),
        origin: Origin::Pattern,
    });

    // Known shapes before guesses; the sort is stable, so declaration order survives.
    suggestions.sort_by_key(|suggestion| suggestion.type_name == "any");
    suggestions
}

fn from_candidate(reference: &str, declared: &Type, origin: Origin) -> Vec<Suggestion> {
    // A literal list infers as a tuple.
    let declared = match declared {
        Type::Tuple(_) => Type::List(Box::new(declared.element().unwrap_or(Type::Any))),
        other => other.clone(),
    };
    let mut suggestions = Vec::new();

    match &declared {
        Type::Map(element) => suggestions.push(Suggestion {
            kind: RepeatKind::ForEach,
            expression: reference.to_string(),
            label: reference.to_string(),
            detail: format!("One instance per key, each getting its {element} as `each.value`"),
            type_name: declared.to_string(),
            origin,
        }),
        Type::Object(fields) => suggestions.push(Suggestion {
            kind: RepeatKind::ForEach,
            expression: reference.to_string(),
            label: reference.to_string(),
            detail: format!("One instance per key ({})", names(fields.keys())),
            type_name: declared.to_string(),
            origin,
        }),
        Type::Set(element) if **element == Type::String || element.is_unknown() => suggestions
            .push(Suggestion {
                kind: RepeatKind::ForEach,
                expression: reference.to_string(),
                label: reference.to_string(),
                detail: "One instance per element, keyed by the element".to_string(),
                type_name: declared.to_string(),
                origin,
            }),
        Type::List(element) if **element == Type::String || element.is_unknown() => suggestions
            .push(Suggestion {
                kind: RepeatKind::ForEach,
                expression: format!("toset({reference})"),
                label: reference.to_string(),
                detail: "One instance per element, keyed by the element rather than by position"
                    .to_string(),
                type_name: format!("set({element})"),
                origin,
            }),
        Type::List(element) | Type::Set(element) => {
            if let Some(key) = key_attribute(element) {
                suggestions.push(Suggestion {
                    kind: RepeatKind::ForEach,
                    expression: format!("{{ for item in {reference} : item.{key} => item }}"),
                    label: reference.to_string(),
                    detail: format!("One instance per element, keyed by its `{key}`"),
                    type_name: format!("map({element})"),
                    origin,
                });
            }
            suggestions.push(Suggestion {
                kind: RepeatKind::Count,
                expression: format!("length({reference})"),
                label: format!("length({reference})"),
                detail: "As many copies as there are elements, addressed by position".to_string(),
                type_name: "number".to_string(),
                origin,
            });
        }
        Type::Number => suggestions.push(Suggestion {
            kind: RepeatKind::Count,
            expression: reference.to_string(),
            label: reference.to_string(),
            detail: "That many copies, addressed by position".to_string(),
            type_name: "number".to_string(),
            origin,
        }),
        Type::Bool => suggestions.push(Suggestion {
            kind: RepeatKind::Count,
            expression: format!("{reference} ? 1 : 0"),
            label: reference.to_string(),
            detail: "One instance while this is true, none while it is false".to_string(),
            type_name: "number".to_string(),
            origin,
        }),
        // Offered anyway, or a stack whose inputs are untyped gets an empty picker.
        Type::Any => suggestions.push(Suggestion {
            kind: RepeatKind::ForEach,
            expression: reference.to_string(),
            label: reference.to_string(),
            detail: "No declared type: this works as written if it holds a map or a set of strings"
                .to_string(),
            type_name: "any".to_string(),
            origin,
        }),
        _ => {}
    }

    suggestions
}

fn names<'a>(keys: impl Iterator<Item = &'a String>) -> String {
    let all: Vec<&str> = keys.map(String::as_str).collect();
    match all.len() {
        0 => "no keys".to_string(),
        1..=3 => all.join(", "),
        _ => format!("{}, … and {} more", all[..3].join(", "), all.len() - 3),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{parse::parse_stack, ComposeConfig, SourceFile};
    use pretty_assertions::assert_eq;

    fn stack(contents: &str) -> ParsedStack {
        parse_stack(
            &[SourceFile::new("main.tf", contents)],
            &ComposeConfig::default(),
        )
        .expect("parses")
    }

    fn expr(src: &str) -> Expression {
        let body = hcl::parse(&format!("x = {src}\n")).expect("valid HCL");
        body.attributes()
            .next()
            .expect("one attribute")
            .expr()
            .clone()
    }

    const DECLARATIONS: &str = r#"
variable "name"     { type = string }
variable "clusters" { type = list(string) }
variable "regions"  { type = set(string) }
variable "tags"     { type = map(string) }
variable "replicas" { type = number }
variable "enabled"  { type = bool }
variable "buckets"  { type = list(object({ name = string, versioned = bool })) }
"#;

    fn check_in(stack_source: &str, kind: RepeatKind, expression: &str) -> RepeatCheck {
        let parsed = stack(stack_source);
        check(kind, &expr(expression), &parsed.type_env())
    }

    fn codes(check: &RepeatCheck) -> Vec<&str> {
        check.diagnostics.iter().map(|d| d.code.as_str()).collect()
    }

    #[test]
    fn a_string_cannot_be_looped_over() {
        let checked = check_in(DECLARATIONS, RepeatKind::ForEach, "var.name");
        assert_eq!(codes(&checked), vec!["for-each-not-a-collection"]);
        assert_eq!(checked.type_name.as_deref(), Some("string"));
        assert!(!checked.ok());
        assert_eq!(checked.fix, None);
    }

    #[test]
    fn a_list_of_strings_is_offered_a_toset() {
        let checked = check_in(DECLARATIONS, RepeatKind::ForEach, "var.clusters");
        assert_eq!(codes(&checked), vec!["for-each-needs-a-set"]);
        assert_eq!(
            checked.fix,
            Some(RepeatFix {
                label: "Wrap in toset()".to_string(),
                expression: "toset(var.clusters)".to_string(),
                kind: RepeatKind::ForEach,
            })
        );
    }

    #[test]
    fn the_shapes_for_each_accepts_pass() {
        for expression in [
            "var.regions",
            "var.tags",
            "toset(var.clusters)",
            "{ for b in var.buckets : b.name => b }",
            r#"toset(["a", "b"])"#,
            // Unknown is never a complaint.
            "some_unmodelled_function(var.clusters)",
            "var.undeclared",
        ] {
            let checked = check_in(DECLARATIONS, RepeatKind::ForEach, expression);
            assert_eq!(codes(&checked), Vec::<&str>::new(), "for {expression}");
        }
    }

    #[test]
    fn a_list_of_objects_is_offered_a_keyed_map() {
        let checked = check_in(DECLARATIONS, RepeatKind::ForEach, "var.buckets");
        assert_eq!(codes(&checked), vec!["for-each-needs-a-set"]);
        assert_eq!(
            checked.fix.as_ref().map(|fix| fix.expression.as_str()),
            Some("{ for item in var.buckets : item.name => item }")
        );
    }

    #[test]
    fn a_set_of_objects_cannot_be_keyed_by_its_elements() {
        let checked = check_in(DECLARATIONS, RepeatKind::ForEach, "toset(var.buckets)");
        assert_eq!(codes(&checked), vec!["for-each-keys-must-be-strings"]);
        assert!(checked.fix.is_some());
    }

    #[test]
    fn count_wants_a_number() {
        assert_eq!(
            codes(&check_in(DECLARATIONS, RepeatKind::Count, "var.replicas")),
            Vec::<&str>::new()
        );
        assert_eq!(
            codes(&check_in(DECLARATIONS, RepeatKind::Count, "2")),
            Vec::<&str>::new()
        );
        assert_eq!(
            codes(&check_in(
                DECLARATIONS,
                RepeatKind::Count,
                "length(var.clusters)"
            )),
            Vec::<&str>::new()
        );
    }

    #[test]
    fn a_flag_in_count_is_offered_a_conditional() {
        let checked = check_in(DECLARATIONS, RepeatKind::Count, "var.enabled");
        assert_eq!(codes(&checked), vec!["count-not-a-number"]);
        assert_eq!(
            checked.fix.as_ref().map(|fix| fix.expression.as_str()),
            Some("var.enabled ? 1 : 0")
        );
    }

    #[test]
    fn a_collection_in_count_is_pointed_at_for_each() {
        let checked = check_in(DECLARATIONS, RepeatKind::Count, "var.clusters");
        assert_eq!(codes(&checked), vec!["count-not-a-number"]);
        let fix = checked.fix.expect("a fix");
        assert_eq!(fix.kind, RepeatKind::ForEach);
        assert_eq!(fix.expression, "toset(var.clusters)");
    }

    #[test]
    fn a_string_in_count_is_only_a_warning() {
        let checked = check_in(DECLARATIONS, RepeatKind::Count, "var.name");
        assert_eq!(codes(&checked), vec!["count-from-a-string"]);
        assert!(checked.ok());
    }

    #[test]
    fn instance_keys_are_read_off_literals() {
        assert_eq!(
            static_keys(&expr(r#"toset(["eu", "us", "eu"])"#)),
            Some(vec!["eu".to_string(), "us".to_string()])
        );
        assert_eq!(
            static_keys(&expr(r#"{ eu = { }, us = { } }"#)),
            Some(vec!["eu".to_string(), "us".to_string()])
        );
        assert_eq!(static_keys(&expr("toset(var.clusters)")), None);
    }

    #[test]
    fn every_declared_shape_becomes_a_usable_suggestion() {
        let parsed = stack(DECLARATIONS);
        let offered = suggestions(&parsed, "bucket");
        let by_expression = |expression: &str| {
            offered
                .iter()
                .find(|suggestion| suggestion.expression == expression)
                .cloned()
        };

        let list = by_expression("toset(var.clusters)").expect("the list is offered");
        assert_eq!(list.kind, RepeatKind::ForEach);
        assert_eq!(list.label, "var.clusters");

        assert!(
            by_expression("var.regions").is_some(),
            "a set is offered as is"
        );
        assert!(
            by_expression("var.tags").is_some(),
            "a map is offered as is"
        );
        assert!(
            by_expression("{ for item in var.buckets : item.name => item }").is_some(),
            "a list of objects is offered keyed by name"
        );
        assert!(
            by_expression("var.replicas").is_some(),
            "a number is offered as a count"
        );
        assert!(
            by_expression("var.enabled ? 1 : 0").is_some(),
            "a flag is offered as a conditional count"
        );

        assert!(
            !offered.iter().any(|s| s.expression.contains("var.name")),
            "a string must not be offered"
        );
    }

    #[test]
    fn every_suggestion_passes_its_own_check() {
        let parsed = stack(DECLARATIONS);
        let env = parsed.type_env();
        for suggestion in suggestions(&parsed, "bucket") {
            let checked = check(suggestion.kind, &expr(&suggestion.expression), &env);
            assert!(
                checked.ok(),
                "{} was offered but rejected: {:?}",
                suggestion.expression,
                checked.diagnostics
            );
        }
    }

    #[test]
    fn a_repeated_module_can_be_looped_over() {
        let parsed = stack(&format!(
            r#"{DECLARATIONS}
module "network" {{
  source   = "infraweave::dev/network"
  version  = "1.0.0"
  for_each = toset(var.clusters)
}}
"#
        ));

        let offered = suggestions(&parsed, "bucket");
        let module = offered
            .iter()
            .find(|suggestion| suggestion.expression == "module.network")
            .expect("the repeated module is offered");
        assert_eq!(module.origin, Origin::Module);

        let checked = check(
            RepeatKind::ForEach,
            &expr("module.network"),
            &parsed.type_env(),
        );
        assert!(checked.ok());
    }

    #[test]
    fn a_module_never_offers_itself() {
        let parsed = stack(
            r#"
module "bucket" {
  source   = "infraweave::dev/s3bucket"
  version  = "1.0.0"
  for_each = toset(["a"])
}
"#,
        );
        assert!(!suggestions(&parsed, "bucket")
            .iter()
            .any(|suggestion| suggestion.expression == "module.bucket"));
    }

    #[test]
    fn a_local_is_offered_from_what_it_evaluates_to() {
        let parsed = stack(
            r#"
variable "clusters" { type = list(string) }

locals {
  cluster_set = toset(var.clusters)
}
"#,
        );
        let offered = suggestions(&parsed, "bucket");
        let local = offered
            .iter()
            .find(|suggestion| suggestion.expression == "local.cluster_set")
            .expect("the local is offered");
        assert_eq!(local.origin, Origin::Local);
        assert_eq!(local.type_name, "set(string)");
    }

    #[test]
    fn looping_brings_names_into_scope() {
        let parsed = stack(DECLARATIONS);
        let env = parsed.type_env();

        let over_names = check(RepeatKind::ForEach, &expr("var.regions"), &env);
        assert_eq!(
            over_names
                .bindings
                .iter()
                .map(|binding| binding.expression.as_str())
                .collect::<Vec<_>>(),
            vec!["each.key", "each.value"]
        );

        let over_objects = check(
            RepeatKind::ForEach,
            &expr("{ for b in var.buckets : b.name => b }"),
            &env,
        );
        assert_eq!(
            over_objects
                .bindings
                .iter()
                .map(|binding| binding.expression.as_str())
                .collect::<Vec<_>>(),
            vec![
                "each.key",
                "each.value",
                "each.value.name",
                "each.value.versioned"
            ]
        );

        let counted = check(RepeatKind::Count, &expr("3"), &env);
        assert_eq!(
            counted
                .bindings
                .iter()
                .map(|binding| binding.expression.as_str())
                .collect::<Vec<_>>(),
            vec!["count.index"]
        );
    }

    #[test]
    fn text_from_an_editor_is_checked_the_same_way() {
        let parsed = stack(DECLARATIONS);

        let good = check_source(&parsed, RepeatKind::ForEach, "toset(var.clusters)");
        assert!(good.ok());
        assert_eq!(good.type_name.as_deref(), Some("set(string)"));

        let bad = check_source(&parsed, RepeatKind::ForEach, "var.name");
        assert_eq!(codes(&bad), vec!["for-each-not-a-collection"]);

        let unfinished = check_source(&parsed, RepeatKind::ForEach, "toset(var.");
        assert_eq!(codes(&unfinished), vec!["repeat-expression-invalid"]);

        let empty = check_source(&parsed, RepeatKind::ForEach, "   ");
        assert_eq!(codes(&empty), vec!["repeat-expression-missing"]);
    }

    #[test]
    fn a_prefixed_attribute_is_recognised_as_a_key() {
        let parsed = stack(
            r#"
variable "clusters" {
  type = list(object({
    cluster_name    = string
    cluster_version = string
    vpc_id          = string
  }))
}
"#,
        );

        let offered = suggestions(&parsed, "eks");
        let keyed = offered
            .iter()
            .find(|suggestion| suggestion.kind == RepeatKind::ForEach)
            .expect("the list is offered");
        assert_eq!(
            keyed.expression,
            "{ for item in var.clusters : item.cluster_name => item }"
        );

        let checked = check(
            RepeatKind::ForEach,
            &expr("var.clusters"),
            &parsed.type_env(),
        );
        assert_eq!(
            checked.fix.as_ref().map(|fix| fix.expression.as_str()),
            Some("{ for item in var.clusters : item.cluster_name => item }")
        );
    }

    #[test]
    fn any_string_attribute_will_do_before_offering_nothing() {
        let parsed = stack(
            r#"
variable "clusters" {
  type = list(object({ region = string, size = number }))
}
"#,
        );
        assert_eq!(
            suggestions(&parsed, "eks")
                .iter()
                .find(|suggestion| suggestion.kind == RepeatKind::ForEach)
                .map(|suggestion| suggestion.expression.as_str()),
            Some("{ for item in var.clusters : item.region => item }")
        );
    }

    #[test]
    fn an_undeclared_type_is_offered_plainly_and_last() {
        let parsed = stack(
            r#"
variable "clusters" { }
variable "regions"  { type = set(string) }
"#,
        );
        let offered = suggestions(&parsed, "eks");

        let untyped = offered
            .iter()
            .find(|suggestion| suggestion.expression == "var.clusters")
            .expect("an untyped input is still a candidate");
        assert_eq!(untyped.type_name, "any");
        assert!(untyped.detail.contains("No declared type"));

        let position = |expression: &str| {
            offered
                .iter()
                .position(|suggestion| suggestion.expression == expression)
                .expect(expression)
        };
        assert!(position("var.regions") < position("var.clusters"));
    }

    #[test]
    fn a_collection_of_unknown_elements_is_still_a_collection() {
        let parsed = stack(r#"variable "clusters" { type = list(any) }"#);
        assert_eq!(
            suggestions(&parsed, "eks")
                .iter()
                .find(|suggestion| suggestion.kind == RepeatKind::ForEach)
                .map(|suggestion| suggestion.expression.as_str()),
            Some("toset(var.clusters)")
        );
    }
}
