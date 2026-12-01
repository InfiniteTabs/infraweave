//! End-to-end: a multi-file stack from `.tf` text to the root module that gets published.

use std::collections::BTreeMap;

use stack_compose::{
    compose, parse_stack, ComposeConfig, ModuleKind, ModuleVariable, ResolvedModule, SourceFile,
};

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
            ModuleVariable::required("bucket_name"),
            ModuleVariable::optional("tags"),
        ],
        outputs: vec!["bucket_arn".to_string(), "bucket_id".to_string()],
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
        version: "2.1.0-dev".to_string(),
        variables: vec![
            ModuleVariable::required("queue_name"),
            ModuleVariable::optional("notification_arn"),
        ],
        outputs: vec!["queue_url".to_string()],
        providers: vec!["aws-6".to_string()],
    }
}

fn stack_files() -> Vec<SourceFile> {
    vec![
        SourceFile::new(
            "main.tf",
            r#"
locals {
  prefix = "${var.name}-${var.environment}"
}

module "bucket" {
  source  = "infraweave::dev/s3bucket"
  version = "0.1.3"

  bucket_name = "${local.prefix}-assets"
  tags        = var.tags
}

module "queue" {
  source  = "registry.example.com/module/sqsqueue/aws"
  version = "2.1.0-dev"

  queue_name       = "${local.prefix}-events"
  notification_arn = module.bucket.bucket_arn
}
"#,
        ),
        SourceFile::new(
            "variables.tf",
            r#"
variable "name" {
  type        = string
  description = "Application name"
}

variable "environment" {
  type        = string
  description = "Deployment environment"
  default     = "dev"
}

variable "tags" {
  type    = map(string)
  default = {}
}
"#,
        ),
        SourceFile::new(
            "outputs.tf",
            r#"
output "bucket_arn" {
  value = module.bucket.bucket_arn
}

output "queue_url" {
  value = module.queue.queue_url
}
"#,
        ),
    ]
}

fn config() -> ComposeConfig {
    ComposeConfig::with_registry_hosts(["registry.example.com"])
}

fn resolved() -> BTreeMap<String, ResolvedModule> {
    BTreeMap::from([
        ("bucket".to_string(), bucket()),
        ("queue".to_string(), queue()),
    ])
}

