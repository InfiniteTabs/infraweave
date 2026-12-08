//! End to end: the tool calls an assistant would make for "one S3 bucket per cluster, named after
//! the cluster, and expose their ARNs", against a catalog served over HTTP. No model is involved.

use infraweave_tools::{ApiClient, Draft, DraftFile, ToolContext};
use serde_json::json;
use stack_compose::ComposeConfig;
use std::collections::HashMap;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Stands in for internal-api so the tools exercise their real HTTP client.
async fn catalog_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("binds");
    let addr = listener.local_addr().expect("has an address");

    let published = env_defs::ModuleResp {
        track: "dev".to_string(),
        version: "1.0.0-dev".to_string(),
        module: "s3bucket".to_string(),
        module_name: "S3Bucket".to_string(),
        module_type: "module".to_string(),
        description: "An S3 bucket".to_string(),
        tf_variables: vec![
            env_defs::TfVariable {
                name: "bucket_name".to_string(),
                _type: json!("string"),
                default: None,
                description: "Name of the bucket".to_string(),
                nullable: false,
                sensitive: false,
            },
            env_defs::TfVariable {
                name: "tags".to_string(),
                _type: json!("map(string)"),
                default: Some(json!({})),
                description: "Tags".to_string(),
                nullable: true,
                sensitive: false,
            },
        ],
        tf_outputs: vec![env_defs::TfOutput {
            name: "bucket_arn".to_string(),
            value: "aws_s3_bucket.this.arn".to_string(),
            description: String::new(),
            sensitive: None,
        }],
        tf_required_providers: vec![env_defs::TfRequiredProvider {
            name: "aws".to_string(),
            source: "hashicorp/aws".to_string(),
            version: "~> 6.0".to_string(),
        }],
        ..Default::default()
    };
    // Contains the first one's name, yet "s3 bucket" must still pick `s3bucket` without asking.
    let simple = env_defs::ModuleResp {
        module: "s3bucketsimple".to_string(),
        module_name: "S3BucketSimple".to_string(),
        description: "A simpler S3 bucket".to_string(),
        ..published.clone()
    };
    serve(listener, addr, vec![published, simple])
}

/// A version listing returns only the module it names; answering every path with every module
/// would let a tool use the wrong module's inputs and still pass.
fn serve(
    listener: TcpListener,
    addr: std::net::SocketAddr,
    entries: Vec<env_defs::ModuleResp>,
) -> String {
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let entries = entries.clone();
            tokio::spawn(async move {
                let mut buffer = [0u8; 2048];
                let read = socket.read(&mut buffer).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buffer[..read]).to_string();
                let path = head
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/")
                    .to_string();

                let wanted: Vec<&env_defs::ModuleResp> = match path.split("/versions/").nth(1) {
                    Some(rest) => {
                        let module = rest.rsplit('/').next().unwrap_or_default();
                        entries.iter().filter(|e| e.module == module).collect()
                    }
                    None => entries.iter().collect(),
                };
                let body = serde_json::to_string(&wanted).expect("serializes");

                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.flush().await;
            });
        }
    });

    format!("http://{addr}")
}

