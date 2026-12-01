//! Publishing stacks written in OpenTofu rather than as YAML claims. The artifact has the same
//! shape as a claims stack's, so nothing downstream can tell the two apart. Parsing and composing
//! live in `stack-compose`, which does no I/O so the web UI runs the same code.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use env_defs::{
    CloudProvider, ModuleManifest, ModuleResp, ModuleStackData, Provider, ProviderResp,
    StackModule, TfOutput, TfVariable,
};
use env_utils::{
    clean_root, get_providers_from_lockfile, get_timestamp, read_tf_from_zip,
    run_terraform_provider_lock, tempdir,
};
use log::info;
use stack_compose::{
    compose_with, version, AuthoringMode, ComposeConfig, Composition, ExposedInput, ModuleKind,
    ModuleSource, ModuleVariable, OutputDetail, ParsedStack, ResolvedModule, ReturnedOutput,
    SourceFile, StackInterface, REGISTRY_HOSTS_ENV,
};

use crate::logic::api_infra::{get_default_cpu, get_default_memory};
use crate::logic::api_module::verify_stored_zip;
use crate::logic::api_stack::{
    collect_required_providers, get_stack_manifest, validate_stack_kind, validate_stack_name,
};
use crate::logic::tf_provider_mgmt::TfProviderMgmt;
use crate::{errors::ModuleError, interface::GenericCloudHandler};

/// Any claim makes it a claims stack, even next to hand-written `.tf`; only `.tf` with no claims
/// at all is OpenTofu.
pub fn detect_authoring_mode(manifest_path: &Path) -> Result<(AuthoringMode, String), ModuleError> {
    let claims = env_utils::read_stack_directory(manifest_path).map_err(|e| {
        ModuleError::ValidationError(format!("Failed to read stack directory: {e}"))
    })?;
    let tf_files = env_utils::read_tf_files(manifest_path)
        .map_err(|e| ModuleError::ValidationError(format!("Failed to read OpenTofu files: {e}")))?;

    match (claims.is_empty(), tf_files.is_empty()) {
        (false, _) => Ok((
            AuthoringMode::Claims,
            format!("{} claim manifest(s)", claims.len()),
        )),
        (true, false) => Ok((
            AuthoringMode::OpenTofu,
            format!("{} OpenTofu file(s), no claims", tf_files.len()),
        )),
        (true, true) => Err(ModuleError::ValidationError(format!(
            "The stack at {} contains neither claim manifests nor OpenTofu files. \
             A stack must either declare deployment claims (*.yaml) or call published \
             modules from OpenTofu (*.tf).",
            manifest_path.display()
        ))),
    }
}

pub fn compose_config() -> ComposeConfig {
    let hosts = std::env::var(REGISTRY_HOSTS_ENV).unwrap_or_default();
    ComposeConfig::with_registry_hosts(
        hosts
            .split(',')
            .map(str::trim)
            .filter(|host| !host.is_empty())
            .map(str::to_string),
    )
}

pub fn parse_stack_directory(manifest_path: &Path) -> Result<ParsedStack, ModuleError> {
    let files: Vec<SourceFile> = env_utils::read_tf_files(manifest_path)
        .map_err(|e| ModuleError::ValidationError(format!("Failed to read OpenTofu files: {e}")))?
        .into_iter()
        .map(|(name, contents)| SourceFile::new(name, contents))
        .collect();

    stack_compose::parse_stack(&files, &compose_config())
        .map_err(|e| ModuleError::HclStackParseError(e.to_string()))
}

pub struct ResolvedCall {
    pub resolved: ResolvedModule,
    /// The full catalog entry, needed to download the code and record
    /// `stack_data`.
    pub module: ModuleResp,
}

/// Resolves every InfraWeave module call in the stack against the catalog.
///
/// Calls are resolved one at a time rather than concurrently: a stack has a
/// handful of modules, and resolving in declaration order means the first error
/// a user sees is the first problem in their file.
pub async fn resolve_stack_modules(
    handler: &GenericCloudHandler,
    parsed: &ParsedStack,
) -> Result<BTreeMap<String, ResolvedCall>, ModuleError> {
    let mut resolved = BTreeMap::new();

    for call in &parsed.module_calls {
        if let ModuleSource::Oci(source) = &call.source {
            // Left unresolved, the runner would pull it at deploy time.
            return Err(ModuleError::ValidationError(format!(
                "module \"{}\" calls {}: publishing stacks with OCI sources is not supported yet",
                call.name, source.raw
            )));
        }
        let ModuleSource::InfraWeave(source) = &call.source else {
            continue;
        };
        let constraint = call.version_constraint().ok_or_else(|| {
            ModuleError::ValidationError(format!(
                "module \"{}\" has no version to resolve",
                call.name
            ))
        })?;

        // The shorthand names a track; a registry address leaves it to the
        // version, so ask the call rather than the source.
        let module = resolve_one(handler, &source.module, &call.track(), constraint).await?;
        resolved.insert(
            call.name.clone(),
            ResolvedCall {
                resolved: to_resolved_module(&module),
                module,
            },
        );
    }

    Ok(resolved)
}

async fn resolve_one(
    handler: &GenericCloudHandler,
    module: &str,
    track: &str,
    constraint: &str,
) -> Result<ModuleResp, ModuleError> {
    // An exact pin is fetched directly; the HTTP API cannot list versions.
    if let Some(pin) = version::exact_pin_for_track(constraint, track) {
        return fetch_version(handler, module, track, &pin)
            .await?
            .ok_or(ModuleError::ModuleVersionNotFound(pin, module.to_string()));
    }

    if http_client::is_http_mode_enabled() {
        return Err(ModuleError::ValidationError(format!(
            "module \"{module}\" uses the version constraint \"{constraint}\", but resolving a \
             constraint requires listing published versions, which is not available over the \
             HTTP API. Pin an exact version instead, e.g. version = \"1.2.3\"."
        )));
    }

    let available = handler
        .get_all_module_versions(module, track)
        .await
        .map_err(|e| {
            ModuleError::ValidationError(format!(
                "Failed to list versions of module \"{module}\" on track \"{track}\": {e}"
            ))
        })?;

    let versions: Vec<String> = available.iter().map(|m| m.version.clone()).collect();
    let selected = version::select(constraint, &versions).map_err(|e| {
        ModuleError::ValidationError(format!("module \"{module}\" on track \"{track}\": {e}"))
    })?;

    available
        .into_iter()
        .find(|m| m.version == selected)
        .ok_or(ModuleError::ModuleVersionNotFound(
            selected,
            module.to_string(),
        ))
}

async fn fetch_version(
    handler: &GenericCloudHandler,
    module: &str,
    track: &str,
    version: &str,
) -> Result<Option<ModuleResp>, ModuleError> {
    let result = if http_client::is_http_mode_enabled() {
        match http_client::http_get_module_version(track, module, version).await {
            Ok(module) => Ok(Some(module)),
            Err(e) if http_client::is_not_found_error(&e) => Ok(None),
            Err(e) => Err(e),
        }
    } else {
        handler.get_module_version(module, track, version).await
    };

    result.map_err(|e| {
        ModuleError::ValidationError(format!(
            "Failed to look up module \"{module}\" version \"{version}\" on track \"{track}\": {e}"
        ))
    })
}

