//! The composition graph, built from the same parse the publisher uses so it always describes the
//! OpenTofu that would be produced.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{
    compose::ResolvedModule,
    parse::{DeclaredVariable, ParsedStack},
    refs::Reference,
    types::TypeEnv,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeKind {
    Variable,
    /// A call to a published module.
    Module,
    /// A call to another published stack.
    Stack,
    Output,
    Local,
    Data,
    /// A `resource` declared by the stack itself.
    Resource,
}

/// One block in the composition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Node {
    /// Stable id, as the block is referenced in HCL: `module.bucket`, `data.aws_region.current`.
    pub id: String,
    pub kind: NodeKind,
    /// The block's own name, without the prefix.
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// Catalog module id, once resolved, e.g. `s3bucket`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub module: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub track: Option<String>,
    /// The `source` string as written.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// A variable's declared type or a local's inferred one.
    #[serde(rename = "valueType", skip_serializing_if = "Option::is_none")]
    pub value_type: Option<String>,
}

/// The type system's reading of the declaration, so `list( string )` and a default-implied type
/// read alike; otherwise the type as written.
fn declared_type(variable: &DeclaredVariable, types: &TypeEnv) -> Option<String> {
    match types.variables.get(&variable.name) {
        Some(known) if !known.is_unknown() => Some(known.to_string()),
        _ => variable.variable_type.clone(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeKind {
    /// A value flows from one block into another.
    Data,
    DependsOn,
}

/// A wire between two nodes, pointing the way the data flows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Edge {
    pub from: String,
    pub to: String,
    pub kind: EdgeKind,
    /// The output or attribute read on `from`, when one was named.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attribute: Option<String>,
    /// The argument on `to` that the value was assigned to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Graph {
    pub nodes: Vec<Node>,
    pub edges: Vec<Edge>,
}

impl Graph {
    /// `resolved` may be empty: the editor renders the graph before versions are resolved.
    pub fn build(parsed: &ParsedStack, resolved: &BTreeMap<String, ResolvedModule>) -> Graph {
        let mut graph = Graph::default();
        let types = parsed.type_env();

        for variable in &parsed.variables {
            graph.nodes.push(Node {
                id: format!("var.{}", variable.name),
                kind: NodeKind::Variable,
                name: variable.name.clone(),
                file: Some(variable.file.clone()),
                module: None,
                version: None,
                track: None,
                source: None,
                value_type: declared_type(variable, &types),
            });
        }

        for local in &parsed.locals {
            let id = format!("local.{}", local.name);
            graph.nodes.push(Node {
                id: id.clone(),
                kind: NodeKind::Local,
                name: local.name.clone(),
                file: Some(local.file.clone()),
                module: None,
                version: None,
                track: None,
                source: Some(local.expression.clone()),
                value_type: types
                    .locals
                    .get(&local.name)
                    .filter(|inferred| !inferred.is_unknown())
                    .map(ToString::to_string),
            });
            for reference in &local.references {
                graph.edges.push(Edge {
                    from: reference_id(reference),
                    to: id.clone(),
                    kind: EdgeKind::Data,
                    attribute: reference_attribute(reference),
                    input: None,
                });
            }
        }

        for other in &parsed.other {
            let Some(id) = other.reference_id() else {
                continue;
            };
            let kind = if other.identifier == "data" {
                NodeKind::Data
            } else {
                NodeKind::Resource
            };
            graph.nodes.push(Node {
                id: id.clone(),
                kind,
                name: format!("{}.{}", other.labels[0], other.labels[1]),
                file: Some(other.file.clone()),
                module: None,
                version: None,
                track: None,
                source: None,
                value_type: None,
            });
            for reference in &other.references {
                // `depends_on = [module.site]` is ordering: the block waits but reads nothing.
                let waits = other.depends_on.contains(reference);
                graph.edges.push(Edge {
                    from: reference_id(reference),
                    to: id.clone(),
                    kind: if waits {
                        EdgeKind::DependsOn
                    } else {
                        EdgeKind::Data
                    },
                    attribute: if waits {
                        None
                    } else {
                        reference_attribute(reference)
                    },
                    input: None,
                });
            }
        }

        for call in &parsed.module_calls {
            let resolution = resolved.get(&call.name);
            graph.nodes.push(Node {
                id: format!("module.{}", call.name),
                kind: match resolution {
                    Some(r) if r.is_stack() => NodeKind::Stack,
                    _ => NodeKind::Module,
                },
                name: call.name.clone(),
                file: Some(call.file.clone()),
                module: resolution.map(|r| r.module.clone()),
                version: resolution.map(|r| r.version.clone()),
                track: resolution.map(|r| r.track.clone()),
                source: Some(call.source_raw.clone()),
                value_type: None,
            });

            let target = format!("module.{}", call.name);
            for input in &call.inputs {
                for reference in &input.references {
                    graph.edges.push(Edge {
                        from: reference_id(reference),
                        to: target.clone(),
                        kind: EdgeKind::Data,
                        attribute: reference_attribute(reference),
                        input: Some(input.name.clone()),
                    });
                }
            }
            // What the module iterates over feeds it just as its arguments do.
            if let Some(kind) = call.meta.repeat_kind() {
                for reference in &call.meta.repeat_references {
                    graph.edges.push(Edge {
                        from: reference_id(reference),
                        to: target.clone(),
                        kind: EdgeKind::Data,
                        attribute: reference_attribute(reference),
                        input: Some(kind.to_string()),
                    });
                }
            }

            for dependency in &call.meta.depends_on {
                graph.edges.push(Edge {
                    from: format!("module.{dependency}"),
                    to: target.clone(),
                    kind: EdgeKind::DependsOn,
                    attribute: None,
                    input: None,
                });
            }
        }

        for output in &parsed.outputs {
            let id = format!("output.{}", output.name);
            graph.nodes.push(Node {
                id: id.clone(),
                kind: NodeKind::Output,
                name: output.name.clone(),
                file: Some(output.file.clone()),
                module: None,
                version: None,
                track: None,
                source: None,
                value_type: None,
            });
            for reference in &output.references {
                graph.edges.push(Edge {
                    from: reference_id(reference),
                    to: id.clone(),
                    kind: EdgeKind::Data,
                    attribute: reference_attribute(reference),
                    input: None,
                });
            }
        }

        graph
    }
}

fn reference_id(reference: &Reference) -> String {
    match reference {
        Reference::Module { name, .. } => format!("module.{name}"),
        Reference::Var { name } => format!("var.{name}"),
        Reference::Local { name } => format!("local.{name}"),
        Reference::Data { data_type, name } => format!("data.{data_type}.{name}"),
        Reference::Resource {
            resource_type,
            name,
        } => format!("{resource_type}.{name}"),
    }
}

fn reference_attribute(reference: &Reference) -> Option<String> {
    match reference {
        Reference::Module { attr, .. } => attr.clone(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{parse::parse_stack, ComposeConfig, SourceFile};
    use pretty_assertions::assert_eq;

    fn edges_into(source: &str, target: &str) -> Vec<(String, EdgeKind)> {
        let parsed = parse_stack(
            &[SourceFile {
                name: "main.tf".to_string(),
                contents: source.to_string(),
            }],
            &ComposeConfig::default(),
        )
        .expect("parses");
        Graph::build(&parsed, &BTreeMap::new())
            .edges
            .into_iter()
            .filter(|edge| edge.to == target)
            .map(|edge| (edge.from, edge.kind))
            .collect()
    }

    #[test]
    fn a_resource_that_only_waits_for_a_module_depends_on_it() {
        let edges = edges_into(
            r#"
            locals { name = "site" }
            module "site" {
              source  = "./site"
            }
            resource "aws_s3_bucket_policy" "site" {
              bucket     = local.name
              depends_on = [module.site]
            }
            "#,
            "aws_s3_bucket_policy.site",
        );

        assert_eq!(
            edges,
            vec![
                ("local.name".to_string(), EdgeKind::Data),
                ("module.site".to_string(), EdgeKind::DependsOn),
            ]
        );
    }

    #[test]
    fn reading_from_a_block_is_data_even_when_it_is_also_depended_on() {
        // One solid edge, not a solid and a dashed one saying the same thing.
        let edges = edges_into(
            r#"
            resource "aws_s3_bucket" "b" {}
            resource "aws_s3_bucket_policy" "p" {
              bucket     = aws_s3_bucket.b.id
              depends_on = [aws_s3_bucket.b]
            }
            "#,
            "aws_s3_bucket_policy.p",
        );

        assert_eq!(edges, vec![("aws_s3_bucket.b".to_string(), EdgeKind::Data)]);
    }

    #[test]
    fn a_reference_inside_a_nested_block_still_connects() {
        let edges = edges_into(
            r#"
            module "site" {
              source = "./site"
            }
            data "aws_iam_policy_document" "read" {
              statement {
                resources = ["${module.site.bucket_arn}/*"]
              }
            }
            "#,
            "data.aws_iam_policy_document.read",
        );

        assert_eq!(edges, vec![("module.site".to_string(), EdgeKind::Data)]);
    }

    fn graph_of(contents: &str) -> Graph {
        let parsed = parse_stack(
            &[SourceFile::new("main.tf", contents)],
            &ComposeConfig::default(),
        )
        .expect("parses");
        Graph::build(&parsed, &BTreeMap::new())
    }

    const WIRED: &str = r#"
variable "name" { type = string }

module "bucket" {
  source      = "infraweave::dev/s3bucket/0.1.3"
  bucket_name = var.name
}

module "queue" {
  source           = "infraweave::dev/sqsqueue/1.0.0"
  notification_arn = module.bucket.bucket_arn
}

output "arn" { value = module.bucket.bucket_arn }
"#;

    #[test]
    fn nodes_cover_every_declaration() {
        let graph = graph_of(WIRED);
        assert_eq!(
            graph
                .nodes
                .iter()
                .map(|n| n.id.as_str())
                .collect::<Vec<_>>(),
            vec!["var.name", "module.bucket", "module.queue", "output.arn"]
        );
    }

    #[test]
    fn edges_point_the_way_data_flows() {
        let graph = graph_of(WIRED);
        assert_eq!(
            graph.edges,
            vec![
                Edge {
                    from: "var.name".to_string(),
                    to: "module.bucket".to_string(),
                    kind: EdgeKind::Data,
                    attribute: None,
                    input: Some("bucket_name".to_string()),
                },
                Edge {
                    from: "module.bucket".to_string(),
                    to: "module.queue".to_string(),
                    kind: EdgeKind::Data,
                    attribute: Some("bucket_arn".to_string()),
                    input: Some("notification_arn".to_string()),
                },
                Edge {
                    from: "module.bucket".to_string(),
                    to: "output.arn".to_string(),
                    kind: EdgeKind::Data,
                    attribute: Some("bucket_arn".to_string()),
                    input: None,
                },
            ]
        );
    }

    #[test]
    fn what_a_module_iterates_over_is_wired_to_it() {
        let graph = graph_of(
            r#"
variable "clusters" {
  type = set(string)
}

module "eks" {
  source   = "infraweave::dev/eks/1.0.0"
  for_each = toset(var.clusters)
}
"#,
        );
        assert!(
            graph.edges.iter().any(|e| e.from == "var.clusters"
                && e.to == "module.eks"
                && e.input.as_deref() == Some("for_each")),
            "{:#?}",
            graph.edges
        );
    }

    #[test]
    fn depends_on_is_a_distinct_edge_kind() {
        let graph = graph_of(
            r#"
module "a" { source = "./a" }
module "b" {
  source = "./b"
  depends_on = [module.a]
}
"#,
        );
        assert_eq!(graph.edges.len(), 1);
        assert_eq!(graph.edges[0].kind, EdgeKind::DependsOn);
        assert_eq!(graph.edges[0].from, "module.a");
        assert_eq!(graph.edges[0].to, "module.b");
    }

    #[test]
    fn locals_and_data_become_nodes() {
        let graph = graph_of(
            r#"
locals { prefix = "p" }
data "aws_region" "current" {}
module "a" {
  source = "./a"
  x = local.prefix
  y = data.aws_region.current.name
}
"#,
        );
        let ids: Vec<&str> = graph.nodes.iter().map(|n| n.id.as_str()).collect();
        assert!(ids.contains(&"local.prefix"));
        assert!(ids.contains(&"data.aws_region.current"));
        // Every edge endpoint must exist as a node, or the graph cannot render.
        for edge in &graph.edges {
            assert!(
                ids.contains(&edge.from.as_str()),
                "missing node {}",
                edge.from
            );
            assert!(ids.contains(&edge.to.as_str()), "missing node {}", edge.to);
        }
    }

    #[test]
    fn a_resource_extending_a_module_appears_in_the_graph() {
        let graph = graph_of(
            r#"
module "bucket" {
  source = "infraweave::stable/s3bucket/1.2.0"
}

resource "aws_s3_bucket_lifecycle_configuration" "expire" {
  bucket = module.bucket.bucket_id

  rule {
    id = var.rule_id
  }
}

variable "rule_id" {
  type = string
}
"#,
        );

        let ids: Vec<&str> = graph.nodes.iter().map(|n| n.id.as_str()).collect();
        assert!(
            ids.contains(&"aws_s3_bucket_lifecycle_configuration.expire"),
            "{ids:?}"
        );

        let resource = graph
            .nodes
            .iter()
            .find(|n| n.id == "aws_s3_bucket_lifecycle_configuration.expire")
            .expect("resource node");
        assert_eq!(resource.kind, NodeKind::Resource);

        assert!(
            graph.edges.iter().any(|e| e.from == "module.bucket"
                && e.to == "aws_s3_bucket_lifecycle_configuration.expire"
                && e.attribute.as_deref() == Some("bucket_id")),
            "{:#?}",
            graph.edges
        );
        assert!(
            graph.edges.iter().any(|e| e.from == "var.rule_id"
                && e.to == "aws_s3_bucket_lifecycle_configuration.expire"),
            "{:#?}",
            graph.edges
        );
    }

    #[test]
    fn a_module_consuming_a_resource_is_wired_the_other_way() {
        let graph = graph_of(
            r#"
resource "aws_kms_key" "k" {
}

module "bucket" {
  source     = "infraweave::stable/s3bucket/1.2.0"
  kms_key_id = aws_kms_key.k.arn
}
"#,
        );
        assert!(
            graph.edges.iter().any(|e| e.from == "aws_kms_key.k"
                && e.to == "module.bucket"
                && e.input.as_deref() == Some("kms_key_id")),
            "{:#?}",
            graph.edges
        );
    }

    #[test]
    fn locals_are_wired_to_what_each_one_refers_to() {
        let graph = graph_of(
            r#"
variable "name" {
  type = string
}

locals {
  prefix   = "${var.name}-app"
  unrelated = "constant"
}
"#,
        );
        assert!(
            graph
                .edges
                .iter()
                .any(|e| e.from == "var.name" && e.to == "local.prefix"),
            "{:#?}",
            graph.edges
        );
        assert!(!graph.edges.iter().any(|e| e.to == "local.unrelated"));
    }

    #[test]
    fn resolution_metadata_lands_on_module_nodes() {
        let parsed = parse_stack(
            &[SourceFile::new(
                "main.tf",
                r#"module "bucket" { source = "infraweave::dev/s3bucket/0.1.3" }"#,
            )],
            &ComposeConfig::default(),
        )
        .expect("parses");
        let resolved = BTreeMap::from([(
            "bucket".to_string(),
            ResolvedModule {
                vendor_path: None,
                kind: crate::compose::ModuleKind::Module,
                environment_variables: vec![],
                output_details: Default::default(),
                module: "s3bucket".to_string(),
                module_name: "S3Bucket".to_string(),
                track: "dev".to_string(),
                version: "0.1.3-dev".to_string(),
                variables: vec![],
                outputs: vec![],
                providers: vec![],
            },
        )]);

        let graph = Graph::build(&parsed, &resolved);
        let node = &graph.nodes[0];
        assert_eq!(node.module.as_deref(), Some("s3bucket"));
        assert_eq!(node.version.as_deref(), Some("0.1.3-dev"));
        assert_eq!(node.track.as_deref(), Some("dev"));
        assert_eq!(
            node.source.as_deref(),
            Some("infraweave::dev/s3bucket/0.1.3")
        );
    }

    #[test]
    fn the_graph_round_trips_through_json() {
        let graph = graph_of(WIRED);
        let json = serde_json::to_string(&graph).expect("serializes");
        assert_eq!(
            serde_json::from_str::<Graph>(&json).expect("deserializes"),
            graph
        );
    }

    #[test]
    fn a_block_carries_the_type_of_what_it_holds() {
        let graph = graph_of(
            r#"
variable "clusters" { type = list(string) }
variable "region"   { default = "eu-west-1" }
variable "loose"    { }

locals {
  cluster_set = toset(var.clusters)
}
"#,
        );
        let type_of = |id: &str| {
            graph
                .nodes
                .iter()
                .find(|node| node.id == id)
                .unwrap_or_else(|| panic!("no node {id}"))
                .value_type
                .clone()
        };

        assert_eq!(type_of("var.clusters"), Some("list(string)".to_string()));
        // No declared type, but the default says what shape it is.
        assert_eq!(type_of("var.region"), Some("string".to_string()));
        assert_eq!(type_of("var.loose"), None);
        assert_eq!(
            type_of("local.cluster_set"),
            Some("set(string)".to_string())
        );
    }

    #[test]
    fn a_type_expression_we_do_not_model_is_still_shown_as_written() {
        let graph = graph_of(r#"variable "odd" { type = weird(thing) }"#);
        assert_eq!(
            graph.nodes[0].value_type.as_deref(),
            Some("weird(thing)"),
            "showing what the author wrote beats showing nothing"
        );
    }
}