/// Two modules that belong together: a bucket that can host a site and a DNS record to point at it.
async fn solution_catalog() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("binds");
    let addr = listener.local_addr().expect("has an address");

    let mut bucket = env_defs::ModuleResp {
        track: "dev".to_string(),
        version: "1.0.0-dev".to_string(),
        module: "s3bucket".to_string(),
        module_name: "S3Bucket".to_string(),
        module_type: "module".to_string(),
        description: "An S3 bucket, which can host a static website".to_string(),
        tf_variables: vec![
            env_defs::TfVariable {
                name: "bucket_name".to_string(),
                _type: json!("string"),
                default: None,
                description: "Name of the bucket".to_string(),
                nullable: false,
                sensitive: false,
            },
            env_defs::TfVariable {
                name: "enable_acl".to_string(),
                _type: json!("bool"),
                default: Some(json!(false)),
                description: "Whether to enable the ACL".to_string(),
                nullable: true,
                sensitive: false,
            },
        ],
        tf_outputs: vec![
            // Interpolated, so its type is knowable from the expression.
            env_defs::TfOutput {
                name: "website_endpoint".to_string(),
                value: "\"${var.bucket_name}.s3-website.amazonaws.com\"".to_string(),
                description: "Where the site is served from".to_string(),
                sensitive: None,
            },
            // A resource attribute, whose type nothing can know.
            env_defs::TfOutput {
                name: "bucket_arn".to_string(),
                value: "aws_s3_bucket.this.arn".to_string(),
                description: String::new(),
                sensitive: None,
            },
        ],
        tf_required_providers: vec![env_defs::TfRequiredProvider {
            name: "aws".to_string(),
            source: "hashicorp/aws".to_string(),
            version: "~> 6.0".to_string(),
        }],
        ..Default::default()
    };
    bucket.manifest.spec.providers = vec![env_defs::Provider {
        name: "aws-6".to_string(),
    }];

    let record = env_defs::ModuleResp {
        module: "route53record".to_string(),
        module_name: "Route53Record".to_string(),
        description: "A DNS record pointing at something".to_string(),
        tf_variables: vec![
            env_defs::TfVariable {
                name: "zone_name".to_string(),
                _type: json!("string"),
                default: None,
                description: "Hosted zone to create the record in".to_string(),
                nullable: false,
                sensitive: false,
            },
            env_defs::TfVariable {
                name: "records".to_string(),
                _type: json!("list(string)"),
                default: Some(json!(["192.0.2.44"])),
                description: "What the record points at".to_string(),
                nullable: true,
                sensitive: false,
            },
        ],
        tf_outputs: vec![env_defs::TfOutput {
            name: "record_fqdn".to_string(),
            value: "aws_route53_record.this.fqdn".to_string(),
            description: String::new(),
            sensitive: None,
        }],
        ..bucket.clone()
    };

    serve(listener, addr, vec![bucket, record])
}

async fn call(ctx: &ToolContext, name: &str, args: serde_json::Value) -> String {
    let tools: HashMap<String, _> = infraweave_tools::authoring_tools()
        .into_iter()
        .map(|tool| (tool.def().name.to_string(), tool))
        .collect();
    let tool = tools
        .get(name)
        .unwrap_or_else(|| panic!("no tool named `{name}`"));
    tool.execute(ctx, args)
        .await
        .unwrap_or_else(|error| panic!("`{name}` failed: {error}"))
}

#[tokio::test]
async fn a_module_is_built_one_tool_call_at_a_time() {
    let endpoint = catalog_server().await;
    let draft = Draft::new(
        vec![DraftFile::new("main.tf", "")],
        ComposeConfig::with_registry_hosts(["registry.test"]),
    );
    let ctx = ToolContext::new(ApiClient::new(&endpoint, "test-token").expect("client"))
        .with_draft(draft.clone())
        .with_track("dev");

    call(
        &ctx,
        "declare_variable",
        json!({ "name": "clusters", "type": "list(string)", "description": "Clusters to create a bucket for" }),
    )
    .await;

    let added = call(
        &ctx,
        "add_module_call",
        json!({ "module": "s3bucket", "name": "assets" }),
    )
    .await;
    assert!(
        added.contains("registry.test/module/s3bucket/aws"),
        "the source is addressed the way the editor would address it: {added}"
    );
    assert!(
        added.contains("bucket_name"),
        "the required input is named, so the next call knows to set it: {added}"
    );

    let repeated = call(
        &ctx,
        "set_module_repeat",
        json!({ "module": "assets", "kind": "for_each", "expression": "var.clusters" }),
    )
    .await;
    assert!(
        repeated.contains("toset(var.clusters)"),
        "the wrap is applied rather than reported: {repeated}"
    );
    assert!(
        repeated.contains("each.value"),
        "and what the block can now read is named: {repeated}"
    );

    call(
        &ctx,
        "set_module_input",
        json!({ "module": "assets", "input": "bucket_name", "expression": "each.value" }),
    )
    .await;

    call(
        &ctx,
        "declare_output",
        json!({
            "name": "bucket_arns",
            "expression": "{ for cluster, bucket in module.assets : cluster => bucket.bucket_arn }",
            "description": "Bucket ARN per cluster"
        }),
    )
    .await;

    call(&ctx, "organize_module_files", json!({})).await;

    let validated = call(&ctx, "validate_module_draft", json!({})).await;
    assert!(
        validated.contains("No problems"),
        "the finished module should publish cleanly:\n{validated}"
    );

    let files: HashMap<String, String> = draft
        .files()
        .into_iter()
        .map(|file| (file.name, file.contents))
        .collect();
    assert_eq!(
        {
            let mut names: Vec<&String> = files.keys().collect();
            names.sort();
            names
        },
        vec!["main.tf", "outputs.tf", "variables.tf"]
    );
    assert!(files["variables.tf"].contains("variable \"clusters\""));
    assert!(files["main.tf"].contains("for_each = toset(var.clusters)"));
    assert!(files["main.tf"].contains("bucket_name = each.value"));
    assert!(files["outputs.tf"].contains("output \"bucket_arns\""));

    let sources: Vec<stack_compose::SourceFile> = files
        .iter()
        .map(|(name, contents)| stack_compose::SourceFile::new(name.clone(), contents.clone()))
        .collect();
    stack_compose::parse_stack(&sources, &ComposeConfig::default()).expect("parses");
}

