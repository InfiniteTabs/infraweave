//! Reviews a draft as its deployer would: unwired arguments, name inputs that could be one, and
//! outputs worth handing back. Every finding is a proposal, never a diagnostic.

use std::collections::{BTreeMap, BTreeSet};

use crate::{
    connect::{self, Fit, ModuleInterface},
    parse::ParsedStack,
    refs,
    types::Type,
};

const MAX_CANDIDATES: usize = 3;

const MAX_WIRES: usize = 6;

const MAX_EXPOSURES: usize = 4;

/// Name-like inputs needed before one shared input is proposed.
const MIN_CONSOLIDATED: usize = 2;

/// Arguments the platform wires in at publish time, so nobody fills them.
const PLATFORM_PREFIX: &str = "INFRAWEAVE_";

/// What the draft still needs to be a module someone can deploy and use.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Review {
    pub wires: Vec<Wire>,
    pub unread: Vec<Port>,
    pub naming: Option<Naming>,
    pub exposures: Vec<Exposure>,
}

impl Review {
    pub fn is_empty(&self) -> bool {
        self.wires.is_empty()
            && self.unread.is_empty()
            && self.naming.is_none()
            && self.exposures.is_empty()
    }
}

/// An argument with no value, and what could become its value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wire {
    /// The call's graph id, e.g. `module.record`.
    pub id: String,
    pub input: String,
    pub type_name: Option<String>,
    pub required: bool,
    /// Best first.
    pub candidates: Vec<Candidate>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub from: String,
    pub output: String,
    /// What to assign, wrapped where the types need it.
    pub expression: String,
    pub fit: Fit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Port {
    pub id: String,
    pub output: String,
    pub type_name: Option<String>,
    pub expression: String,
}

/// Several name-like inputs, and the single input that would replace them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Naming {
    /// The input to declare, or to keep if it is already there.
    pub variable: String,
    pub local: String,
    pub value: String,
    pub replaces: Vec<Replacement>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Replacement {
    pub variable: String,
    /// What to assign instead, e.g. `"${local.prefix}-bucket"`.
    pub expression: String,
    pub uses: Vec<Use>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Use {
    pub id: String,
    pub input: String,
}

/// An output worth handing back to whoever deploys the module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exposure {
    /// Free of any name already declared.
    pub name: String,
    pub expression: String,
    pub type_name: Option<String>,
}

/// `modules` is keyed by call label; a call missing from it is skipped, so nothing is reviewed
/// before the catalog has loaded.
pub fn review(parsed: &ParsedStack, modules: &BTreeMap<String, ModuleInterface>) -> Review {
    let read = read_outputs(parsed);
    let unread = unread_ports(parsed, modules, &read);

    Review {
        wires: wires(parsed, modules, &unread),
        naming: naming(parsed),
        exposures: exposures(parsed, &unread),
        unread,
    }
}

/// Reads the whole body so outputs consumed by a local or an `output` block count as read.
fn read_outputs(parsed: &ParsedStack) -> BTreeSet<(String, Option<String>)> {
    refs::module_uses_in_body(&parsed.body)
        .into_iter()
        .map(|used| (used.name, used.attr))
        .collect()
}

fn unread_ports(
    parsed: &ParsedStack,
    modules: &BTreeMap<String, ModuleInterface>,
    read: &BTreeSet<(String, Option<String>)>,
) -> Vec<Port> {
    let mut ports = Vec::new();
    for call in &parsed.module_calls {
        let Some(interface) = modules.get(&call.name) else {
            continue;
        };
        // A reference to the module object itself reads all of it.
        if read.contains(&(call.name.clone(), None)) {
            continue;
        }
        for (output, ty) in &interface.outputs {
            if read.contains(&(call.name.clone(), Some(output.clone()))) {
                continue;
            }
            ports.push(Port {
                id: format!("module.{}", call.name),
                output: output.clone(),
                type_name: (!ty.is_unknown()).then(|| ty.to_string()),
                expression: output_expression(call, output),
            });
        }
    }
    ports
}

