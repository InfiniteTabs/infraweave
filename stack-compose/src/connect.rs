//! Which ports a value could be wired into, and the rewrite it needs to fit. Deliberately generous:
//! a fit that needs a rewrite is still a fit, and a value of unknown type is never refused.

use std::collections::{BTreeMap, BTreeSet};

use crate::{
    parse::ParsedStack,
    repeat::{self, RepeatKind},
    types::{self, Type, TypeEnv},
};

/// The port taking the whole value of a block with no named ports (a local, an output).
pub const WHOLE_VALUE: &str = "value";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fit {
    Direct,
    /// Usable once rewritten, e.g. a list wrapped in `toset(...)` for `for_each`.
    Wrapped,
    /// Not known either way (an unmodelled function, an untyped output). Always offered: dimming
    /// these would be guessing.
    Unknown,
    No,
}

impl Fit {
    pub fn as_str(self) -> &'static str {
        match self {
            Fit::Direct => "direct",
            Fit::Wrapped => "wrapped",
            Fit::Unknown => "unknown",
            Fit::No => "no",
        }
    }
}

/// One port a value could be dropped on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// The block, as the graph names it: `module.bucket`, `local.prefix`.
    pub id: String,
    /// The argument, `count`, `for_each`, or [`WHOLE_VALUE`].
    pub input: String,
    pub fit: Fit,
    pub type_name: Option<String>,
    /// The rewritten expression, when the value needs one to land here.
    pub expression: Option<String>,
}

/// What a published module accepts and produces, as far as its types are known.
#[derive(Debug, Clone, Default)]
pub struct ModuleInterface {
    pub inputs: BTreeMap<String, Type>,
    /// The arguments with no usable default; a subset of `inputs`.
    pub required: BTreeSet<String>,
    /// Every published output; [`Type::Any`] where its expression does not give the type away.
    pub outputs: BTreeMap<String, Type>,
}

impl ModuleInterface {
    /// `inputs` are `(name, type, required)`; `outputs` are `(name, returned expression)`. OpenTofu
    /// outputs declare no type, so each is inferred from its expression against the inputs.
    pub fn declared<I, O>(inputs: I, outputs: O) -> Self
    where
        I: IntoIterator<Item = (String, Type, bool)>,
        O: IntoIterator<Item = (String, String)>,
    {
        let mut declared = BTreeMap::new();
        let mut required = BTreeSet::new();
        for (name, ty, must_supply) in inputs {
            if must_supply {
                required.insert(name.clone());
            }
            declared.insert(name, ty);
        }

        let scope = TypeEnv {
            variables: declared.clone(),
            ..TypeEnv::default()
        };
        let outputs = outputs
            .into_iter()
            .map(|(name, value)| {
                let inferred = types::infer_source(&value, &scope);
                (name, inferred)
            })
            .collect();

        ModuleInterface {
            inputs: declared,
            required,
            outputs,
        }
    }
}

/// Every port `expression` could be wired into, in canvas order. A call missing from `modules`
/// (keyed by call label) is still offered, with every argument [`Fit::Unknown`].
pub fn targets(
    parsed: &ParsedStack,
    modules: &BTreeMap<String, ModuleInterface>,
    expression: &str,
) -> Vec<Target> {
    let env = enriched_env(parsed, modules);
    let value = types::infer_source(expression, &env);

    let mut targets = Vec::new();

    for call in &parsed.module_calls {
        let interface = modules.get(&call.name);
        let id = format!("module.{}", call.name);

        // A module cannot be wired into itself.
        if expression.starts_with(&format!("{id}.")) || expression == id {
            continue;
        }

        if let Some(interface) = interface {
            for (name, declared) in &interface.inputs {
                let (fit, type_name, rewritten) = fit_for_input(&value, declared, expression);
                targets.push(Target {
                    id: id.clone(),
                    input: name.clone(),
                    fit,
                    type_name,
                    expression: rewritten,
                });
            }
        }

        for kind in [RepeatKind::Count, RepeatKind::ForEach] {
            targets.push(repeat_target(&id, kind, expression, &value, &env));
        }
    }

    // A local or an output takes a value of any type.
    for local in &parsed.locals {
        targets.push(whole_value(format!("local.{}", local.name)));
    }
    for output in &parsed.outputs {
        targets.push(whole_value(format!("output.{}", output.name)));
    }

    targets
}

fn whole_value(id: String) -> Target {
    Target {
        id,
        input: WHOLE_VALUE.to_string(),
        fit: Fit::Direct,
        type_name: None,
        expression: None,
    }
}