/// Kept explicit so `stack-compose` stays free of `env_defs` and compiles to wasm.
pub fn to_resolved_module(module: &ModuleResp) -> ResolvedModule {
    ResolvedModule {
        // Where the module's zip holds it; a build names that directory, not the version.
        vendor_path: Some(format!("./{}", module.module_path())),
        kind: if module.module_type == "stack" {
            ModuleKind::Stack
        } else {
            ModuleKind::Module
        },
        environment_variables: module.tf_extra_environment_variables.clone(),
        module: module.module.clone(),
        module_name: module.module_name.clone(),
        track: module.track.clone(),
        version: module.version.clone(),
        variables: module
            .tf_variables
            .iter()
            .map(|variable| ModuleVariable {
                name: variable.name.clone(),
                required: variable.required(),
                variable_type: variable._type.as_str().map(str::to_string),
                default: variable.default.clone(),
                nullable: variable.nullable,
                sensitive: variable.sensitive,
                description: variable.description.clone(),
            })
            .collect(),
        outputs: module.tf_outputs.iter().map(|o| o.name.clone()).collect(),
        output_details: module
            .tf_outputs
            .iter()
            .map(|output| {
                (
                    output.name.clone(),
                    OutputDetail {
                        description: output.description.clone(),
                        sensitive: output.sensitive,
                    },
                )
            })
            .collect(),
        providers: module
            .manifest
            .spec
            .providers
            .iter()
            .map(|p| p.name.clone())
            .collect(),
    }
}

pub struct ComposedStack {
    pub parsed: ParsedStack,
    pub composition: Composition,
    /// Keyed by block label.
    pub calls: BTreeMap<String, ResolvedCall>,
}

impl ComposedStack {
    /// The catalog entries backing this stack, in a stable order.
    pub fn modules(&self) -> Vec<&ModuleResp> {
        self.calls.values().map(|call| &call.module).collect()
    }
}

pub async fn compose_stack_directory(
    handler: &GenericCloudHandler,
    manifest_path: &Path,
) -> Result<ComposedStack, ModuleError> {
    let parsed = parse_stack_directory(manifest_path)?;
    let calls = resolve_stack_modules(handler, &parsed).await?;

    let resolved: BTreeMap<String, ResolvedModule> = calls
        .iter()
        .map(|(name, call)| (name.clone(), call.resolved.clone()))
        .collect();

    let interface = stack_interface_of(manifest_path)?;
    let composition = compose_with(&parsed, &resolved, interface)
        .map_err(|e| ModuleError::HclStackParseError(e.to_string()))?;

    for diagnostic in &composition.diagnostics {
        if diagnostic.severity == stack_compose::Severity::Warning {
            log::warn!("[{}] {}", diagnostic.code, diagnostic.message);
        }
    }

    if composition.has_errors() {
        return Err(ModuleError::HclStackInvalid(composition.error_report()));
    }

    let count = |kind| {
        composition
            .graph
            .nodes
            .iter()
            .filter(|n| n.kind == kind)
            .count()
    };
    info!(
        "Composed stack: {} module call(s), {} variable(s), {} output(s)",
        count(stack_compose::NodeKind::Module),
        count(stack_compose::NodeKind::Variable),
        count(stack_compose::NodeKind::Output),
    );

    Ok(ComposedStack {
        parsed,
        composition,
        calls,
    })
}

/// Publishing OpenTofu would silently ignore what only a claims stack reads.
fn refuse_claims_only_sections(manifest_path: &Path) -> Result<(), ModuleError> {
    let manifest = std::fs::read_to_string(manifest_path.join("stack.yaml")).unwrap_or_default();
    let misplaced = stack_compose::claims_only_sections(&manifest);
    if misplaced.is_empty() {
        return Ok(());
    }
    Err(ModuleError::ValidationError(
        misplaced
            .into_iter()
            .map(|(_, message)| message)
            .collect::<Vec<_>>()
            .join("\n"),
    ))
}

fn stack_interface_of(manifest_path: &Path) -> Result<StackInterface, ModuleError> {
    match std::fs::read_to_string(manifest_path.join("stack.yaml")) {
        Ok(manifest) => {
            stack_compose::declared_interface(&manifest).map_err(ModuleError::ValidationError)
        }
        Err(_) => Ok(StackInterface::default()),
    }
}

fn exposed_variable(input: &ExposedInput) -> TfVariable {
    TfVariable {
        name: input.variable.clone(),
        _type: serde_json::Value::String(input.variable_type.clone()),
        default: input.default.clone(),
        description: input.description.clone(),
        nullable: input.nullable,
        sensitive: input.sensitive,
    }
}

fn returned_output(output: &ReturnedOutput) -> TfOutput {
    TfOutput {
        name: output.name.clone(),
        value: format!("module.{}.{}", output.call, output.output),
        description: output.description.clone(),
        sensitive: output.sensitive,
    }
}