/// A repeated module has outputs only per instance, so it is read through a splat or a map.
fn output_expression(call: &crate::parse::ModuleCall, output: &str) -> String {
    let name = &call.name;
    match call.meta.repeat_kind() {
        Some("for_each") => {
            format!("{{ for key, instance in module.{name} : key => instance.{output} }}")
        }
        Some("count") => format!("module.{name}[*].{output}"),
        _ => format!("module.{name}.{output}"),
    }
}

/// Only arguments with a candidate: a required one without is already a validation error.
fn wires(
    parsed: &ParsedStack,
    modules: &BTreeMap<String, ModuleInterface>,
    unread: &[Port],
) -> Vec<Wire> {
    let mut wires = Vec::new();

    for call in &parsed.module_calls {
        let Some(interface) = modules.get(&call.name) else {
            continue;
        };
        let assigned: BTreeSet<&str> = call.inputs.iter().map(|i| i.name.as_str()).collect();

        for (input, declared) in &interface.inputs {
            if assigned.contains(input.as_str()) || is_platform(input) {
                continue;
            }
            let candidates = candidates_for(&call.name, input, declared, unread);
            if candidates.is_empty() {
                continue;
            }
            wires.push(Wire {
                id: format!("module.{}", call.name),
                input: input.clone(),
                type_name: (!declared.is_unknown()).then(|| declared.to_string()),
                required: interface.required.contains(input),
                candidates,
            });
        }
    }

    // Required first.
    wires.sort_by_key(|wire| !wire.required);
    wires.truncate(MAX_WIRES);
    wires
}

fn candidates_for(call: &str, input: &str, declared: &Type, unread: &[Port]) -> Vec<Candidate> {
    let mut scored: Vec<(u8, Candidate)> = Vec::new();

    for port in unread {
        if port.id == format!("module.{call}") {
            continue;
        }
        let value = port
            .type_name
            .as_deref()
            .map(Type::parse)
            .unwrap_or(Type::Any);

        let (fit, expression) = if value.is_unknown() || declared.is_unknown() {
            (Fit::Unknown, port.expression.clone())
        } else if value.convertible_to(declared) {
            (Fit::Direct, port.expression.clone())
        } else if let Some(wrapped) = connect::wrap_for(&value, declared, &port.expression) {
            (Fit::Wrapped, wrapped)
        } else {
            continue;
        };

        let affinity = affinity(input, &port.output);
        // Untyped values need a name match, or every string output fits every string argument.
        if affinity == 0 && fit == Fit::Unknown {
            continue;
        }

        let rank = affinity * 4
            + match fit {
                Fit::Direct => 3,
                Fit::Wrapped => 2,
                Fit::Unknown => 1,
                Fit::No => 0,
            };
        scored.push((
            rank,
            Candidate {
                from: port.id.clone(),
                output: port.output.clone(),
                expression,
                fit,
            },
        ));
    }

    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.from.cmp(&b.1.from))
            .then_with(|| a.1.output.cmp(&b.1.output))
    });
    scored.truncate(MAX_CANDIDATES);
    scored.into_iter().map(|(_, candidate)| candidate).collect()
}

/// How strongly two names suggest the same value. Published module outputs are mostly resource
/// attributes, which OpenTofu leaves untyped, so names are often the only evidence.
fn affinity(input: &str, output: &str) -> u8 {
    if input == output {
        return 3;
    }
    if input.contains(output) || output.contains(input) {
        return 2;
    }
    let shared = tokens(input).intersection(&tokens(output)).next().is_some();
    u8::from(shared)
}

/// Drops generic words such as `name` and `id`, which would pair a bucket's name with a cluster's.
fn tokens(name: &str) -> BTreeSet<&str> {
    const GENERIC: [&str; 6] = ["name", "id", "arn", "value", "the", "this"];
    name.split('_')
        .filter(|token| token.len() >= 3 && !GENERIC.contains(token))
        .collect()
}

fn is_platform(name: &str) -> bool {
    name.to_uppercase().starts_with(PLATFORM_PREFIX)
}