/// The stack's scope plus the catalog's output types, without which every module output is `any`.
fn enriched_env(parsed: &ParsedStack, modules: &BTreeMap<String, ModuleInterface>) -> TypeEnv {
    let mut env = parsed.type_env();

    for call in &parsed.module_calls {
        let Some(interface) = modules.get(&call.name) else {
            continue;
        };
        if interface.outputs.is_empty() {
            continue;
        }
        let instance = Type::Object(interface.outputs.clone());
        // A repeated module is a collection of instances, read as `module.a["eu"].arn`.
        let whole = match call.meta.repeat_kind() {
            Some("for_each") => Type::Map(Box::new(instance)),
            Some("count") => Type::List(Box::new(instance)),
            _ => instance,
        };
        env.modules.insert(call.name.clone(), whole);
    }

    env
}

/// The rewrite that makes a single value fit a list or set. OpenTofu converts most types on its
/// own but never makes a collection out of a single value.
pub fn wrap_for(value: &Type, declared: &Type, expression: &str) -> Option<String> {
    let element = match declared {
        Type::List(element) | Type::Set(element) => element.as_ref(),
        _ => return None,
    };
    if !matches!(value, Type::String | Type::Number | Type::Bool) {
        return None;
    }
    if !value.convertible_to(element) {
        return None;
    }
    Some(match declared {
        Type::Set(_) => format!("toset([{expression}])"),
        _ => format!("[{expression}]"),
    })
}

fn fit_for_input(
    value: &Type,
    declared: &Type,
    expression: &str,
) -> (Fit, Option<String>, Option<String>) {
    let type_name = (!declared.is_unknown()).then(|| declared.to_string());
    if value.is_unknown() || declared.is_unknown() {
        return (Fit::Unknown, type_name, None);
    }
    if value.convertible_to(declared) {
        return (Fit::Direct, type_name, None);
    }
    if let Some(rewritten) = wrap_for(value, declared, expression) {
        return (Fit::Wrapped, type_name, Some(rewritten));
    }
    // Missing attributes may be `optional(...)` ones, which this model drops.
    if !value.missing_attributes(declared).is_empty() {
        return (Fit::Unknown, type_name, None);
    }
    (Fit::No, type_name, None)
}