#[tokio::test]
async fn a_mistake_is_reported_rather_than_written() {
    let endpoint = catalog_server().await;
    let draft = Draft::new(
        vec![DraftFile::new(
            "main.tf",
            "variable \"name\" {\n  type = string\n}\n",
        )],
        ComposeConfig::default(),
    );
    let ctx = ToolContext::new(ApiClient::new(&endpoint, "test-token").expect("client"))
        .with_draft(draft.clone())
        .with_track("dev");

    call(
        &ctx,
        "add_module_call",
        json!({ "module": "s3bucket", "name": "assets" }),
    )
    .await;

    let refused = call(
        &ctx,
        "set_module_repeat",
        json!({ "module": "assets", "kind": "for_each", "expression": "var.name" }),
    )
    .await;
    assert!(refused.contains("for-each-not-a-collection"), "{refused}");

    call(
        &ctx,
        "set_module_input",
        json!({ "module": "assets", "input": "bucket_nmae", "value": "typo" }),
    )
    .await;
    let validated = call(&ctx, "validate_module_draft", json!({})).await;
    assert!(validated.contains("unknown-module-input"), "{validated}");
    assert!(
        validated.contains("bucket_name"),
        "and the suggestion names the input it meant: {validated}"
    );
}

#[tokio::test]
async fn a_value_that_differs_per_deployment_becomes_an_input() {
    let endpoint = catalog_server().await;
    let draft = Draft::new(
        vec![DraftFile::new("main.tf", "")],
        ComposeConfig::with_registry_hosts(["registry.test"]),
    );
    let ctx = ToolContext::new(ApiClient::new(&endpoint, "test-token").expect("client"))
        .with_draft(draft.clone())
        .with_track("dev");

    let added = call(
        &ctx,
        "add_module_call",
        json!({ "module": "s3bucket", "name": "assets" }),
    )
    .await;
    assert!(added.contains("expose_module_input"), "{added}");
    assert!(added.contains("missing-required-input"), "{added}");

    let exposed = call(
        &ctx,
        "expose_module_input",
        json!({ "module": "assets", "input": "bucket_name" }),
    )
    .await;
    assert!(
        exposed.contains("No problems"),
        "the module is now valid:\n{exposed}"
    );

    let files: HashMap<String, String> = draft
        .files()
        .into_iter()
        .map(|file| (file.name, file.contents))
        .collect();

    let declared = files.get("variables.tf").expect("variables.tf");
    // The type and description come from the published module.
    assert!(declared.contains("variable \"bucket_name\""), "{declared}");
    assert!(declared.contains("type = string"), "{declared}");
    assert!(declared.contains("Name of the bucket"), "{declared}");
    assert!(!declared.contains("default"), "{declared}");

    assert!(
        files["main.tf"].contains("bucket_name = var.bucket_name"),
        "{}",
        files["main.tf"]
    );
}

