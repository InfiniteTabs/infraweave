//! Walks HCL expressions and collects what they refer to. One visitor handles templates and the
//! scopes `for` constructs open; [`collect`], [`namespaces`] and [`module_uses`] read from it.

use std::collections::BTreeSet;

use hcl::{
    expr::{Expression, Operation, TemplateExpr, Traversal, TraversalOperator},
    template::{Directive, Element, Template},
};
use serde::{Deserialize, Serialize};

/// A reference from one block to another.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Reference {
    /// `module.<name>` or `module.<name>.<attr>`.
    Module {
        name: String,
        /// `None` when the whole module object is referenced rather than one output.
        attr: Option<String>,
    },
    Var {
        name: String,
    },
    Local {
        name: String,
    },
    /// `data.<type>.<name>`.
    Data {
        data_type: String,
        name: String,
    },
    /// A managed resource, `<type>.<name>`.
    Resource {
        resource_type: String,
        name: String,
    },
}

/// One use of a module, keeping what [`Reference`] drops: with `for_each`, only an instance
/// (`module.a["eu"].id`) has attributes, so `module.a.id` is invalid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleUse {
    pub name: String,
    pub attr: Option<String>,
    /// Whether an instance was named, by index (`["eu"]`, `[0]`) or splat (`[*]`).
    pub keyed: bool,
}

/// Collects every reference in `expr`, in first-seen order, without duplicates.
pub fn collect(expr: &Expression) -> Vec<Reference> {
    let mut found = Vec::new();
    visit(expr, &mut Vec::new(), &mut |traversal, bound| {
        if let Some(reference) = as_reference(traversal, bound) {
            push(&mut found, reference);
        }
    });
    found
}

/// The OpenTofu-owned namespaces (`each`, `count`, ...) `expr` reads, which [`Reference`] omits.
pub fn namespaces(expr: &Expression) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    visit(expr, &mut Vec::new(), &mut |traversal, bound| {
        let Expression::Variable(root) = &traversal.expr else {
            return;
        };
        if bound.iter().any(|name| name == root.as_str()) {
            return;
        }
        if OWN_NAMESPACES.contains(&root.as_str()) {
            found.insert(root.as_str().to_string());
        }
    });
    found
}

/// Every use of a module in `expr`, keeping duplicates apart when they differ.
pub fn module_uses(expr: &Expression) -> Vec<ModuleUse> {
    let mut found: Vec<ModuleUse> = Vec::new();
    visit(expr, &mut Vec::new(), &mut |traversal, bound| {
        if let Some(used) = as_module_use(traversal, bound) {
            if !found.contains(&used) {
                found.push(used);
            }
        }
    });
    found
}

/// Every use of a module in a block body, nested blocks included.
pub fn module_uses_in_body(body: &hcl::Body) -> Vec<ModuleUse> {
    let mut found: Vec<ModuleUse> = Vec::new();
    visit_body(body, &mut Vec::new(), &mut |traversal, bound| {
        if let Some(used) = as_module_use(traversal, bound) {
            if !found.contains(&used) {
                found.push(used);
            }
        }
    });
    found
}

/// Collects every reference in a block body, nested blocks (`rule { ... }`) included.
pub fn collect_in_body(body: &hcl::Body) -> Vec<Reference> {
    let mut found = Vec::new();
    visit_body(body, &mut Vec::new(), &mut |traversal, bound| {
        if let Some(reference) = as_reference(traversal, bound) {
            push(&mut found, reference);
        }
    });
    found
}

/// [`collect_in_body`] without the named top-level attributes, e.g. `depends_on`, which is
/// ordering rather than a value flowing in.
pub fn collect_in_body_except(body: &hcl::Body, skip: &[&str]) -> Vec<Reference> {
    let mut found = Vec::new();
    {
        let mut bound = Vec::new();
        let mut visitor = |traversal: &Traversal, bound: &[String]| {
            if let Some(reference) = as_reference(traversal, bound) {
                push(&mut found, reference);
            }
        };
        for attribute in body.attributes() {
            let key = attribute.key();
            if skip.contains(&key) || PROVIDER_ATTRIBUTES.contains(&key) {
                continue;
            }
            visit(attribute.expr(), &mut bound, &mut visitor);
        }
        for block in body.blocks() {
            visit_body(block.body(), &mut bound, &mut visitor);
        }
    }
    found
}