/// `None` unless the whole rewrite is safe: every input it removes is a required string read
/// only by module arguments.
pub fn naming(parsed: &ParsedStack) -> Option<Naming> {
    let uses = variable_uses(parsed);

    let mut group: Vec<(&str, &str)> = Vec::new(); // (variable, stem)
    let mut shared: Option<&str> = None;
    for variable in &parsed.variables {
        let is_string = variable
            .variable_type
            .as_deref()
            .map(|declared| declared.trim() == "string")
            .unwrap_or(true);
        if variable.default.is_some() || !is_string {
            continue;
        }
        if variable.name == "name" {
            shared = Some(&variable.name);
            continue;
        }
        let Some(stem) = variable.name.strip_suffix("_name") else {
            continue;
        };
        if stem.is_empty() {
            continue;
        }
        // `uses` leaves out variables read anywhere but a module argument.
        if !uses.contains_key(variable.name.as_str()) {
            continue;
        }
        group.push((&variable.name, stem));
    }

    if group.len() < MIN_CONSOLIDATED {
        return None;
    }

    // Both names must be free, or the proposal would overwrite something.
    let variable = shared.unwrap_or("name");
    if shared.is_none() && parsed.variables.iter().any(|v| v.name == variable) {
        return None;
    }
    let local = ["prefix", "name_prefix"]
        .into_iter()
        .find(|candidate| !parsed.locals.iter().any(|local| &local.name == candidate))?;

    let replaces = group
        .into_iter()
        .map(|(name, stem)| Replacement {
            variable: name.to_string(),
            expression: format!("\"${{local.{local}}}-{stem}\""),
            uses: uses.get(name).cloned().unwrap_or_default(),
        })
        .collect();

    Some(Naming {
        variable: variable.to_string(),
        local: local.to_string(),
        value: format!("var.{variable}"),
        replaces,
    })
}

/// Module arguments reading each variable; a variable also read elsewhere is left out.
fn variable_uses(parsed: &ParsedStack) -> BTreeMap<&str, Vec<Use>> {
    let mut uses: BTreeMap<&str, Vec<Use>> = BTreeMap::new();

    for call in &parsed.module_calls {
        for input in &call.inputs {
            for reference in &input.references {
                if let refs::Reference::Var { name } = reference {
                    // Keyed by the declaration so the borrow outlives the loop.
                    let Some(declared) = parsed.variables.iter().find(|v| &v.name == name) else {
                        continue;
                    };
                    uses.entry(declared.name.as_str()).or_default().push(Use {
                        id: format!("module.{}", call.name),
                        input: input.name.clone(),
                    });
                }
            }
        }
    }

    let inside: BTreeSet<(&str, &str)> = parsed
        .module_calls
        .iter()
        .flat_map(|call| {
            call.inputs
                .iter()
                .map(move |input| (call.name.as_str(), input.name.as_str()))
        })
        .collect();
    let _ = inside;

    for reference in elsewhere(parsed) {
        if let refs::Reference::Var { name } = reference {
            uses.remove(name.as_str());
        }
    }

    uses
}

/// Every reference in the draft that is not a module argument.
fn elsewhere(parsed: &ParsedStack) -> Vec<refs::Reference> {
    let mut found = Vec::new();
    for local in &parsed.locals {
        found.extend(refs::collect(&local.expr));
    }
    for output in &parsed.outputs {
        if let Some(value) = output.value_expr() {
            found.extend(refs::collect(value));
        }
    }
    for block in &parsed.other {
        found.extend(refs::collect_in_body(block.block.body()));
    }
    // Rewriting a name a repeat expression reads would change what the module loops over.
    for call in &parsed.module_calls {
        if let Some(expr) = &call.meta.repeat_expr {
            found.extend(refs::collect(expr));
        }
    }
    found
}

fn exposures(parsed: &ParsedStack, unread: &[Port]) -> Vec<Exposure> {
    let taken: BTreeSet<&str> = parsed
        .outputs
        .iter()
        .map(|output| output.name.as_str())
        .collect();

    let mut scored: Vec<(u8, Exposure)> = Vec::new();
    for port in unread {
        let score = usefulness(&port.output);
        if score == 0 {
            continue;
        }
        let call = port.id.strip_prefix("module.").unwrap_or(&port.id);
        let name = if taken.contains(port.output.as_str())
            || scored.iter().any(|(_, done)| done.name == port.output)
        {
            format!("{call}_{}", port.output)
        } else {
            port.output.clone()
        };
        if taken.contains(name.as_str()) {
            continue;
        }
        scored.push((
            score,
            Exposure {
                name,
                expression: port.expression.clone(),
                type_name: port.type_name.clone(),
            },
        ));
    }

    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.cmp(&b.1.name)));
    scored.truncate(MAX_EXPOSURES);
    scored.into_iter().map(|(_, exposure)| exposure).collect()
}