#[test]
fn a_realistic_stack_composes_into_runnable_terraform() {
    let parsed = parse_stack(&stack_files(), &config()).expect("parses");
    let composition = compose(&parsed, &resolved()).expect("composes");

    assert!(
        !composition.has_errors(),
        "unexpected diagnostics: {:#?}",
        composition.diagnostics
    );

    let rendered = hcl::format::to_string(&composition.root_body).expect("formats");

    // Both spellings of an InfraWeave source resolve to a vendored directory.
    assert!(
        rendered.contains(r#"source = "./S3Bucket-0.1.3-dev""#),
        "{rendered}"
    );
    assert!(
        rendered.contains(r#"source = "./SqsQueue-2.1.0-dev""#),
        "{rendered}"
    );
    // OpenTofu rejects `version` on a local path.
    assert!(!rendered.contains("version ="), "{rendered}");

    hcl::parse(&rendered).expect("composed output is valid HCL");
}

#[test]
fn the_users_own_hcl_survives_untouched() {
    let parsed = parse_stack(&stack_files(), &config()).expect("parses");
    let composition = compose(&parsed, &resolved()).expect("composes");
    let rendered = hcl::format::to_string(&composition.root_body).expect("formats");

    for expected in [
        r#"prefix = "${var.name}-${var.environment}""#,
        r#"bucket_name = "${local.prefix}-assets""#,
        "notification_arn = module.bucket.bucket_arn",
        r#"variable "name""#,
        r#"variable "environment""#,
        r#"output "queue_url""#,
    ] {
        assert!(
            rendered.contains(expected),
            "missing {expected}\n{rendered}"
        );
    }
}

#[test]
fn the_graph_describes_the_whole_composition() {
    let parsed = parse_stack(&stack_files(), &config()).expect("parses");
    let composition = compose(&parsed, &resolved()).expect("composes");
    let graph = &composition.graph;

    let ids: Vec<&str> = graph.nodes.iter().map(|n| n.id.as_str()).collect();
    for expected in [
        "var.name",
        "var.environment",
        "var.tags",
        "local.prefix",
        "module.bucket",
        "module.queue",
        "output.bucket_arn",
        "output.queue_url",
    ] {
        assert!(ids.contains(&expected), "missing node {expected}\n{ids:?}");
    }

    for edge in &graph.edges {
        assert!(ids.contains(&edge.from.as_str()), "dangling from {edge:?}");
        assert!(ids.contains(&edge.to.as_str()), "dangling to {edge:?}");
    }

    let bucket_node = graph
        .nodes
        .iter()
        .find(|n| n.id == "module.bucket")
        .expect("bucket node");
    assert_eq!(bucket_node.version.as_deref(), Some("0.1.3-dev"));
    assert_eq!(bucket_node.track.as_deref(), Some("dev"));
}

#[test]
fn providers_are_collected_across_modules_without_duplication() {
    let parsed = parse_stack(&stack_files(), &config()).expect("parses");
    let composition = compose(&parsed, &resolved()).expect("composes");
    assert_eq!(composition.providers, vec!["aws-6".to_string()]);
}

#[test]
fn a_mistake_anywhere_in_the_stack_is_reported_before_publishing() {
    let files = vec![SourceFile::new(
        "main.tf",
        r#"
variable "name" {
  type = string
}

module "bucket" {
  source      = "infraweave::dev/s3bucket"
  version     = "0.1.3"
  bucket_nmae = var.name
}

module "queue" {
  source           = "infraweave::dev/sqsqueue"
  version          = "2.1.0"
  queue_name       = var.name
  notification_arn = module.bucket.bukcet_arn
}
"#,
    )];

    let parsed = parse_stack(&files, &config()).expect("parses");
    let composition = compose(&parsed, &resolved()).expect("composes");

    assert!(composition.has_errors());
    let codes: Vec<&str> = composition
        .diagnostics
        .iter()
        .map(|d| d.code.as_str())
        .collect();

    // All three are reported in one run.
    assert!(codes.contains(&"unknown-module-input"), "{codes:?}");
    assert!(codes.contains(&"missing-required-input"), "{codes:?}");
    assert!(codes.contains(&"unknown-module-output"), "{codes:?}");

    let report = composition.error_report();
    assert!(report.contains("did you mean `bucket_name`?"), "{report}");
    assert!(report.contains("did you mean `bucket_arn`?"), "{report}");
}

/// Add what a published module lacks, wired to its outputs, without forking it.
#[test]
fn a_stack_can_extend_a_published_module_in_place() {
    let files = vec![SourceFile::new(
        "main.tf",
        r#"
variable "name" {
  type = string
}

variable "retention_days" {
  type    = number
  default = 90
}

module "bucket" {
  source  = "infraweave::dev/s3bucket"
  version = "0.1.3"

  bucket_name = var.name
}

# The module does not manage lifecycle rules; the stack adds one.
resource "aws_s3_bucket_lifecycle_configuration" "expire" {
  bucket = module.bucket.bucket_id

  rule {
    id     = "expire"
    status = "Enabled"

    expiration {
      days = var.retention_days
    }
  }
}

output "bucket_arn" {
  value = module.bucket.bucket_arn
}
"#,
    )];

    let parsed = parse_stack(&files, &config()).expect("parses");
    let composition =
        compose(&parsed, &BTreeMap::from([("bucket".to_string(), bucket())])).expect("composes");

    assert!(
        !composition.has_errors(),
        "unexpected diagnostics: {:#?}",
        composition.diagnostics
    );

    let rendered = hcl::format::to_string(&composition.root_body).expect("formats");

    assert!(
        rendered.contains(r#"source = "./S3Bucket-0.1.3-dev""#),
        "{rendered}"
    );
    assert!(
        rendered.contains(r#"resource "aws_s3_bucket_lifecycle_configuration" "expire""#),
        "{rendered}"
    );
    assert!(
        rendered.contains("bucket = module.bucket.bucket_id"),
        "{rendered}"
    );
    hcl::parse(&rendered).expect("composed output is valid HCL");

    let graph = &composition.graph;
    assert!(graph
        .nodes
        .iter()
        .any(|n| n.id == "aws_s3_bucket_lifecycle_configuration.expire"));
    assert!(
        graph
            .edges
            .iter()
            .any(|e| e.from == "module.bucket"
                && e.to == "aws_s3_bucket_lifecycle_configuration.expire"),
        "{:#?}",
        graph.edges
    );
}

#[test]
fn a_typo_in_an_extension_is_caught_before_publishing() {
    let files = vec![SourceFile::new(
        "main.tf",
        r#"
module "bucket" {
  source      = "infraweave::dev/s3bucket"
  version     = "0.1.3"
  bucket_name = "b"
}

resource "aws_s3_bucket_lifecycle_configuration" "expire" {
  bucket = module.bucket.bucket_idd
}
"#,
    )];

    let parsed = parse_stack(&files, &config()).expect("parses");
    let composition =
        compose(&parsed, &BTreeMap::from([("bucket".to_string(), bucket())])).expect("composes");

    assert!(composition.has_errors());
    let report = composition.error_report();
    assert!(report.contains("unknown-module-output"), "{report}");
    assert!(report.contains("did you mean `bucket_id`?"), "{report}");
}

/// A published stack is called exactly like a module.
fn networking_stack() -> ResolvedModule {
    ResolvedModule {
        vendor_path: None,
        kind: ModuleKind::Stack,
        environment_variables: vec!["INFRAWEAVE_DEPLOYMENT_ID".to_string()],
        output_details: Default::default(),
        module: "networking".to_string(),
        module_name: "Networking".to_string(),
        track: "dev".to_string(),
        version: "3.0.0-dev".to_string(),
        variables: vec![ModuleVariable::required("cidr")],
        outputs: vec!["vpc_id".to_string(), "subnet_ids".to_string()],
        providers: vec!["aws-6".to_string()],
    }
}

#[test]
fn a_stack_can_call_another_stack_like_any_module() {
    let files = vec![SourceFile::new(
        "main.tf",
        r#"
variable "cidr" {
  type = string
}

variable "INFRAWEAVE_DEPLOYMENT_ID" {
  type    = string
  default = ""
}

module "net" {
  source  = "infraweave::dev/networking"
  version = "3.0.0"

  cidr = var.cidr
}

module "bucket" {
  source  = "infraweave::dev/s3bucket"
  version = "0.1.3"

  bucket_name = "assets-${module.net.vpc_id}"
}

output "vpc_id" {
  value = module.net.vpc_id
}
"#,
    )];

    let parsed = parse_stack(&files, &config()).expect("parses");
    let composition = compose(
        &parsed,
        &BTreeMap::from([
            ("net".to_string(), networking_stack()),
            ("bucket".to_string(), bucket()),
        ]),
    )
    .expect("composes");

    assert!(
        !composition.has_errors(),
        "unexpected diagnostics: {:#?}",
        composition.diagnostics
    );

    let rendered = hcl::format::to_string(&composition.root_body).expect("formats");
    assert!(
        rendered.contains(r#"source = "./Networking-3.0.0-dev""#),
        "{rendered}"
    );
    assert!(
        rendered.contains(r#"bucket_name = "assets-${module.net.vpc_id}""#),
        "{rendered}"
    );
    hcl::parse(&rendered).expect("composed output is valid HCL");
}

#[test]
fn a_typo_in_a_nested_stacks_output_is_caught() {
    let files = vec![SourceFile::new(
        "main.tf",
        r#"
module "net" {
  source  = "infraweave::dev/networking"
  version = "3.0.0"
  cidr    = "10.0.0.0/16"
}

output "vpc" {
  value = module.net.vpc_idd
}
"#,
    )];

    let parsed = parse_stack(&files, &config()).expect("parses");
    let composition = compose(
        &parsed,
        &BTreeMap::from([("net".to_string(), networking_stack())]),
    )
    .expect("composes");

    assert!(composition.has_errors());
    let report = composition.error_report();
    assert!(report.contains("has no output `vpc_idd`"), "{report}");
    assert!(report.contains("did you mean `vpc_id`?"), "{report}");
}

#[test]
fn platform_environment_variables_are_wired_through_automatically() {
    let files = vec![SourceFile::new(
        "main.tf",
        r#"
variable "INFRAWEAVE_DEPLOYMENT_ID" {
  type    = string
  default = ""
}

module "net" {
  source  = "infraweave::dev/networking"
  version = "3.0.0"
  cidr    = "10.0.0.0/16"
}
"#,
    )];

    let parsed = parse_stack(&files, &config()).expect("parses");
    let composition = compose(
        &parsed,
        &BTreeMap::from([("net".to_string(), networking_stack())]),
    )
    .expect("composes");

    let rendered = hcl::format::to_string(&composition.root_body).expect("formats");
    // The runner sets these only on the root; a callee would otherwise get "".
    assert!(
        rendered.contains("INFRAWEAVE_DEPLOYMENT_ID = var.INFRAWEAVE_DEPLOYMENT_ID"),
        "{rendered}"
    );
}

#[test]
fn an_explicitly_set_environment_variable_is_not_overwritten() {
    let files = vec![SourceFile::new(
        "main.tf",
        r#"
module "net" {
  source                   = "infraweave::dev/networking"
  version                  = "3.0.0"
  cidr                     = "10.0.0.0/16"
  INFRAWEAVE_DEPLOYMENT_ID = "explicit"
}
"#,
    )];

    let parsed = parse_stack(&files, &config()).expect("parses");
    let composition = compose(
        &parsed,
        &BTreeMap::from([("net".to_string(), networking_stack())]),
    )
    .expect("composes");

    let rendered = hcl::format::to_string(&composition.root_body).expect("formats");
    assert!(
        rendered.contains(r#"INFRAWEAVE_DEPLOYMENT_ID = "explicit""#),
        "{rendered}"
    );
    assert!(
        !rendered.contains("INFRAWEAVE_DEPLOYMENT_ID = var."),
        "{rendered}"
    );
}