/// Mirrors the claims path's `build_stack` step for step and produces an artifact of the same
/// shape, unversioned until `publish_stack`; only the root module differs: the user's own HCL
/// with module sources rewritten.
pub async fn build_stack_hcl(
    handler: &GenericCloudHandler,
    manifest_path: &str,
    generate_sbom: bool,
    output_path: Option<String>,
) -> Result<(ModuleResp, Vec<u8>), ModuleError> {
    let stack_manifest = get_stack_manifest(manifest_path);
    validate_stack_name(&stack_manifest)?;
    validate_stack_kind(&stack_manifest)?;
    refuse_claims_only_sections(Path::new(manifest_path))?;

    let composed = compose_stack_directory(handler, Path::new(manifest_path)).await?;

    let mut stack_providers = fetch_providers(handler, &composed.composition.providers).await?;
    // A provider variable that a stack local replaces is not an input.
    let overrides = local_overrides(&composed.parsed);
    for provider in &mut stack_providers {
        provider
            .tf_variables
            .retain(|variable| !overrides.contains_key(&env_utils::to_camel_case(&variable.name)));
    }

    let temp = tempdir().map_err(|e| ModuleError::ZipError(e.to_string()))?;
    let output_dir = output_path.map(std::path::PathBuf::from);
    let build_dir = match &output_dir {
        Some(dir) => {
            std::fs::create_dir_all(dir).map_err(|e| {
                ModuleError::ZipError(format!("Failed to create {}: {e}", dir.display()))
            })?;
            dir.as_path()
        }
        None => temp.path(),
    };

    let mut tf_provider_mgmt = TfProviderMgmt::new();
    merge_provider_blocks(handler, &stack_providers, &overrides, &mut tf_provider_mgmt).await?;

    vendor_modules(handler, composed.modules(), build_dir).await?;
    copy_stack_assets(Path::new(manifest_path), build_dir, &composed)?;

    let (merged_blocks, root_blocks) = split_root_body(&composed.composition.root_body);
    // Providers are passed explicitly, as the claims path does: a module written for an aliased
    // provider such as `aws.us-east-1` finds it no other way.
    let root_blocks: Vec<hcl::Block> = root_blocks
        .into_iter()
        .map(|block| pass_providers(block, &composed.calls))
        .collect();
    for block in &merged_blocks {
        tf_provider_mgmt.add_block(block);
    }

    let providers_tf = hcl::format::to_string(&tf_provider_mgmt.build())
        .map_err(|e| ModuleError::ValidationError(format!("Failed to render providers.tf: {e}")))?;
    let main_tf = hcl::format::to_string(&hcl::Body::builder().add_blocks(root_blocks).build())
        .map_err(|e| ModuleError::ValidationError(format!("Failed to render main.tf: {e}")))?;

    info!("Root provider setup:\n{providers_tf}");
    info!("Root module:\n{main_tf}");

    std::fs::write(build_dir.join("providers.tf"), &providers_tf)
        .map_err(|e| ModuleError::ZipError(format!("Failed to write providers.tf: {e}")))?;
    std::fs::write(build_dir.join("main.tf"), &main_tf)
        .map_err(|e| ModuleError::ZipError(format!("Failed to write main.tf: {e}")))?;

    let lock_result = run_terraform_provider_lock(build_dir, generate_sbom)
        .await
        .map_err(|e| ModuleError::ValidationError(format!("Failed to lock providers: {e}")))?;
    let lock_file = lock_result.lockfile;
    std::fs::write(build_dir.join(".terraform.lock.hcl"), &lock_file)
        .map_err(|e| ModuleError::ZipError(format!("Failed to write lock file: {e}")))?;
    if let Some(sbom) = &lock_result.sbom {
        std::fs::write("providers-sbom.json", sbom)
            .map_err(|e| ModuleError::ZipError(format!("Failed to write SBOM file: {e}")))?;
        println!("Generated providers SBOM: providers-sbom.json");
    }

    let (mut tf_variables, tf_extra_environment_variables) = stack_variables(&composed.parsed)?;
    let mut tf_outputs = stack_outputs(&composed.parsed)?;
    // With `interface: modules`, exposed module inputs and outputs are part of the interface.
    tf_variables.extend(
        composed
            .composition
            .exposed_inputs
            .iter()
            .map(exposed_variable),
    );
    tf_outputs.extend(
        composed
            .composition
            .returned_outputs
            .iter()
            .map(returned_output),
    );

    // Provider inputs are part of a stack's surface too, so examples may set them.
    let provider_variables: Vec<TfVariable> = stack_providers
        .iter()
        .flat_map(|p| p.tf_variables.clone())
        .collect();
    // Examples are written as claims: camelCase, with a call's inputs grouped under the call.
    let example_variables: Vec<stack_compose::manifest::ExampleVariable> = tf_variables
        .iter()
        .chain(provider_variables.iter())
        .map(|variable| stack_compose::manifest::ExampleVariable {
            name: variable.name.clone(),
            required: (variable.default.is_none()
                || variable.default == Some(serde_json::Value::Null))
                && !variable.nullable,
        })
        .collect();
    for example in stack_manifest.spec.examples.iter().flatten() {
        stack_compose::manifest::check_stack_example(
            &example_variables,
            &BTreeSet::new(),
            &example.variables,
        )
        .map_err(ModuleError::InvalidExampleVariable)?;
    }

    let providers: Vec<Provider> = stack_providers
        .iter()
        .map(|p| Provider {
            name: p.name.clone(),
        })
        .collect();
    let cpu = stack_manifest
        .spec
        .cpu
        .clone()
        .unwrap_or_else(get_default_cpu);
    let memory = stack_manifest
        .spec
        .memory
        .clone()
        .unwrap_or_else(get_default_memory);

    let identifier = uuid::Uuid::now_v7().as_simple().to_string();
    let infraweave_version =
        std::env::var("VERSION").unwrap_or_else(|_| env!("CARGO_PKG_VERSION").to_string());

    let module = ModuleResp {
        track: "".to_string(),
        track_version: "".to_string(),
        version: "".to_string(),
        timestamp: get_timestamp(),
        module: stack_manifest.metadata.name.clone(),
        module_name: stack_manifest.spec.stack_name.clone(),
        module_type: "stack".to_string(),
        description: stack_manifest.spec.description.clone(),
        reference: stack_manifest.spec.reference.clone(),
        manifest: ModuleManifest {
            metadata: env_defs::Metadata {
                name: stack_manifest.metadata.name.clone(),
            },
            api_version: stack_manifest.api_version.clone(),
            kind: stack_manifest.kind.clone(),
            spec: env_defs::ModuleSpec {
                module_name: stack_manifest.spec.stack_name.clone(),
                version: stack_manifest.spec.version.clone(),
                description: stack_manifest.spec.description.clone(),
                reference: stack_manifest.spec.reference.clone(),
                examples: stack_manifest.spec.examples.clone(),
                cpu: Some(cpu.clone()),
                memory: Some(memory.clone()),
                providers,
            },
        },
        tf_variables,
        tf_outputs,
        tf_required_providers: collect_required_providers(&tf_provider_mgmt),
        tf_lock_providers: get_providers_from_lockfile(&lock_file)
            .map_err(|e| ModuleError::ValidationError(e.to_string()))?,
        tf_extra_environment_variables,
        s3_key: format!(
            "{}/{}-{}-IW{}.zip",
            stack_manifest.metadata.name,
            stack_manifest.metadata.name,
            identifier,
            infraweave_version
        ), // replaced by the content-addressed key when stored, see `content_addressed`
        oci_artifact_set: None,
        stack_data: Some(ModuleStackData {
            modules: composed
                .modules()
                .iter()
                .map(|m| StackModule {
                    module: m.module.clone(),
                    version: m.version.clone(),
                    track: m.track.clone(),
                    s3_key: m.s3_key.clone(),
                })
                .collect(),
        }),
        version_diff: None,
        cpu,
        memory,
        tf_providers: stack_providers,
        deprecated: false,
        deprecated_message: None,
        ..Default::default()
    };

    let stack_zip =
        env_utils::get_zip_file(build_dir, &Path::new(manifest_path).join("stack.yaml"))
            .await
            .map_err(|e| ModuleError::ZipError(e.to_string()))?;

    Ok((module, stack_zip))
}

async fn fetch_providers(
    handler: &GenericCloudHandler,
    names: &[String],
) -> Result<Vec<ProviderResp>, ModuleError> {
    let mut providers = Vec::with_capacity(names.len());
    for name in names {
        info!("Querying version for provider {name}");
        match handler.get_latest_provider_version(name).await {
            Ok(Some(provider)) => providers.push(provider),
            Ok(None) => {
                return Err(ModuleError::ValidationError(format!(
                    "No published version exists for provider \"{name}\""
                )))
            }
            Err(e) => {
                return Err(ModuleError::ValidationError(format!(
                    "Failed to query the catalog for provider \"{name}\": {e}"
                )))
            }
        }
    }
    Ok(providers)
}

/// A stack local named like a provider's local replaces its value and drops the provider variable
/// of that name, as the claims path does with `stack.yaml` locals, so both publish the same root.
async fn merge_provider_blocks(
    handler: &GenericCloudHandler,
    providers: &[ProviderResp],
    overrides: &BTreeMap<String, hcl::Expression>,
    tf_provider_mgmt: &mut TfProviderMgmt,
) -> Result<(), ModuleError> {
    for provider in providers {
        let zip = download_from_modules(handler, &provider.s3_key).await?;
        let contents = read_tf_from_zip(&zip).map_err(|e| {
            ModuleError::ValidationError(format!(
                "Failed to read OpenTofu from provider {}@{}: {e}",
                provider.name, provider.version
            ))
        })?;
        let body = hcl::parse(&contents).map_err(|e| {
            ModuleError::ValidationError(format!(
                "Failed to parse OpenTofu from provider {}@{}: {e}",
                provider.name, provider.version
            ))
        })?;
        for block in body.blocks() {
            merge_provider_block(block, overrides, tf_provider_mgmt);
        }
    }
    Ok(())
}