/// How much the deployer is likely to want a value back.
fn usefulness(output: &str) -> u8 {
    const ADDRESS: [&str; 8] = [
        "url", "endpoint", "fqdn", "domain", "address", "host", "dns", "uri",
    ];
    let lower = output.to_lowercase();
    if ADDRESS.iter().any(|word| lower.contains(word)) {
        return 3;
    }
    if lower.contains("arn") {
        return 2;
    }
    if lower.ends_with("id") || lower.ends_with("name") {
        return 1;
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{parse::parse_stack, ComposeConfig, SourceFile};
    use pretty_assertions::assert_eq;

    fn parse(source: &str) -> ParsedStack {
        parse_stack(
            &[SourceFile {
                name: "main.tf".to_string(),
                contents: source.to_string(),
            }],
            &ComposeConfig::default(),
        )
        .expect("parses")
    }

    fn interface(inputs: &[(&str, &str, bool)], outputs: &[(&str, &str)]) -> ModuleInterface {
        ModuleInterface::declared(
            inputs
                .iter()
                .map(|(name, ty, required)| (name.to_string(), Type::parse(ty), *required)),
            outputs
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string())),
        )
    }

    /// Most published modules look like this: their outputs are untyped resource attributes.
    fn untyped(inputs: &[(&str, &str, bool)], outputs: &[&str]) -> ModuleInterface {
        let mut built = interface(inputs, &[]);
        for output in outputs {
            built.outputs.insert(output.to_string(), Type::Any);
        }
        built
    }

    #[test]
    fn an_untouched_output_is_worth_handing_back() {
        let parsed = parse(
            r#"
            module "bucket" {
              source  = "registry.example.com/module/s3bucket/aws"
              version = "1.0.0"
            }
            "#,
        );
        let modules = BTreeMap::from([(
            "bucket".to_string(),
            untyped(&[], &["website_endpoint", "bucket_arn", "tags"]),
        )]);

        let review = review(&parsed, &modules);

        // Address first, identifier second, `tags` not at all.
        assert_eq!(
            review
                .exposures
                .iter()
                .map(|e| (e.name.as_str(), e.expression.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("website_endpoint", "module.bucket.website_endpoint"),
                ("bucket_arn", "module.bucket.bucket_arn"),
            ]
        );
    }

    #[test]
    fn an_output_already_handed_back_is_not_proposed_again() {
        let parsed = parse(
            r#"
            module "bucket" {
              source  = "registry.example.com/module/s3bucket/aws"
              version = "1.0.0"
            }

            output "website_endpoint" {
              value = module.bucket.website_endpoint
            }
            "#,
        );
        let modules = BTreeMap::from([(
            "bucket".to_string(),
            untyped(&[], &["website_endpoint", "bucket_arn"]),
        )]);

        let review = review(&parsed, &modules);

        assert!(!review.unread.iter().any(|p| p.output == "website_endpoint"));
        assert_eq!(
            review.exposures.iter().map(|e| &e.name).collect::<Vec<_>>(),
            vec!["bucket_arn"]
        );
    }

    #[test]
    fn a_name_shared_by_two_ports_is_worth_wiring() {
        let parsed = parse(
            r#"
            module "zone" {
              source  = "registry.example.com/module/route53zone/aws"
              version = "1.0.0"
            }

            module "record" {
              source  = "registry.example.com/module/route53record/aws"
              version = "1.0.0"
            }
            "#,
        );
        let modules = BTreeMap::from([
            ("zone".to_string(), untyped(&[], &["zone_id"])),
            (
                "record".to_string(),
                untyped(
                    &[("zone_id", "string", true), ("ttl", "number", false)],
                    &[],
                ),
            ),
        ]);

        let review = review(&parsed, &modules);

        let wire = review
            .wires
            .iter()
            .find(|wire| wire.input == "zone_id")
            .expect("the shared name is proposed");
        assert_eq!(wire.id, "module.record");
        assert!(wire.required);
        assert_eq!(wire.candidates[0].expression, "module.zone.zone_id");

        // `ttl` shares no name with any output and has no typed fit.
        assert!(!review.wires.iter().any(|wire| wire.input == "ttl"));
    }

    #[test]
    fn a_single_value_is_wrapped_for_an_argument_that_takes_a_list() {
        let parsed = parse(
            r#"
            module "bucket" {
              source  = "registry.example.com/module/s3bucket/aws"
              version = "1.0.0"
            }

            module "record" {
              source  = "registry.example.com/module/route53record/aws"
              version = "1.0.0"
            }
            "#,
        );
        let mut bucket = interface(&[], &[]);
        bucket
            .outputs
            .insert("website_endpoint".to_string(), Type::String);
        let modules = BTreeMap::from([
            ("bucket".to_string(), bucket),
            (
                "record".to_string(),
                interface(&[("records", "list(string)", false)], &[]),
            ),
        ]);

        let review = review(&parsed, &modules);

        let wire = review
            .wires
            .iter()
            .find(|wire| wire.input == "records")
            .expect("a typed fit is proposed even with nothing in the name");
        assert_eq!(wire.candidates[0].fit, Fit::Wrapped);
        assert_eq!(
            wire.candidates[0].expression,
            "[module.bucket.website_endpoint]"
        );
    }

    #[test]
    fn an_argument_already_assigned_is_not_a_wire() {
        let parsed = parse(
            r#"
            module "zone" {
              source  = "registry.example.com/module/route53zone/aws"
              version = "1.0.0"
            }

            module "record" {
              source  = "registry.example.com/module/route53record/aws"
              version = "1.0.0"
              zone_id = module.zone.zone_id
            }
            "#,
        );
        let modules = BTreeMap::from([
            ("zone".to_string(), untyped(&[], &["zone_id"])),
            (
                "record".to_string(),
                untyped(&[("zone_id", "string", true)], &[]),
            ),
        ]);

        let review = review(&parsed, &modules);

        assert_eq!(review.wires, vec![]);
        assert_eq!(review.unread, vec![]);
    }

    #[test]
    fn three_names_become_one_input_and_a_prefix() {
        let parsed = parse(
            r#"
            variable "cluster_name" { type = string }
            variable "vpc_name"     { type = string }
            variable "bucket_name"  { type = string }

            module "cluster" {
              source       = "registry.example.com/module/eks/aws"
              version      = "1.0.0"
              cluster_name = var.cluster_name
              vpc_name     = var.vpc_name
            }

            module "bucket" {
              source      = "registry.example.com/module/s3bucket/aws"
              version     = "1.0.0"
              bucket_name = var.bucket_name
            }
            "#,
        );

        let naming = review(&parsed, &BTreeMap::new())
            .naming
            .expect("three names are one question");

        assert_eq!(naming.variable, "name");
        assert_eq!(naming.local, "prefix");
        assert_eq!(naming.value, "var.name");
        assert_eq!(
            naming
                .replaces
                .iter()
                .map(|r| (r.variable.as_str(), r.expression.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("cluster_name", "\"${local.prefix}-cluster\""),
                ("vpc_name", "\"${local.prefix}-vpc\""),
                ("bucket_name", "\"${local.prefix}-bucket\""),
            ]
        );
        assert_eq!(
            naming.replaces[0].uses,
            vec![Use {
                id: "module.cluster".to_string(),
                input: "cluster_name".to_string()
            }]
        );
    }

    #[test]
    fn an_existing_name_input_becomes_the_shared_one() {
        let parsed = parse(
            r#"
            variable "name"        { type = string }
            variable "vpc_name"    { type = string }
            variable "bucket_name" { type = string }

            module "vpc" {
              source   = "registry.example.com/module/vpc/aws"
              version  = "1.0.0"
              vpc_name = var.vpc_name
            }

            module "bucket" {
              source      = "registry.example.com/module/s3bucket/aws"
              version     = "1.0.0"
              bucket_name = var.bucket_name
            }

            output "name" { value = var.name }
            "#,
        );

        let naming = review(&parsed, &BTreeMap::new()).naming.expect("proposed");

        assert_eq!(naming.variable, "name");
        assert_eq!(
            naming
                .replaces
                .iter()
                .map(|r| &r.variable)
                .collect::<Vec<_>>(),
            vec!["vpc_name", "bucket_name"]
        );
    }

    #[test]
    fn a_name_read_outside_a_module_argument_is_left_alone() {
        let parsed = parse(
            r#"
            variable "cluster_name" { type = string }
            variable "bucket_name"  { type = string }

            locals {
              label = "${var.bucket_name}-assets"
            }

            module "cluster" {
              source       = "registry.example.com/module/eks/aws"
              version      = "1.0.0"
              cluster_name = var.cluster_name
            }

            module "bucket" {
              source      = "registry.example.com/module/s3bucket/aws"
              version     = "1.0.0"
              bucket_name = var.bucket_name
            }
            "#,
        );

        assert_eq!(review(&parsed, &BTreeMap::new()).naming, None);
    }

    #[test]
    fn one_name_is_not_worth_consolidating() {
        let parsed = parse(
            r#"
            variable "bucket_name" { type = string }

            module "bucket" {
              source      = "registry.example.com/module/s3bucket/aws"
              version     = "1.0.0"
              bucket_name = var.bucket_name
            }
            "#,
        );

        assert_eq!(review(&parsed, &BTreeMap::new()).naming, None);
    }

    #[test]
    fn a_name_with_a_default_is_not_a_question_anyone_has_to_answer() {
        let parsed = parse(
            r#"
            variable "cluster_name" { type = string }
            variable "bucket_name"  {
              type    = string
              default = "assets"
            }

            module "cluster" {
              source       = "registry.example.com/module/eks/aws"
              version      = "1.0.0"
              cluster_name = var.cluster_name
            }

            module "bucket" {
              source      = "registry.example.com/module/s3bucket/aws"
              version     = "1.0.0"
              bucket_name = var.bucket_name
            }
            "#,
        );

        assert_eq!(review(&parsed, &BTreeMap::new()).naming, None);
    }

    #[test]
    fn a_repeated_module_is_read_through_its_instances() {
        let parsed = parse(
            r#"
            variable "buckets" { type = set(string) }

            module "bucket" {
              source      = "registry.example.com/module/s3bucket/aws"
              version     = "1.0.0"
              for_each    = var.buckets
              bucket_name = each.value
            }
            "#,
        );
        let modules = BTreeMap::from([("bucket".to_string(), untyped(&[], &["website_endpoint"]))]);

        let review = review(&parsed, &modules);

        assert_eq!(
            review.exposures[0].expression,
            "{ for key, instance in module.bucket : key => instance.website_endpoint }"
        );
    }

    #[test]
    fn a_finished_module_has_nothing_to_suggest() {
        let parsed = parse(
            r#"
            variable "name" { type = string }

            module "bucket" {
              source      = "registry.example.com/module/s3bucket/aws"
              version     = "1.0.0"
              bucket_name = var.name
            }

            output "website_endpoint" {
              value = module.bucket.website_endpoint
            }
            "#,
        );
        let modules = BTreeMap::from([(
            "bucket".to_string(),
            untyped(&[("bucket_name", "string", true)], &["website_endpoint"]),
        )]);

        let review = review(&parsed, &modules);

        assert!(review.is_empty(), "{review:?}");
    }

    #[test]
    fn a_platform_argument_is_never_proposed() {
        let parsed = parse(
            r#"
            module "bucket" {
              source  = "registry.example.com/module/s3bucket/aws"
              version = "1.0.0"
            }

            module "other" {
              source  = "registry.example.com/module/other/aws"
              version = "1.0.0"
            }
            "#,
        );
        let modules = BTreeMap::from([
            (
                "bucket".to_string(),
                untyped(&[], &["INFRAWEAVE_REFERENCE"]),
            ),
            (
                "other".to_string(),
                untyped(&[("INFRAWEAVE_REFERENCE", "string", true)], &[]),
            ),
        ]);

        let review = review(&parsed, &modules);

        assert_eq!(review.wires, vec![]);
    }

    #[test]
    fn nothing_is_reviewed_before_the_catalog_arrives() {
        let parsed = parse(
            r#"
            module "bucket" {
              source  = "registry.example.com/module/s3bucket/aws"
              version = "1.0.0"
            }
            "#,
        );

        let review = review(&parsed, &BTreeMap::new());

        assert!(review.is_empty());
    }
}