fn repeat_target(
    id: &str,
    kind: RepeatKind,
    expression: &str,
    value: &Type,
    env: &TypeEnv,
) -> Target {
    let checked = repeat::check_expression(kind, expression, env);

    let (fit, rewritten) = if value.is_unknown() {
        (Fit::Unknown, None)
    } else if checked.ok() {
        (Fit::Direct, None)
    } else {
        match checked.fix.filter(|fix| fix.kind == kind) {
            Some(fix) => (Fit::Wrapped, Some(fix.expression)),
            None => (Fit::No, None),
        }
    };

    Target {
        id: id.to_string(),
        input: kind.as_str().to_string(),
        fit,
        type_name: checked.type_name,
        expression: rewritten,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{parse::parse_stack, ComposeConfig, SourceFile};
    use pretty_assertions::assert_eq;

    const STACK: &str = r#"
variable "name"     { type = string }
variable "clusters" { type = list(string) }
variable "tags"     { type = map(string) }

locals {
  prefix = "${var.name}-app"
}

module "bucket" {
  source  = "infraweave::dev/s3bucket"
  version = "0.1.3"
}

module "queue" {
  source  = "infraweave::dev/sqsqueue"
  version = "1.0.0"
}

output "arn" {
  value = module.bucket.bucket_arn
}
"#;

    fn stack() -> ParsedStack {
        parse_stack(
            &[SourceFile::new("main.tf", STACK)],
            &ComposeConfig::default(),
        )
        .expect("parses")
    }

    fn interfaces() -> BTreeMap<String, ModuleInterface> {
        BTreeMap::from([
            (
                "bucket".to_string(),
                ModuleInterface {
                    inputs: BTreeMap::from([
                        ("bucket_name".to_string(), Type::String),
                        ("tags".to_string(), Type::Map(Box::new(Type::String))),
                        ("allowed".to_string(), Type::List(Box::new(Type::String))),
                    ]),
                    required: BTreeSet::from(["bucket_name".to_string()]),
                    outputs: BTreeMap::from([("bucket_arn".to_string(), Type::String)]),
                },
            ),
            (
                "queue".to_string(),
                ModuleInterface {
                    inputs: BTreeMap::from([
                        ("queue_name".to_string(), Type::String),
                        (
                            "subscribers".to_string(),
                            Type::List(Box::new(Type::String)),
                        ),
                    ]),
                    required: BTreeSet::from(["queue_name".to_string()]),
                    outputs: BTreeMap::new(),
                },
            ),
        ])
    }

    fn fit_of(expression: &str, id: &str, input: &str) -> Fit {
        targets(&stack(), &interfaces(), expression)
            .into_iter()
            .find(|target| target.id == id && target.input == input)
            .unwrap_or_else(|| panic!("no target {id}:{input}"))
            .fit
    }

    fn target_of(expression: &str, id: &str, input: &str) -> Target {
        targets(&stack(), &interfaces(), expression)
            .into_iter()
            .find(|target| target.id == id && target.input == input)
            .unwrap_or_else(|| panic!("no target {id}:{input}"))
    }

    #[test]
    fn a_string_fits_a_string_input() {
        assert_eq!(
            fit_of("var.name", "module.bucket", "bucket_name"),
            Fit::Direct
        );
        assert_eq!(fit_of("var.name", "module.bucket", "tags"), Fit::No);
    }

    #[test]
    fn a_string_becomes_a_one_element_list_for_an_input_that_takes_a_list() {
        let target = target_of("var.name", "module.bucket", "allowed");
        assert_eq!(target.fit, Fit::Wrapped);
        assert_eq!(target.expression.as_deref(), Some("[var.name]"));
    }

    #[test]
    fn a_list_fits_a_list_input() {
        assert_eq!(
            fit_of("var.clusters", "module.bucket", "allowed"),
            Fit::Direct
        );
        assert_eq!(
            fit_of("var.clusters", "module.bucket", "bucket_name"),
            Fit::No
        );
    }

    #[test]
    fn a_map_fits_a_map_input() {
        assert_eq!(fit_of("var.tags", "module.bucket", "tags"), Fit::Direct);
    }

    #[test]
    fn a_local_is_typed_by_what_it_holds() {
        // `local.prefix` interpolates, so it is a string.
        assert_eq!(
            fit_of("local.prefix", "module.bucket", "bucket_name"),
            Fit::Direct
        );
        assert_eq!(fit_of("local.prefix", "module.bucket", "tags"), Fit::No);
    }

    #[test]
    fn a_published_output_carries_its_type_across() {
        assert_eq!(
            fit_of("module.bucket.bucket_arn", "module.queue", "queue_name"),
            Fit::Direct
        );
        let target = target_of("module.bucket.bucket_arn", "module.queue", "subscribers");
        assert_eq!(target.fit, Fit::Wrapped);
        assert_eq!(
            target.expression.as_deref(),
            Some("[module.bucket.bucket_arn]")
        );
    }

    #[test]
    fn an_output_the_catalog_says_nothing_about_fits_anywhere() {
        // `queue` publishes no output types.
        for input in ["bucket_name", "tags", "allowed"] {
            assert_eq!(
                fit_of("module.queue.queue_url", "module.bucket", input),
                Fit::Unknown,
                "{input}"
            );
        }
    }

    #[test]
    fn a_module_is_never_offered_its_own_ports() {
        let offered = targets(&stack(), &interfaces(), "module.bucket.bucket_arn");
        assert!(
            !offered.iter().any(|target| target.id == "module.bucket"),
            "a module cannot be wired into itself"
        );
        assert!(offered.iter().any(|target| target.id == "module.queue"));
    }

    #[test]
    fn a_list_is_offered_to_for_each_with_the_wrap_it_needs() {
        let target = targets(&stack(), &interfaces(), "var.clusters")
            .into_iter()
            .find(|t| t.id == "module.bucket" && t.input == "for_each")
            .expect("the for_each port");
        assert_eq!(target.fit, Fit::Wrapped);
        assert_eq!(target.expression.as_deref(), Some("toset(var.clusters)"));
    }

    #[test]
    fn a_set_needs_no_wrapping_and_a_string_is_refused() {
        let for_each = |expression: &str| fit_of(expression, "module.bucket", "for_each");
        assert_eq!(for_each("toset(var.clusters)"), Fit::Direct);
        assert_eq!(for_each("var.tags"), Fit::Direct);
        assert_eq!(for_each("var.name"), Fit::No);
    }

    #[test]
    fn count_takes_a_number_or_something_that_becomes_one() {
        let count = |expression: &str| fit_of(expression, "module.bucket", "count");
        assert_eq!(count("length(var.clusters)"), Fit::Direct);
        assert_eq!(count("var.clusters"), Fit::No);
        assert_eq!(count("var.name"), Fit::Direct, "a string may hold a number");
    }

    #[test]
    fn an_unknown_value_is_never_refused() {
        for target in targets(&stack(), &interfaces(), "some_unmodelled_function(1)") {
            assert!(
                target.fit != Fit::No,
                "{}:{} was refused",
                target.id,
                target.input
            );
        }
    }

    #[test]
    fn a_value_of_any_shape_fits_a_local_or_an_output() {
        for expression in ["var.name", "var.clusters", "module.bucket.bucket_arn"] {
            assert_eq!(fit_of(expression, "local.prefix", WHOLE_VALUE), Fit::Direct);
            assert_eq!(fit_of(expression, "output.arn", WHOLE_VALUE), Fit::Direct);
        }
    }

    #[test]
    fn an_argument_of_a_module_the_catalog_has_not_loaded_is_still_offered() {
        let empty = BTreeMap::new();
        let offered = targets(&stack(), &empty, "var.name");
        // No inputs are known, but the repeat and value ports are.
        assert!(offered
            .iter()
            .any(|t| t.id == "module.bucket" && t.input == "for_each"));
        assert!(offered
            .iter()
            .all(|t| t.fit != Fit::No || t.input == "for_each"));
    }
}