/// Keyed by camelCase name, the spelling `stack.yaml` locals are matched against providers by.
fn local_overrides(parsed: &ParsedStack) -> BTreeMap<String, hcl::Expression> {
    parsed
        .locals
        .iter()
        .map(|local| (env_utils::to_camel_case(&local.name), local.expr.clone()))
        .collect()
}

fn merge_provider_block(
    block: &hcl::Block,
    overrides: &BTreeMap<String, hcl::Expression>,
    tf_provider_mgmt: &mut TfProviderMgmt,
) {
    match block.identifier() {
        "variable" => {
            let label = block
                .labels()
                .first()
                .map(|label| label.as_str().to_string());
            match label {
                Some(name) if overrides.contains_key(&env_utils::to_camel_case(&name)) => {
                    info!("Provider variable {name} is set by the stack's own local instead");
                }
                _ => tf_provider_mgmt.add_block(block),
            }
        }
        "locals" => {
            let mut block = block.clone();
            for attribute in block.body.attributes_mut() {
                if let Some(value) = overrides.get(&env_utils::to_camel_case(attribute.key())) {
                    attribute.expr = value.clone();
                }
            }
            tf_provider_mgmt.add_block(&block);
        }
        _ => tf_provider_mgmt.add_block(block),
    }
}

fn pass_providers(block: hcl::Block, calls: &BTreeMap<String, ResolvedCall>) -> hcl::Block {
    if block.identifier() != "module" {
        return block;
    }
    let Some(call) = block
        .labels()
        .first()
        .and_then(|label| calls.get(label.as_str()))
    else {
        return block;
    };
    let passes_its_own = block
        .body()
        .attributes()
        .any(|attribute| attribute.key() == "providers");
    // A nested stack has no configuration of its own to receive, and one with an
    // aliased provider is refused when it is vendored.
    if call.module.module_type == "stack" || call.module.tf_providers.is_empty() || passes_its_own {
        return block;
    }
    let mut builder =
        hcl::Block::builder(block.identifier.clone()).add_labels(block.labels.clone());
    for structure in block.body().iter() {
        builder = builder.add_structure(structure.clone());
    }
    builder
        .add_attribute(hcl::Attribute::new(
            "providers",
            hcl::Expression::Object(hcl::Object::from(crate::logic::tf_root_module::providers(
                &call.module.tf_providers,
            ))),
        ))
        .build()
}

async fn vendor_modules(
    handler: &GenericCloudHandler,
    modules: Vec<&ModuleResp>,
    build_dir: &Path,
) -> Result<(), ModuleError> {
    for module in modules {
        info!("Vendoring {}@{}", module.module, module.version);
        let zip = if http_client::is_http_mode_enabled() {
            http_client::http_download_module_zip(&module.track, &module.module, &module.version)
                .await
                .map_err(|e| {
                    ModuleError::ValidationError(format!(
                        "Failed to download module {}@{}: {e}",
                        module.module, module.version
                    ))
                })?
        } else {
            download_from_modules(handler, &module.s3_key).await?
        };
        verify_stored_zip(module, &zip).map_err(|e| ModuleError::ValidationError(e.to_string()))?;

        if module.module_type == "stack" {
            vendor_nested_stack(&zip, module, build_dir)?;
        } else {
            // The zip holds the child module beside a standalone root, which is dropped.
            env_utils::unzip_vec_to(&zip, build_dir).map_err(|e| {
                ModuleError::ZipError(format!(
                    "Failed to unpack module {}@{}: {e}",
                    module.module, module.version
                ))
            })?;
            clean_root(build_dir).map_err(|e| {
                ModuleError::ZipError(format!("Failed to clean vendored root files: {e}"))
            })?;
        }
    }
    Ok(())
}

/// Nests a stack in its own directory without its `provider` blocks: provider configuration in a
/// child module is deprecated in OpenTofu and breaks inheritance.
fn vendor_nested_stack(
    zip: &[u8],
    stack: &ModuleResp,
    build_dir: &Path,
) -> Result<(), ModuleError> {
    let target = build_dir.join(stack.module_path());
    env_utils::unzip_vec_to(zip, &target).map_err(|e| {
        ModuleError::ZipError(format!(
            "Failed to unpack stack {}@{}: {e}",
            stack.module, stack.version
        ))
    })?;

    // Only a root module's lock file counts; the outer stack locks for everything.
    let _ = std::fs::remove_file(target.join(".terraform.lock.hcl"));

    strip_provider_configuration(&target, stack)
}

fn strip_provider_configuration(dir: &Path, stack: &ModuleResp) -> Result<(), ModuleError> {
    for (name, contents) in env_utils::read_tf_files(dir)
        .map_err(|e| ModuleError::ZipError(format!("Failed to read nested stack OpenTofu: {e}")))?
    {
        let body = hcl::parse(&contents).map_err(|e| {
            ModuleError::ValidationError(format!(
                "Failed to parse {name} from stack {}@{}: {e}",
                stack.module, stack.version
            ))
        })?;

        let mut kept = Vec::new();
        let mut removed = 0;
        for structure in body.iter() {
            if let hcl::Structure::Block(block) = structure {
                if block.identifier() == "provider" {
                    // Removing an aliased configuration would leave the stack's references
                    // to it (`providers = { aws = aws.eu }`) dangling.
                    if block.body().attributes().any(|a| a.key() == "alias") {
                        return Err(ModuleError::ValidationError(format!(
                            "Stack {}@{} configures an aliased provider, which cannot be used \
                             from another stack: a child module inherits only the default \
                             provider configuration. Publish the stack with an unaliased \
                             provider, or call its modules directly instead of nesting it.",
                            stack.module, stack.version
                        )));
                    }
                    removed += 1;
                    continue;
                }
            }
            kept.push(structure.clone());
        }

        if removed == 0 {
            continue;
        }

        let rewritten = hcl::format::to_string(&hcl::Body::builder().add_structures(kept).build())
            .map_err(|e| ModuleError::ValidationError(format!("Failed to rewrite {name}: {e}")))?;
        std::fs::write(dir.join(&name), rewritten)
            .map_err(|e| ModuleError::ZipError(format!("Failed to write {name}: {e}")))?;
        info!(
            "Removed {removed} provider block(s) from nested stack {}@{} ({name})",
            stack.module, stack.version
        );
    }

    Ok(())
}