#[tokio::test]
async fn an_optional_input_keeps_the_default_it_was_published_with() {
    let endpoint = catalog_server().await;
    let draft = Draft::new(
        vec![DraftFile::new("main.tf", "")],
        ComposeConfig::with_registry_hosts(["registry.test"]),
    );
    let ctx = ToolContext::new(ApiClient::new(&endpoint, "test-token").expect("client"))
        .with_draft(draft.clone())
        .with_track("dev");

    call(
        &ctx,
        "add_module_call",
        json!({ "module": "s3bucket", "name": "assets" }),
    )
    .await;
    call(
        &ctx,
        "expose_module_input",
        json!({ "module": "assets", "input": "tags", "name": "tags" }),
    )
    .await;

    let declared = draft.file("variables.tf").expect("variables.tf");
    assert!(declared.contains("variable \"tags\""), "{declared}");
    assert!(declared.contains("map(string)"), "{declared}");
    assert!(declared.contains("default"), "{declared}");
}

#[tokio::test]
async fn one_call_adds_the_module_and_the_inputs_it_needs() {
    let endpoint = catalog_server().await;
    let draft = Draft::new(
        vec![DraftFile::new("main.tf", "")],
        ComposeConfig::with_registry_hosts(["registry.test"]),
    );
    let ctx = ToolContext::new(ApiClient::new(&endpoint, "test-token").expect("client"))
        .with_draft(draft.clone())
        .with_track("dev");

    let out = call(&ctx, "add_module_for", json!({ "what": "s3 bucket" })).await;
    println!("{out}");

    assert!(out.contains("s3bucket"), "{out}");
    assert!(!out.contains("More than one"), "{out}");
    assert!(out.contains("var.bucket_name"), "{out}");
    assert!(out.contains("Left at their defaults: `tags`"), "{out}");
    assert!(
        out.contains("No problems"),
        "the module is valid straight away:\n{out}"
    );

    let files: HashMap<String, String> = draft
        .files()
        .into_iter()
        .map(|file| (file.name, file.contents))
        .collect();
    assert!(
        files["main.tf"].contains("module \"s3bucket\""),
        "{:?}",
        files
    );
    assert!(files["main.tf"].contains("bucket_name = var.bucket_name"));
    assert!(files["variables.tf"].contains("variable \"bucket_name\""));
    assert!(
        !files["main.tf"].contains("tags"),
        "an optional input with a default is left alone: {}",
        files["main.tf"]
    );
}

#[tokio::test]
async fn a_genuine_tie_is_put_to_the_user_instead_of_guessed() {
    let endpoint = catalog_server().await;
    let draft = Draft::new(
        vec![DraftFile::new("main.tf", "")],
        ComposeConfig::default(),
    );
    let ctx = ToolContext::new(ApiClient::new(&endpoint, "test-token").expect("client"))
        .with_draft(draft.clone())
        .with_track("dev");

    // Both published modules contain "bucket" and neither matches it exactly.
    let out = call(&ctx, "add_module_for", json!({ "what": "bucket" })).await;
    assert!(out.contains("More than one"), "{out}");
    assert!(
        out.contains("s3bucket") && out.contains("s3bucketsimple"),
        "{out}"
    );
    assert_eq!(draft.file("main.tf").as_deref(), Some(""));
}