/// Namespaces OpenTofu binds itself, which therefore never name a block.
const OWN_NAMESPACES: [&str; 5] = ["each", "count", "self", "path", "terraform"];

fn push(found: &mut Vec<Reference>, reference: Reference) {
    if !found.contains(&reference) {
        found.push(reference);
    }
}

/// Visits every traversal in `expr`. `bound` holds the `for` iterator names in scope, which shadow
/// namespaces: in `[for s in x : s.id]`, `s.id` is the loop variable, not a resource.
fn visit(
    expr: &Expression,
    bound: &mut Vec<String>,
    visitor: &mut impl FnMut(&Traversal, &[String]),
) {
    match expr {
        Expression::Null
        | Expression::Bool(_)
        | Expression::Number(_)
        | Expression::String(_)
        | Expression::Variable(_) => {}
        Expression::Array(items) => items.iter().for_each(|e| visit(e, bound, visitor)),
        Expression::Object(object) => {
            for (key, value) in object.iter() {
                if let hcl::ObjectKey::Expression(key_expr) = key {
                    visit(key_expr, bound, visitor);
                }
                visit(value, bound, visitor);
            }
        }
        Expression::TemplateExpr(template_expr) => {
            visit_template_expr(template_expr, bound, visitor)
        }
        Expression::Traversal(traversal) => {
            visitor(traversal, bound);
            // Index operators can hold arbitrary expressions.
            visit(&traversal.expr, bound, visitor);
            for operator in &traversal.operators {
                if let TraversalOperator::Index(index) = operator {
                    visit(index, bound, visitor);
                }
            }
        }
        Expression::FuncCall(call) => call.args.iter().for_each(|e| visit(e, bound, visitor)),
        Expression::Parenthesis(inner) => visit(inner, bound, visitor),
        Expression::Conditional(conditional) => {
            visit(&conditional.cond_expr, bound, visitor);
            visit(&conditional.true_expr, bound, visitor);
            visit(&conditional.false_expr, bound, visitor);
        }
        Expression::Operation(operation) => match operation.as_ref() {
            Operation::Unary(op) => visit(&op.expr, bound, visitor),
            Operation::Binary(op) => {
                visit(&op.lhs_expr, bound, visitor);
                visit(&op.rhs_expr, bound, visitor);
            }
        },
        Expression::ForExpr(for_expr) => {
            // The collection is evaluated before the iterator names exist.
            visit(&for_expr.collection_expr, bound, visitor);

            let depth = bind(bound, for_expr.key_var.as_ref(), Some(&for_expr.value_var));
            if let Some(key_expr) = &for_expr.key_expr {
                visit(key_expr, bound, visitor);
            }
            visit(&for_expr.value_expr, bound, visitor);
            if let Some(cond_expr) = &for_expr.cond_expr {
                visit(cond_expr, bound, visitor);
            }
            bound.truncate(depth);
        }
        // `Expression` is #[non_exhaustive]; a new variant is skipped rather than break the build.
        _ => {}
    }
}

fn visit_template_expr(
    template_expr: &TemplateExpr,
    bound: &mut Vec<String>,
    visitor: &mut impl FnMut(&Traversal, &[String]),
) {
    // A malformed template was already rejected by `hcl::parse`.
    if let Ok(template) = Template::from_expr(template_expr) {
        visit_template(&template, bound, visitor);
    }
}

fn visit_template(
    template: &Template,
    bound: &mut Vec<String>,
    visitor: &mut impl FnMut(&Traversal, &[String]),
) {
    for element in template.elements() {
        match element {
            Element::Literal(_) => {}
            Element::Interpolation(interpolation) => visit(&interpolation.expr, bound, visitor),
            Element::Directive(directive) => match directive.as_ref() {
                Directive::If(directive) => {
                    visit(&directive.cond_expr, bound, visitor);
                    visit_template(&directive.true_template, bound, visitor);
                    if let Some(false_template) = &directive.false_template {
                        visit_template(false_template, bound, visitor);
                    }
                }
                Directive::For(directive) => {
                    visit(&directive.collection_expr, bound, visitor);
                    let depth = bind(
                        bound,
                        directive.key_var.as_ref(),
                        Some(&directive.value_var),
                    );
                    visit_template(&directive.template, bound, visitor);
                    bound.truncate(depth);
                }
            },
        }
    }
}