/// Copies what the stack reads by relative path (`./helper`, `file(...)`) into the build directory.
/// Root-level `.tf` stays behind, since the composed `main.tf` already holds it. Runs after
/// vendoring, because [`clean_root`] deletes root-level files.
fn copy_stack_assets(
    manifest_path: &Path,
    build_dir: &Path,
    composed: &ComposedStack,
) -> Result<(), ModuleError> {
    let vendored: BTreeSet<String> = composed
        .calls
        .values()
        .map(|call| {
            call.resolved
                .vendor_dir()
                .trim_start_matches("./")
                .to_string()
        })
        .collect();

    let entries = std::fs::read_dir(manifest_path).map_err(|e| {
        ModuleError::ZipError(format!(
            "Failed to read stack directory {}: {e}",
            manifest_path.display()
        ))
    })?;

    for entry in entries {
        let entry =
            entry.map_err(|e| ModuleError::ZipError(format!("Failed to read directory: {e}")))?;
        let name = entry.file_name().to_string_lossy().to_string();
        let path = entry.path();

        if name.starts_with('.') || name == "stack.yaml" {
            continue;
        }
        if path.is_file() && path.extension().is_some_and(|ext| ext == "tf") {
            continue;
        }

        if vendored.contains(&name) {
            return Err(ModuleError::ValidationError(format!(
                "\"{name}\" in the stack directory collides with the directory a published \
                 module is vendored into. Rename it to publish this stack."
            )));
        }

        let destination = build_dir.join(&name);
        if path.is_dir() {
            env_utils::copy_dir_recursive(&path, &destination).map_err(|e| {
                ModuleError::ZipError(format!("Failed to copy directory \"{name}\": {e}"))
            })?;
        } else {
            std::fs::copy(&path, &destination).map_err(|e| {
                ModuleError::ZipError(format!("Failed to copy file \"{name}\": {e}"))
            })?;
        }
        info!("Included \"{name}\" from the stack directory");
    }

    Ok(())
}

async fn download_from_modules(
    handler: &GenericCloudHandler,
    s3_key: &str,
) -> Result<Vec<u8>, ModuleError> {
    if http_client::is_http_mode_enabled() {
        return http_client::http_download_provider(s3_key)
            .await
            .map_err(|e| {
                ModuleError::ValidationError(format!("Failed to download {s3_key}: {e}"))
            });
    }
    let url = handler
        .generate_presigned_url(s3_key, "modules")
        .await
        .map_err(|e| ModuleError::ValidationError(format!("Failed to sign {s3_key}: {e}")))?;
    env_utils::download_zip_to_vec(&url)
        .await
        .map_err(|e| ModuleError::ValidationError(format!("Failed to download {s3_key}: {e}")))
}

/// `INFRAWEAVE_` variables are set by the runner from the environment, so they are kept apart.
fn stack_variables(parsed: &ParsedStack) -> Result<(Vec<TfVariable>, Vec<String>), ModuleError> {
    let mut variables = Vec::new();
    let mut environment = Vec::new();

    for declared in &parsed.variables {
        let variable = TfVariable::try_from(&declared.block).map_err(|e| {
            ModuleError::HclStackInvalid(format!(
                "  {}: variable \"{}\": {e}",
                declared.file, declared.name
            ))
        })?;
        if variable.name.starts_with("INFRAWEAVE_") {
            environment.push(variable.name);
        } else {
            variables.push(variable);
        }
    }

    Ok((variables, environment))
}

fn stack_outputs(parsed: &ParsedStack) -> Result<Vec<TfOutput>, ModuleError> {
    parsed
        .outputs
        .iter()
        .map(|declared| {
            TfOutput::from_block(&declared.block).map_err(|e| {
                ModuleError::HclStackInvalid(format!(
                    "  {}: output \"{}\": {e}",
                    declared.file, declared.name
                ))
            })
        })
        .collect()
}

/// What [`TfProviderMgmt`] merges; it would silently drop any other block.
const MERGED_BLOCK_TYPES: [&str; 6] = [
    "terraform",
    "provider",
    "locals",
    "variable",
    "data",
    "output",
];