#[tokio::test]
async fn an_exact_module_and_version_can_be_named() {
    let endpoint = catalog_server().await;
    let draft = Draft::new(
        vec![DraftFile::new("main.tf", "")],
        ComposeConfig::default(),
    );
    let ctx = ToolContext::new(ApiClient::new(&endpoint, "test-token").expect("client"))
        .with_draft(draft.clone())
        .with_track("dev");

    let out = call(
        &ctx,
        "add_module_for",
        json!({ "module": "s3bucketsimple", "name": "assets", "version": "1.0.0-dev" }),
    )
    .await;
    assert!(out.contains("s3bucketsimple"), "{out}");
    assert!(draft.file("main.tf").unwrap().contains("module \"assets\""));

    // A version that does not exist is refused, naming the ones that do.
    let tools = infraweave_tools::authoring_tools();
    let tool = tools
        .iter()
        .find(|tool| tool.def().name == "add_module_for")
        .expect("the tool");
    let error = tool
        .execute(&ctx, json!({ "module": "s3bucket", "version": "0.40" }))
        .await
        .expect_err("refuses");
    assert!(error.to_string().contains("1.0.0-dev"), "{error}");
}

#[tokio::test]
async fn a_module_can_be_named_the_way_a_listing_shows_it() {
    // A listing shows the display name, so a caller passes that; the API knows only the id.
    let endpoint = catalog_server().await;
    let draft = Draft::new(
        vec![DraftFile::new("main.tf", "")],
        ComposeConfig::default(),
    );
    let ctx = ToolContext::new(ApiClient::new(&endpoint, "test-token").expect("client"))
        .with_draft(draft.clone())
        .with_track("dev");

    let out = call(&ctx, "add_module_for", json!({ "module": "S3Bucket" })).await;
    assert!(out.contains("s3bucket"), "{out}");
    assert!(
        draft
            .file("main.tf")
            .unwrap()
            .contains("module \"s3bucket\""),
        "{}",
        draft.file("main.tf").unwrap()
    );

    // A name nothing is published under is refused, listing what the catalog has.
    let tools = infraweave_tools::authoring_tools();
    let tool = tools
        .iter()
        .find(|tool| tool.def().name == "add_module_for")
        .expect("the tool");
    let error = tool
        .execute(&ctx, json!({ "module": "PostgresCluster" }))
        .await
        .expect_err("refuses");
    assert!(error.to_string().contains("`s3bucket`"), "{error}");
}

#[tokio::test]
async fn describing_a_module_accepts_the_displayed_name_too() {
    let endpoint = catalog_server().await;
    let ctx = ToolContext::new(ApiClient::new(&endpoint, "test-token").expect("client"))
        .with_track("dev");

    let tools = infraweave_tools::registry();
    let describe = tools
        .iter()
        .find(|tool| tool.def().name == "describe_module")
        .expect("the tool");

    let out = describe
        .execute(&ctx, json!({ "module": "S3Bucket", "track": "dev" }))
        .await
        .expect("describes");
    assert!(out.contains("s3bucket"), "{out}");
    assert!(out.contains("bucket_name"), "{out}");
}

#[tokio::test]
async fn a_valid_module_is_still_told_what_it_is_missing() {
    // Valid but unconnected: two names asked for, nothing wired together or handed back.
    let endpoint = solution_catalog().await;
    let draft = Draft::new(
        vec![DraftFile::new("main.tf", "")],
        ComposeConfig::with_registry_hosts(["registry.test"]),
    );
    let ctx = ToolContext::new(ApiClient::new(&endpoint, "test-token").expect("client"))
        .with_draft(draft.clone())
        .with_track("dev");

    call(
        &ctx,
        "add_module_for",
        json!({ "what": "static web host", "module": "s3bucket" }),
    )
    .await;
    let added = call(&ctx, "add_module_for", json!({ "what": "dns record" })).await;

    assert!(
        added.contains("No problems") || added.contains("problem"),
        "the verdict is still there: {added}"
    );
    assert!(
        added.contains("[module.s3bucket.website_endpoint]"),
        "the argument that takes a list of addresses is offered the address, \
         brackets included: {added}"
    );
    assert!(
        added.contains("consolidate_inputs"),
        "two names are one question, and the tool that makes them one is named: {added}"
    );
    assert!(
        added.contains("declare_output"),
        "and what the deployer would want back is named: {added}"
    );
    assert!(
        added.contains("website_endpoint"),
        "the endpoint is the point of a web host: {added}"
    );
}