fn visit_body(
    body: &hcl::Body,
    bound: &mut Vec<String>,
    visitor: &mut impl FnMut(&Traversal, &[String]),
) {
    for attribute in body.attributes() {
        if PROVIDER_ATTRIBUTES.contains(&attribute.key()) {
            continue;
        }
        visit(attribute.expr(), bound, visitor);
    }
    for block in body.blocks() {
        visit_body(block.body(), bound, visitor);
    }
}

/// Pushes a `for` construct's iterator names, returning the depth to truncate back to.
fn bind(
    bound: &mut Vec<String>,
    key_var: Option<&hcl::Identifier>,
    value_var: Option<&hcl::Identifier>,
) -> usize {
    let depth = bound.len();
    for identifier in [key_var, value_var].into_iter().flatten() {
        bound.push(identifier.as_str().to_string());
    }
    depth
}

/// The attribute names a traversal reads, in order, ignoring index and splat.
fn attributes(traversal: &Traversal) -> Vec<&str> {
    traversal
        .operators
        .iter()
        .filter_map(|operator| match operator {
            TraversalOperator::GetAttr(identifier) => Some(identifier.as_str()),
            _ => None,
        })
        .collect()
}

/// The name a traversal starts from, unless an enclosing `for` bound it.
fn root_of<'a>(traversal: &'a Traversal, bound: &[String]) -> Option<&'a str> {
    let Expression::Variable(root) = &traversal.expr else {
        return None;
    };
    if bound.iter().any(|name| name == root.as_str()) {
        return None;
    }
    Some(root.as_str())
}

fn as_reference(traversal: &Traversal, bound: &[String]) -> Option<Reference> {
    let root = root_of(traversal, bound)?;

    // Index and splat are stepped over, so a repeated module reads like a single one.
    let attrs = attributes(traversal);

    match root {
        "module" => Some(Reference::Module {
            name: attrs.first()?.to_string(),
            attr: attrs.get(1).map(|attr| attr.to_string()),
        }),
        "var" => Some(Reference::Var {
            name: attrs.first()?.to_string(),
        }),
        "local" => Some(Reference::Local {
            name: attrs.first()?.to_string(),
        }),
        "data" => Some(Reference::Data {
            data_type: attrs.first()?.to_string(),
            name: attrs.get(1)?.to_string(),
        }),
        namespace if OWN_NAMESPACES.contains(&namespace) => None,
        // Everything else in a `<type>.<name>` traversal is a managed resource.
        resource_type => Some(Reference::Resource {
            resource_type: resource_type.to_string(),
            name: attrs.first()?.to_string(),
        }),
    }
}

/// Matches `module.<name>`, keeping whether an instance was named.
fn as_module_use(traversal: &Traversal, bound: &[String]) -> Option<ModuleUse> {
    if root_of(traversal, bound)? != "module" {
        return None;
    }

    let mut operators = traversal.operators.iter();
    let name = match operators.next()? {
        TraversalOperator::GetAttr(identifier) => identifier.as_str().to_string(),
        _ => return None,
    };

    // An index or splat right after the name picks an instance; an attribute reads the module.
    let (keyed, attr) = match operators.next() {
        Some(TraversalOperator::GetAttr(identifier)) => {
            (false, Some(identifier.as_str().to_string()))
        }
        Some(
            TraversalOperator::Index(_)
            | TraversalOperator::LegacyIndex(_)
            | TraversalOperator::AttrSplat
            | TraversalOperator::FullSplat,
        ) => (
            true,
            operators.find_map(|operator| match operator {
                TraversalOperator::GetAttr(identifier) => Some(identifier.as_str().to_string()),
                _ => None,
            }),
        ),
        None => (false, None),
    };

    Some(ModuleUse { name, attr, keyed })
}