pub fn split_root_body(body: &hcl::Body) -> (Vec<hcl::Block>, Vec<hcl::Block>) {
    let mut merged = Vec::new();
    let mut root = Vec::new();

    for block in body.blocks() {
        if MERGED_BLOCK_TYPES.contains(&block.identifier()) {
            merged.push(block.clone());
        } else {
            root.push(block.clone());
        }
    }

    (merged, root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;
    use std::fs;

    fn stack_dir(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("temp dir");
        for (name, contents) in files {
            fs::write(dir.path().join(name), contents).expect("write");
        }
        dir
    }

    const STACK_YAML: &str = r#"
apiVersion: infraweave.io/v1
kind: Stack
metadata:
  name: mystack
spec:
  stackName: MyStack
  version: 0.1.0-dev
  description: test
  reference: https://example.com
"#;

    #[test]
    fn a_directory_with_only_terraform_uses_the_hcl_path() {
        let dir = stack_dir(&[
            ("stack.yaml", STACK_YAML),
            ("main.tf", "module \"a\" {\n  source = \"./a\"\n}\n"),
        ]);
        let (mode, reason) = detect_authoring_mode(dir.path()).expect("detects");
        assert_eq!(mode, AuthoringMode::OpenTofu);
        assert!(reason.contains("no claims"), "{reason}");
    }

    #[test]
    fn a_directory_with_claims_keeps_the_original_path() {
        let claim = r#"
apiVersion: infraweave.io/v1
kind: S3Bucket
metadata:
  name: bucket
spec:
  moduleVersion: 0.1.0-dev
  region: n/a
  variables:
    bucketName: b
"#;
        let dir = stack_dir(&[("stack.yaml", STACK_YAML), ("bucket.yaml", claim)]);
        assert_eq!(
            detect_authoring_mode(dir.path()).expect("detects").0,
            AuthoringMode::Claims
        );
    }

    #[test]
    fn claims_alongside_terraform_still_use_the_claim_path() {
        let claim = r#"
apiVersion: infraweave.io/v1
kind: S3Bucket
metadata:
  name: bucket
spec:
  moduleVersion: 0.1.0-dev
  region: n/a
  variables:
    bucketName: b
"#;
        let dir = stack_dir(&[
            ("stack.yaml", STACK_YAML),
            ("bucket.yaml", claim),
            ("extra.tf", "locals {\n  a = 1\n}\n"),
        ]);
        assert_eq!(
            detect_authoring_mode(dir.path()).expect("detects").0,
            AuthoringMode::Claims
        );
    }

    #[test]
    fn an_empty_stack_directory_is_an_error() {
        let dir = stack_dir(&[("stack.yaml", STACK_YAML)]);
        let error = detect_authoring_mode(dir.path()).expect_err("should fail");
        assert!(
            error
                .to_string()
                .contains("neither claim manifests nor OpenTofu files"),
            "{error}"
        );
    }

    #[test]
    fn parses_terraform_from_a_directory() {
        let dir = stack_dir(&[
            ("stack.yaml", STACK_YAML),
            (
                "main.tf",
                "module \"bucket\" {\n  source  = \"infraweave::dev/s3bucket\"\n  version = \"0.1.3\"\n}\n",
            ),
            ("variables.tf", "variable \"name\" {\n  type = string\n}\n"),
        ]);

        let parsed = parse_stack_directory(dir.path()).expect("parses");
        assert_eq!(parsed.module_calls.len(), 1);
        assert_eq!(parsed.module_calls[0].name, "bucket");
        assert_eq!(parsed.module_calls[0].file, "main.tf");
        assert_eq!(parsed.variables.len(), 1);
        assert_eq!(parsed.variables[0].file, "variables.tf");
    }

    #[test]
    fn a_syntax_error_names_the_file() {
        let dir = stack_dir(&[("stack.yaml", STACK_YAML), ("broken.tf", "module {{{")]);
        let error = parse_stack_directory(dir.path()).expect_err("should fail");
        assert!(error.to_string().contains("broken.tf"), "{error}");
    }

    #[test]
    fn projects_a_catalog_entry_onto_what_compose_needs() {
        let module = ModuleResp {
            module: "s3bucket".to_string(),
            module_name: "S3Bucket".to_string(),
            track: "dev".to_string(),
            version: "0.1.3-dev".to_string(),
            tf_variables: vec![
                env_defs::TfVariable {
                    name: "bucket_name".to_string(),
                    _type: serde_json::json!("string"),
                    default: None,
                    ..Default::default()
                },
                env_defs::TfVariable {
                    name: "tags".to_string(),
                    _type: serde_json::json!("map(string)"),
                    default: Some(serde_json::json!({})),
                    ..Default::default()
                },
            ],
            tf_outputs: vec![env_defs::TfOutput {
                name: "bucket_arn".to_string(),
                value: String::new(),
                description: String::new(),
                sensitive: None,
            }],
            ..Default::default()
        };

        let resolved = to_resolved_module(&module);
        assert_eq!(resolved.vendor_dir(), "./S3Bucket-0.1.3-dev");
        assert_eq!(
            resolved.variables,
            vec![
                ModuleVariable::required("bucket_name").of_type("string"),
                ModuleVariable::optional("tags")
                    .of_type("map(string)")
                    .with_default(serde_json::json!({})),
            ]
        );
        assert_eq!(resolved.outputs, vec!["bucket_arn".to_string()]);
    }

    #[test]
    fn a_module_is_called_where_its_zip_holds_it() {
        let module = ModuleResp {
            module: "s3bucket".to_string(),
            module_name: "S3Bucket".to_string(),
            version: "0.1.3-dev".to_string(),
            module_path: Some("S3Bucket-0195f3a4c2e47d1b9a3c5e7f9b1d3f5a".to_string()),
            ..Default::default()
        };

        assert_eq!(
            to_resolved_module(&module).vendor_dir(),
            "./S3Bucket-0195f3a4c2e47d1b9a3c5e7f9b1d3f5a"
        );
    }

    #[test]
    fn splits_blocks_between_provider_merging_and_the_root_module() {
        let body = hcl::parse(
            r#"
terraform {
  required_version = ">= 1.0"
}
variable "v" {
  type = string
}
locals {
  a = 1
}
data "aws_region" "current" {
}
output "o" {
  value = 1
}
module "m" {
  source = "./m"
}
resource "null_resource" "r" {
}
"#,
        )
        .expect("valid HCL");

        let (merged, root) = split_root_body(&body);
        assert_eq!(
            merged.iter().map(|b| b.identifier()).collect::<Vec<_>>(),
            vec!["terraform", "variable", "locals", "data", "output"]
        );
        assert_eq!(
            root.iter().map(|b| b.identifier()).collect::<Vec<_>>(),
            vec!["module", "resource"]
        );
    }

    fn composed_with_vendored(name: &str, version: &str) -> ComposedStack {
        let files = [SourceFile::new(
            "main.tf",
            format!(
                "module \"m\" {{\n  source = \"infraweave::dev/{}/{}\"\n}}\n",
                name.to_lowercase(),
                version
            ),
        )];
        let parsed = stack_compose::parse_stack(&files, &ComposeConfig::default()).expect("parses");
        let resolved = ResolvedModule {
            vendor_path: None,
            kind: ModuleKind::Module,
            environment_variables: vec![],
            output_details: Default::default(),
            module: name.to_lowercase(),
            module_name: name.to_string(),
            track: "dev".to_string(),
            version: version.to_string(),
            variables: vec![],
            outputs: vec![],
            providers: vec![],
        };
        let composition = stack_compose::compose(
            &parsed,
            &BTreeMap::from([("m".to_string(), resolved.clone())]),
        )
        .expect("composes");
        ComposedStack {
            parsed,
            composition,
            calls: BTreeMap::from([(
                "m".to_string(),
                ResolvedCall {
                    resolved,
                    module: ModuleResp::default(),
                },
            )]),
        }
    }

    #[test]
    fn local_modules_and_assets_travel_with_the_stack() {
        let stack = tempfile::tempdir().expect("temp dir");
        let build = tempfile::tempdir().expect("temp dir");

        fs::create_dir_all(stack.path().join("helper")).expect("mkdir");
        fs::write(
            stack.path().join("helper/main.tf"),
            "output \"o\" {\n  value = 1\n}\n",
        )
        .expect("write");
        fs::create_dir_all(stack.path().join("files")).expect("mkdir");
        fs::write(stack.path().join("files/policy.json"), "{}").expect("write");
        fs::write(stack.path().join("notes.md"), "hello").expect("write");
        fs::write(stack.path().join("main.tf"), "module \"x\" {\n}\n").expect("write");
        fs::write(stack.path().join("stack.yaml"), STACK_YAML).expect("write");

        let composed = composed_with_vendored("S3Bucket", "0.1.3-dev");
        copy_stack_assets(stack.path(), build.path(), &composed).expect("copies");

        assert!(build.path().join("helper/main.tf").exists());
        assert!(build.path().join("files/policy.json").exists());
        assert!(build.path().join("notes.md").exists());
        assert!(!build.path().join("main.tf").exists());
        assert!(!build.path().join("stack.yaml").exists());
    }

    #[test]
    fn a_directory_colliding_with_a_vendored_module_is_rejected() {
        let stack = tempfile::tempdir().expect("temp dir");
        let build = tempfile::tempdir().expect("temp dir");
        fs::create_dir_all(stack.path().join("S3Bucket-0.1.3-dev")).expect("mkdir");

        let composed = composed_with_vendored("S3Bucket", "0.1.3-dev");
        let error = copy_stack_assets(stack.path(), build.path(), &composed).expect_err("collides");
        assert!(error.to_string().contains("collides"), "{error}");
    }

    fn stack_resp(name: &str, version: &str) -> ModuleResp {
        ModuleResp {
            module: name.to_lowercase(),
            module_name: name.to_string(),
            module_type: "stack".to_string(),
            track: "dev".to_string(),
            version: version.to_string(),
            ..Default::default()
        }
    }

    fn stack_zip(providers_tf: &str) -> Vec<u8> {
        use std::io::Write;
        let mut buffer = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(std::io::Cursor::new(&mut buffer));
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            for (name, contents) in [
                (
                    "main.tf",
                    "module \"inner\" {\n  source = \"./S3Bucket-0.1.0-dev\"\n}\n",
                ),
                ("providers.tf", providers_tf),
                (".terraform.lock.hcl", "# lock\n"),
                ("S3Bucket-0.1.0-dev/main.tf", "# inner module\n"),
            ] {
                zip.start_file(name, options).expect("start");
                zip.write_all(contents.as_bytes()).expect("write");
            }
            zip.finish().expect("finish");
        }
        buffer
    }

    const UNALIASED_PROVIDERS_TF: &str = r#"terraform {
  required_providers {
    aws = {
      source  = "hashicorp/aws"
      version = "~> 6.0"
    }
  }
}

provider "aws" {
  default_tags {
    tags = local.tags
  }
}

variable "cidr" {
  type = string
}