#[tokio::test]
async fn many_names_become_one_input_and_a_prefix() {
    let endpoint = solution_catalog().await;
    let draft = Draft::new(
        vec![DraftFile::new("main.tf", "")],
        ComposeConfig::with_registry_hosts(["registry.test"]),
    );
    let ctx = ToolContext::new(ApiClient::new(&endpoint, "test-token").expect("client"))
        .with_draft(draft.clone())
        .with_track("dev");

    call(&ctx, "add_module_for", json!({ "module": "s3bucket" })).await;
    call(&ctx, "add_module_for", json!({ "module": "route53record" })).await;

    let collapsed = call(&ctx, "consolidate_inputs", json!({})).await;
    assert!(
        collapsed.contains("var.name") && collapsed.contains("local.prefix"),
        "what replaced them is said plainly: {collapsed}"
    );

    let files: HashMap<String, String> = draft
        .files()
        .into_iter()
        .map(|file| (file.name, file.contents))
        .collect();

    let variables = files.get("variables.tf").expect("variables.tf");
    assert!(
        variables.contains("variable \"name\""),
        "one input takes the place of the two: {variables}"
    );
    assert!(
        !variables.contains("bucket_name") && !variables.contains("zone_name"),
        "and the two are gone rather than left beside it: {variables}"
    );

    let locals = files.get("locals.tf").expect("locals.tf");
    assert!(
        locals.contains("prefix") && locals.contains("var.name"),
        "the shape lives in one place: {locals}"
    );

    let main = files.get("main.tf").expect("main.tf");
    assert!(
        main.contains("${local.prefix}-bucket") && main.contains("${local.prefix}-zone"),
        "and each module now derives its own name: {main}"
    );

    let validated = call(&ctx, "validate_module_draft", json!({})).await;
    assert!(
        !validated.contains("blocking)"),
        "collapsing inputs must not break the module:\n{validated}"
    );
}

#[tokio::test]
async fn there_is_nothing_to_collapse_in_a_module_with_one_name() {
    let endpoint = solution_catalog().await;
    let draft = Draft::new(
        vec![DraftFile::new("main.tf", "")],
        ComposeConfig::with_registry_hosts(["registry.test"]),
    );
    let ctx = ToolContext::new(ApiClient::new(&endpoint, "test-token").expect("client"))
        .with_draft(draft.clone())
        .with_track("dev");

    call(&ctx, "add_module_for", json!({ "module": "s3bucket" })).await;

    let out = call(&ctx, "consolidate_inputs", json!({})).await;
    assert!(
        out.contains("Nothing to collapse"),
        "one name is not a problem to solve: {out}"
    );
    let main = draft.file("main.tf").expect("main.tf");
    assert!(
        main.contains("var.bucket_name"),
        "and nothing was rewritten on the way to saying so: {main}"
    );
}

#[tokio::test]
async fn a_composition_gets_a_module_manifest_that_publishing_would_accept() {
    let endpoint = solution_catalog().await;
    let draft = Draft::new(
        vec![DraftFile::new("main.tf", "")],
        ComposeConfig::with_registry_hosts(["registry.test"]),
    );
    let ctx = ToolContext::new(ApiClient::new(&endpoint, "test-token").expect("client"))
        .with_draft(draft.clone())
        .with_track("dev");

    let added = call(&ctx, "add_module_for", json!({ "module": "s3bucket" })).await;
    assert!(
        added.contains("write_module_manifest"),
        "an unpublishable module is told how to become publishable: {added}"
    );
    assert!(
        added.contains("No problems"),
        "and a missing manifest is advice, not a problem with the module: {added}"
    );

    let written = call(
        &ctx,
        "write_module_manifest",
        json!({
            "name": "static site",
            "description": "A bucket for a static site.",
            "reference": "https://example.com/static-site",
            "version": "0.1.0-dev",
            "examples": [{
                "name": "blog",
                "description": "A blog.",
                // Named as the module's own variables are.
                "variables": { "bucket_name": "blog-bucket" }
            }]
        }),
    )
    .await;
    assert!(written.contains("module.yaml"), "{written}");

    assert!(
        draft.file("stack.yaml").is_none(),
        "calling published modules makes it no less a module"
    );
    let manifest = draft.file("module.yaml").expect("module.yaml was written");
    assert!(manifest.contains("kind: Module"), "{manifest}");
    assert!(manifest.contains("moduleName: StaticSite"), "{manifest}");
    assert!(manifest.contains("name: staticsite"), "{manifest}");
    assert!(
        manifest.contains("- name: aws-6"),
        "it configures the providers of the modules it calls: {manifest}"
    );

    let validated = call(&ctx, "validate_module_draft", json!({})).await;
    assert!(
        !validated.contains("manifest-"),
        "the written manifest satisfies every rule publishing checks:\n{validated}"
    );
}