/// `provider = aws.eu` names a provider configuration, though it looks like a resource traversal.
const PROVIDER_ATTRIBUTES: [&str; 1] = ["provider"];

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn refs_of(expr_src: &str) -> Vec<Reference> {
        let body = hcl::parse(&format!("x = {expr_src}\n")).expect("valid HCL");
        let attribute = body.attributes().next().expect("one attribute");
        collect(attribute.expr())
    }

    fn module_ref(name: &str, attr: &str) -> Reference {
        Reference::Module {
            name: name.to_string(),
            attr: Some(attr.to_string()),
        }
    }

    #[test]
    fn bare_module_traversal() {
        assert_eq!(
            refs_of("module.bucket.arn"),
            vec![module_ref("bucket", "arn")]
        );
    }

    #[test]
    fn module_without_an_attribute() {
        assert_eq!(
            refs_of("module.bucket"),
            vec![Reference::Module {
                name: "bucket".to_string(),
                attr: None
            }]
        );
    }

    #[test]
    fn interpolated_into_a_string() {
        assert_eq!(
            refs_of(r#""prefix-${module.bucket.arn}-suffix""#),
            vec![module_ref("bucket", "arn")]
        );
    }

    #[test]
    fn nested_in_collections() {
        assert_eq!(
            refs_of("[module.a.id, { k = module.b.id }]"),
            vec![module_ref("a", "id"), module_ref("b", "id")]
        );
    }

    #[test]
    fn inside_a_function_call() {
        assert_eq!(
            refs_of(r#"join(",", [module.a.id, var.name])"#),
            vec![
                module_ref("a", "id"),
                Reference::Var {
                    name: "name".to_string()
                }
            ]
        );
    }

    #[test]
    fn inside_a_conditional_and_operation() {
        assert_eq!(
            refs_of("var.enabled ? module.a.id : module.b.id"),
            vec![
                Reference::Var {
                    name: "enabled".to_string()
                },
                module_ref("a", "id"),
                module_ref("b", "id"),
            ]
        );
        assert_eq!(
            refs_of("var.count_a + var.count_b"),
            vec![
                Reference::Var {
                    name: "count_a".to_string()
                },
                Reference::Var {
                    name: "count_b".to_string()
                }
            ]
        );
    }

    #[test]
    fn inside_a_for_expression() {
        assert_eq!(
            refs_of("[for s in module.a.subnets : s.id if var.enabled]"),
            vec![
                module_ref("a", "subnets"),
                Reference::Var {
                    name: "enabled".to_string()
                }
            ]
        );
    }

    #[test]
    fn a_repeated_module_reads_like_a_single_one() {
        for expr in ["module.a[*].id", r#"module.a["eu"].id"#, "module.a[0].id"] {
            assert_eq!(refs_of(expr), vec![module_ref("a", "id")], "{expr}");
        }
    }

    #[test]
    fn a_for_iterator_shadows_the_resource_namespace() {
        // `s.id` is the loop variable, not a resource of type `s`.
        assert_eq!(
            refs_of("[for s in module.a.subnets : s.id]"),
            vec![module_ref("a", "subnets")]
        );
    }

    #[test]
    fn shadowing_ends_with_the_loop() {
        // The second `s.id` is outside the comprehension, so it is a resource.
        assert_eq!(
            refs_of("concat([for s in var.list : s.id], [s.id])"),
            vec![
                Reference::Var {
                    name: "list".to_string()
                },
                Reference::Resource {
                    resource_type: "s".to_string(),
                    name: "id".to_string()
                }
            ]
        );
    }

    #[test]
    fn both_iterator_names_are_shadowed() {
        assert_eq!(
            refs_of("{for k, v in var.m : k.x => v.y}"),
            vec![Reference::Var {
                name: "m".to_string()
            }]
        );
    }

    #[test]
    fn nested_loops_shadow_independently() {
        assert_eq!(
            refs_of("[for a in var.outer : [for b in a.items : b.id]]"),
            vec![Reference::Var {
                name: "outer".to_string()
            }]
        );
    }

    #[test]
    fn a_template_for_directive_shadows_too() {
        let body = hcl::parse("x = <<-EOT\n%{ for s in var.list }${s.id}%{ endfor }\nEOT\n")
            .expect("valid HCL");
        let attribute = body.attributes().next().expect("one attribute");
        assert_eq!(
            collect(attribute.expr()),
            vec![Reference::Var {
                name: "list".to_string()
            }]
        );
    }

    #[test]
    fn data_and_local_references() {
        assert_eq!(
            refs_of("data.aws_region.current.name"),
            vec![Reference::Data {
                data_type: "aws_region".to_string(),
                name: "current".to_string()
            }]
        );
        assert_eq!(
            refs_of("local.prefix"),
            vec![Reference::Local {
                name: "prefix".to_string()
            }]
        );
    }

    #[test]
    fn terraform_own_namespaces_are_not_resources() {
        for expr in [
            "each.value",
            "count.index",
            "path.module",
            "terraform.workspace",
        ] {
            assert_eq!(refs_of(expr), vec![], "{expr} should not be a reference");
        }
    }

    #[test]
    fn a_bare_type_and_name_is_a_managed_resource() {
        assert_eq!(
            refs_of("aws_s3_bucket.direct.id"),
            vec![Reference::Resource {
                resource_type: "aws_s3_bucket".to_string(),
                name: "direct".to_string()
            }]
        );
    }

    #[test]
    fn an_index_where_a_resource_name_belongs_is_not_a_reference() {
        // `tags["env"]` has no attribute name to key a resource on.
        assert_eq!(refs_of(r#"tags["env"]"#), vec![]);
    }

    #[test]
    fn collects_through_nested_blocks() {
        let body = hcl::parse(
            r#"
resource "aws_s3_bucket_lifecycle_configuration" "expire" {
  bucket = module.bucket.bucket_id

  rule {
    id     = var.rule_id
    status = "Enabled"

    expiration {
      days = var.days
    }
  }
}
"#,
        )
        .expect("valid HCL");
        let block = body.blocks().next().expect("one block");

        assert_eq!(
            collect_in_body(block.body()),
            vec![
                module_ref("bucket", "bucket_id"),
                Reference::Var {
                    name: "rule_id".to_string()
                },
                Reference::Var {
                    name: "days".to_string()
                },
            ]
        );
    }

    #[test]
    fn a_provider_argument_is_not_a_resource_reference() {
        let body = hcl::parse("resource \"a\" \"b\" {\n  provider = aws.eu\n  x = var.y\n}\n")
            .expect("valid HCL");
        let block = body.blocks().next().expect("one block");
        assert_eq!(
            collect_in_body(block.body()),
            vec![Reference::Var {
                name: "y".to_string()
            }]
        );
    }

    #[test]
    fn heredoc_interpolations_are_found() {
        let body =
            hcl::parse("x = <<-EOT\n  arn is ${module.bucket.arn}\nEOT\n").expect("valid HCL");
        let attribute = body.attributes().next().expect("one attribute");
        assert_eq!(collect(attribute.expr()), vec![module_ref("bucket", "arn")]);
    }

    #[test]
    fn duplicates_collapse() {
        assert_eq!(
            refs_of(r#""${module.a.id}-${module.a.id}""#),
            vec![module_ref("a", "id")]
        );
    }

    #[test]
    fn a_module_use_says_whether_an_instance_was_named() {
        let uses = |src: &str| {
            let body = hcl::parse(&format!("x = {src}\n")).expect("valid HCL");
            module_uses(body.attributes().next().expect("one attribute").expr())
        };

        assert_eq!(
            uses("module.a.id"),
            vec![ModuleUse {
                name: "a".to_string(),
                attr: Some("id".to_string()),
                keyed: false
            }]
        );
        for src in [r#"module.a["eu"].id"#, "module.a[0].id", "module.a[*].id"] {
            assert_eq!(
                uses(src),
                vec![ModuleUse {
                    name: "a".to_string(),
                    attr: Some("id".to_string()),
                    keyed: true
                }],
                "{src}"
            );
        }
        assert_eq!(
            uses("module.a"),
            vec![ModuleUse {
                name: "a".to_string(),
                attr: None,
                keyed: false
            }]
        );
    }

    #[test]
    fn a_module_use_inside_a_loop_is_still_found() {
        let body = hcl::parse("x = [for k, v in module.a : v.id]\n").expect("valid HCL");
        assert_eq!(
            module_uses(body.attributes().next().expect("one attribute").expr()),
            vec![ModuleUse {
                name: "a".to_string(),
                attr: None,
                keyed: false
            }]
        );
    }

    #[test]
    fn the_namespaces_opentofu_binds_are_reported_separately() {
        let namespaces_of = |src: &str| {
            let body = hcl::parse(&format!("x = {src}\n")).expect("valid HCL");
            namespaces(body.attributes().next().expect("one attribute").expr())
        };

        assert_eq!(namespaces_of("each.value"), ["each".to_string()].into());
        assert_eq!(namespaces_of("count.index"), ["count".to_string()].into());
        assert_eq!(
            namespaces_of(r#""${each.key}-${count.index}""#),
            ["count".to_string(), "each".to_string()].into()
        );
        assert_eq!(namespaces_of("var.name"), BTreeSet::new());
        // An iterator named `each` is the loop's, not OpenTofu's.
        assert_eq!(
            namespaces_of("[for each in var.list : each.id]"),
            BTreeSet::new()
        );
    }
}