output "vpc_id" {
  value = module.inner.vpc_id
}
"#;

    #[test]
    fn a_nested_stack_becomes_a_child_module() {
        let build = tempfile::tempdir().expect("temp dir");
        let stack = stack_resp("Networking", "3.0.0-dev");

        vendor_nested_stack(&stack_zip(UNALIASED_PROVIDERS_TF), &stack, build.path())
            .expect("vendors");

        let dir = build.path().join("Networking-3.0.0-dev");
        assert!(dir.join("main.tf").exists());
        assert!(dir.join("S3Bucket-0.1.0-dev/main.tf").exists());
        assert!(!dir.join(".terraform.lock.hcl").exists());

        let providers = fs::read_to_string(dir.join("providers.tf")).expect("read");
        assert!(!providers.contains("provider \"aws\""), "{providers}");
        assert!(providers.contains("required_providers"), "{providers}");
        assert!(providers.contains("variable \"cidr\""), "{providers}");
        assert!(providers.contains("output \"vpc_id\""), "{providers}");

        hcl::parse(&providers).expect("valid HCL after stripping");
    }

    #[test]
    fn a_nested_stack_with_an_aliased_provider_is_refused() {
        let build = tempfile::tempdir().expect("temp dir");
        let aliased = UNALIASED_PROVIDERS_TF.replace(
            "provider \"aws\" {\n  default_tags {",
            "provider \"aws\" {\n  alias = \"eu\"\n  default_tags {",
        );
        let stack = stack_resp("Networking", "3.0.0-dev");

        let error = vendor_nested_stack(&stack_zip(&aliased), &stack, build.path())
            .expect_err("cannot nest");
        assert!(error.to_string().contains("aliased provider"), "{error}");
    }

    #[test]
    fn a_stack_is_projected_as_a_nested_stack_not_a_module() {
        let resolved = to_resolved_module(&stack_resp("Networking", "3.0.0-dev"));
        assert_eq!(resolved.kind, ModuleKind::Stack);
        assert!(resolved.is_stack());
        assert_eq!(resolved.vendor_dir(), "./Networking-3.0.0-dev");
    }

    #[test]
    fn platform_environment_variables_are_carried_into_resolution() {
        let mut module = ModuleResp {
            module: "s3bucket".to_string(),
            module_name: "S3Bucket".to_string(),
            module_type: "module".to_string(),
            version: "0.1.0-dev".to_string(),
            ..Default::default()
        };
        module.tf_extra_environment_variables = vec!["INFRAWEAVE_DEPLOYMENT_ID".to_string()];

        let resolved = to_resolved_module(&module);
        assert_eq!(resolved.kind, ModuleKind::Module);
        assert_eq!(
            resolved.environment_variables,
            vec!["INFRAWEAVE_DEPLOYMENT_ID".to_string()]
        );
    }

    /// The claims side runs the claims publisher's own code, not a copy of its rules.
    #[test]
    fn converted_claims_publish_the_interface_the_claims_did() {
        use crate::logic::api_stack::{
            collect_module_outputs, collect_module_variables_with_stack, generate_dependency_map,
        };
        use env_defs::{DeploymentManifest, StackManifest};

        let stack_yaml = r#"apiVersion: infraweave.io/v1
kind: Stack
metadata:
  name: site
spec:
  stackName: Site
  description: d
  reference: r
  stackVariableDefinitions:
    - name: environment
      description: Env
    - name: replicas
      type: number
      default: 2
      nullable: false
      sensitive: true
    - name: zones
      type: list(string)
      default: [a, b]
"#;
        let bucket_yaml = r#"apiVersion: infraweave.io/v1
kind: S3Bucket
metadata:
  name: bucket
spec:
  moduleVersion: 0.1.2-dev
  region: N/A
  variables:
    bucketName: "{{ Stack::variables::environment }}-site"
    forceDestroy: true
"#;
        let role_yaml = r#"apiVersion: infraweave.io/v1
kind: IAMRole
metadata:
  name: role
spec:
  moduleVersion: 0.1.0-dev
  region: N/A
  variables:
    roleName: site-reader
    bucketArn: "{{ S3Bucket::bucket::bucketArn }}"
    tags:
      team: web
"#;

        let variable = |name: &str,
                        declared: &str,
                        default: Option<serde_json::Value>,
                        nullable: bool,
                        sensitive: bool| TfVariable {
            name: name.to_string(),
            _type: serde_json::Value::String(declared.to_string()),
            default,
            description: format!("The {name}"),
            nullable,
            sensitive,
        };
        let output = |name: &str, sensitive: Option<bool>| TfOutput {
            name: name.to_string(),
            value: format!("aws_thing.this.{name}"),
            description: format!("The {name}"),
            sensitive,
        };
        let bucket = ModuleResp {
            module: "s3bucket".to_string(),
            module_name: "S3Bucket".to_string(),
            module_type: "module".to_string(),
            track: "dev".to_string(),
            version: "0.1.2-dev".to_string(),
            tf_variables: vec![
                variable("bucket_name", "string", None, false, false),
                variable(
                    "force_destroy",
                    "bool",
                    Some(serde_json::json!(false)),
                    false,
                    false,
                ),
                variable(
                    "tags",
                    "map(string)",
                    Some(serde_json::json!({})),
                    true,
                    false,
                ),
            ],
            tf_outputs: vec![output("bucket_arn", None), output("secret_key", Some(true))],
            ..Default::default()
        };
        let role = ModuleResp {
            module: "iamrole".to_string(),
            module_name: "IAMRole".to_string(),
            module_type: "module".to_string(),
            track: "dev".to_string(),
            version: "0.1.0-dev".to_string(),
            tf_variables: vec![
                variable("role_name", "string", None, false, false),
                variable("bucket_arn", "string", None, false, false),
                variable(
                    "tags",
                    "map(string)",
                    Some(serde_json::json!({})),
                    true,
                    false,
                ),
                variable("token", "string", Some(serde_json::Value::Null), true, true),
            ],
            tf_outputs: vec![output("role_arn", None)],
            ..Default::default()
        };

        // What publishing the claims generates.
        let claim = |yaml: &str| serde_yaml::from_str::<DeploymentManifest>(yaml).expect("claim");
        let claim_modules = vec![
            (claim(bucket_yaml), bucket.clone()),
            (claim(role_yaml), role.clone()),
        ];
        let manifest: StackManifest = serde_yaml::from_str(stack_yaml).expect("stack.yaml");
        let collection = collect_module_variables_with_stack(
            &claim_modules,
            manifest.spec.stack_variable_definitions.as_ref(),
        );
        let outputs = collect_module_outputs(&claim_modules);
        let wired = generate_dependency_map(&collection, &outputs).expect("dependencies");
        let mut expected_variables: Vec<TfVariable> = collection
            .iter()
            .filter(|(name, _)| !wired.contains_key(*name))
            .map(|(name, variable)| TfVariable {
                name: name.clone(),
                ..variable.clone()
            })
            .collect();
        let mut expected_outputs: Vec<TfOutput> = outputs
            .iter()
            .map(|(name, output)| TfOutput {
                name: name.clone(),
                value: format!("module.{}", name.replacen("__", ".", 1)),
                ..output.clone()
            })
            .collect();

        // What publishing the converted OpenTofu generates.
        let files = vec![
            SourceFile::new("stack.yaml", stack_yaml),
            SourceFile::new("bucket.yaml", bucket_yaml),
            SourceFile::new("role.yaml", role_yaml),
        ];
        let converted =
            stack_compose::convert_to_opentofu(&files, &ComposeConfig::default(), &BTreeMap::new())
                .expect("converts");
        let converted_manifest = converted
            .iter()
            .find(|file| file.name == "stack.yaml")
            .expect("stack.yaml is kept");
        let interface =
            stack_compose::declared_interface(&converted_manifest.contents).expect("valid");
        assert_eq!(interface, StackInterface::Modules);
        let tf: Vec<SourceFile> = converted
            .iter()
            .filter(|file| file.name.ends_with(".tf"))
            .map(|file| SourceFile::new(file.name.clone(), file.contents.clone()))
            .collect();
        let parsed = stack_compose::parse_stack(&tf, &ComposeConfig::default()).expect("parses");
        let resolved = BTreeMap::from([
            ("bucket".to_string(), to_resolved_module(&bucket)),
            ("role".to_string(), to_resolved_module(&role)),
        ]);
        let composition = compose_with(&parsed, &resolved, interface).expect("composes");
        assert!(!composition.has_errors(), "{}", composition.error_report());

        let (mut actual_variables, _) = stack_variables(&parsed).expect("variables");
        actual_variables.extend(composition.exposed_inputs.iter().map(exposed_variable));
        let mut actual_outputs = stack_outputs(&parsed).expect("outputs");
        actual_outputs.extend(composition.returned_outputs.iter().map(returned_output));

        expected_variables.sort_by(|a, b| a.name.cmp(&b.name));
        actual_variables.sort_by(|a, b| a.name.cmp(&b.name));
        expected_outputs.sort_by(|a, b| a.name.cmp(&b.name));
        actual_outputs.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(
            serde_json::to_value(&actual_variables).unwrap(),
            serde_json::to_value(&expected_variables).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&actual_outputs).unwrap(),
            serde_json::to_value(&expected_outputs).unwrap()
        );

        let root = composition.render().expect("renders");
        assert!(
            root.contains("force_destroy = var.bucket__force_destroy"),
            "{root}"
        );
        assert!(
            root.contains("bucket_arn = module.bucket.bucket_arn"),
            "{root}"
        );
        assert!(
            root.contains("\"${var.stack__environment}-site\""),
            "{root}"
        );
    }

    #[test]
    fn the_stacks_own_local_replaces_a_providers_value() {
        let provider = hcl::parse(
            r#"
variable "tags" {
  type    = map(string)
  default = {}
}

variable "region" {
  type = string
}

locals {
  tags   = merge(var.tags, { INFRAWEAVE_DEPLOYMENT_ID = var.INFRAWEAVE_DEPLOYMENT_ID })
  region = var.region
}
"#,
        )
        .expect("provider parses");
        let stack = stack_compose::parse_stack(
            &[SourceFile::new(
                "locals.tf",
                "locals {\n  tags = { stack_name = \"site\", year = 2025 }\n}\n",
            )],
            &ComposeConfig::default(),
        )
        .expect("stack parses");

        let overrides = local_overrides(&stack);
        let mut merged = TfProviderMgmt::new();
        for block in provider.blocks() {
            merge_provider_block(block, &overrides, &mut merged);
        }
        let rendered = hcl::format::to_string(&merged.build()).expect("renders");
        assert!(rendered.contains("stack_name"), "{rendered}");
        assert!(!rendered.contains("merge(var.tags"), "{rendered}");
        assert!(!rendered.contains("variable \"tags\""), "{rendered}");
        assert!(rendered.contains("variable \"region\""), "{rendered}");
        assert!(rendered.contains("var.region"), "{rendered}");
    }

    #[test]
    fn a_module_call_is_given_its_modules_provider_configurations() {
        let provider = |alias: Option<&str>| {
            serde_json::from_value::<ProviderResp>(serde_json::json!({
                "name": "aws-5",
                "version": "5.0.0",
                "timestamp": "",
                "description": "",
                "reference": "",
                "s3_key": "",
                "manifest": {
                    "metadata": { "name": "aws-5" },
                    "apiVersion": "infraweave.io/v1",
                    "kind": "Provider",
                    "spec": {
                        "provider": "aws",
                        "alias": alias,
                        "version": null,
                        "description": "",
                        "reference": ""
                    }
                }
            }))
            .expect("provider")
        };
        let call = |providers: Vec<ProviderResp>| ResolvedCall {
            resolved: ResolvedModule::default(),
            module: ModuleResp {
                module_type: "module".to_string(),
                tf_providers: providers,
                ..Default::default()
            },
        };
        let calls = BTreeMap::from([
            (
                "record".to_string(),
                call(vec![provider(None), provider(Some("us-east-1"))]),
            ),
            ("own".to_string(), call(vec![provider(Some("us-east-1"))])),
        ]);
        let body = hcl::parse(
            "module \"record\" {\n  source = \"./Route53Record-1.0.0\"\n}\n\n\
             module \"own\" {\n  source    = \"./Route53Record-1.0.0\"\n  providers = { aws = aws }\n}\n",
        )
        .expect("parses");
        let blocks: Vec<hcl::Block> = body.blocks().cloned().collect();
        let providers_of = |block: &hcl::Block| {
            block
                .body()
                .attributes()
                .find(|attribute| attribute.key() == "providers")
                .map(|attribute| attribute.expr().clone())
        };

        // What the claims path passes, the aliased one included.
        let record = pass_providers(blocks[0].clone(), &calls);
        assert_eq!(
            providers_of(&record),
            Some(hcl::Expression::Object(hcl::Object::from(
                crate::logic::tf_root_module::providers(&calls["record"].module.tf_providers)
            )))
        );
        let rendered = hcl::format::to_string(&record).expect("renders");
        assert!(rendered.contains("us-east-1"), "{rendered}");

        assert_eq!(pass_providers(blocks[1].clone(), &calls), blocks[1]);
    }

    #[test]
    fn what_only_claims_read_refuses_to_publish() {
        let misplaced = stack_dir(&[
            (
                "stack.yaml",
                "apiVersion: infraweave.io/v1\nkind: Stack\nmetadata:\n  name: site\nspec:\n  \
                 stackName: Site\n  description: d\n  reference: r\n  \
                 stackVariableDefinitions:\n    - name: environment\n",
            ),
            ("main.tf", ""),
        ]);
        let error = refuse_claims_only_sections(misplaced.path()).expect_err("refused");
        assert!(
            format!("{error:?}").contains("spec.stackVariableDefinitions belongs in the OpenTofu"),
            "{error:?}"
        );

        let clean = stack_dir(&[
            (
                "stack.yaml",
                "apiVersion: infraweave.io/v1\nkind: Stack\nmetadata:\n  name: site\nspec:\n  \
                 stackName: Site\n  description: d\n  reference: r\n  interface: modules\n",
            ),
            ("main.tf", ""),
        ]);
        assert!(refuse_claims_only_sections(clean.path()).is_ok());
    }

    #[test]
    fn registry_hosts_come_from_the_environment() {
        // Parsing is what matters here; the variable itself is read per-process.
        let cfg = ComposeConfig::with_registry_hosts(
            "a.example.com, b.example.com,"
                .split(',')
                .map(str::trim)
                .filter(|h| !h.is_empty())
                .map(str::to_string),
        );
        assert!(cfg.is_registry_host("a.example.com"));
        assert!(cfg.is_registry_host("b.example.com"));
        assert_eq!(cfg.registry_hosts.len(), 2);
    }
}