#[tokio::test]
async fn a_converted_stack_keeps_its_stack_manifest() {
    let endpoint = solution_catalog().await;
    // What converting a claims stack leaves: its stack.yaml beside the OpenTofu.
    let draft = Draft::new(
        vec![
            DraftFile::new("main.tf", ""),
            DraftFile::new(
                "stack.yaml",
                "apiVersion: infraweave.io/v1\nkind: Stack\nmetadata:\n  name: site\nspec:\n  \
                 stackName: Site\n  interface: modules\n  description: Written as claims.\n  \
                 reference: https://example.com\n",
            ),
        ],
        ComposeConfig::with_registry_hosts(["registry.test"]),
    );
    let ctx = ToolContext::new(ApiClient::new(&endpoint, "test-token").expect("client"))
        .with_draft(draft.clone())
        .with_track("dev");

    call(&ctx, "add_module_for", json!({ "module": "s3bucket" })).await;
    let written = call(&ctx, "write_module_manifest", json!({})).await;
    assert!(written.contains("stack.yaml"), "{written}");

    assert!(
        draft.file("module.yaml").is_none(),
        "it is not turned into a module"
    );
    let manifest = draft.file("stack.yaml").expect("stack.yaml");
    assert!(manifest.contains("stackName: Site"), "{manifest}");
    assert!(
        manifest.contains("interface: modules"),
        "and keeps the interface its claims had: {manifest}"
    );
    assert!(manifest.contains("Written as claims."), "{manifest}");
    assert!(
        !manifest.contains("providers"),
        "a stack takes its providers from its modules: {manifest}"
    );
}

#[tokio::test]
async fn a_module_published_to_an_oci_registry_is_called_by_its_package() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("binds");
    let addr = listener.local_addr().expect("has an address");
    let source = "oci://ghcr.io/acme/modules/s3bucket?tag=1.0.0-dev";
    let bucket = env_defs::ModuleResp {
        track: "dev".to_string(),
        version: "1.0.0-dev".to_string(),
        module: "s3bucket".to_string(),
        module_name: "S3Bucket".to_string(),
        module_type: "module".to_string(),
        tf_variables: vec![env_defs::TfVariable {
            name: "bucket_name".to_string(),
            _type: json!("string"),
            default: None,
            description: String::new(),
            nullable: false,
            sensitive: false,
        }],
        package: Some(env_defs::ModulePackage {
            source: source.to_string(),
            digest: format!("sha256:{}", "a".repeat(64)),
        }),
        ..Default::default()
    };
    let endpoint = serve(listener, addr, vec![bucket]);
    let draft = Draft::new(
        vec![DraftFile::new("main.tf", "")],
        ComposeConfig::with_registry_hosts(["registry.test"]),
    );
    let ctx = ToolContext::new(ApiClient::new(&endpoint, "test-token").expect("client"))
        .with_draft(draft.clone())
        .with_track("dev");

    let added = call(&ctx, "add_module_for", json!({ "module": "s3bucket" })).await;
    let main = draft.file("main.tf").expect("main.tf");
    assert!(main.contains(&format!("source = \"{source}\"")), "{main}");
    assert!(!main.contains("version"), "the tag is the version: {main}");

    // Resolved like any published module, so its inputs are wired.
    assert!(main.contains("bucket_name = var.bucket_name"), "{main}");
    assert!(added.contains("No problems"), "{added}");
}
