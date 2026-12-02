//! Browser bindings for the parser, validator and composer `infraweave stack publish` runs.
//! Fetching stays in JavaScript with the session: `parseStack` lists the catalog requirements,
//! `composeStack` takes the API responses. Problems in the stack are diagnostics, never throws.

mod catalog;

use serde::{Deserialize, Serialize};
use stack_compose::{
    connect, edit, parse_stack as parse, repeat, validate, version, ComposeConfig, Diagnostic,
    Graph, ModuleKind, ModuleSource, OciReference, ParseError, ParsedStack, RepeatKind,
    ResolvedModule, Severity, SourceFile, StackInterface,
};
use std::collections::BTreeMap;
use wasm_bindgen::prelude::*;

pub use catalog::CatalogEntry;

/// wasm-bindgen types `serde_wasm_bindgen` values as `any`; these declare their real shapes.
#[wasm_bindgen(typescript_custom_section)]
const TYPESCRIPT_DEFINITIONS: &'static str = r#"
/** One `.tf` file from the editor. */
export interface SourceFile {
  name: string;
  contents: string;
}

/** Installation settings. */
export interface StackConfig {
  /** Module registry hosts belonging to this InfraWeave installation. */
  registryHosts?: string[];
}

export type Severity = "error" | "warning";

/** A problem found in the stack. Publishing fails on any `"error"`. */
export interface Diagnostic {
  severity: Severity;
  /** Stable identifier, e.g. `"unknown-module-output"`. */
  code: string;
  message: string;
  /** The `.tf` file, when the problem belongs to one. */
  file: string | null;
  /** The block, e.g. `module "bucket"`. */
  block: string | null;
}

export type NodeKind =
  | "variable"
  | "module"
  | "stack"
  | "output"
  | "local"
  | "data"
  | "resource";

/** A block in the composition. */
export interface GraphNode {
  /** How the block is referenced in HCL, e.g. `module.bucket`, `var.name`. */
  id: string;
  kind: NodeKind;
  name: string;
  file?: string;
  /** Catalog id, once resolved. */
  module?: string;
  version?: string;
  track?: string;
  /** The `source` string as written. */
  source?: string;
  /** What the block holds: a variable's declared type, a local's inferred one.
   *  Absent when nothing is known about it. */
  valueType?: string;
}

export type EdgeKind = "data" | "depends_on";

/** A wire between two nodes, pointing the way data flows. */
export interface GraphEdge {
  from: string;
  to: string;
  kind: EdgeKind;
  /** The output read on `from`, when one was named. */
  attribute?: string;
  /** The argument on `to` it was assigned to. */
  input?: string;
}

export interface Graph {
  nodes: GraphNode[];
  edges: GraphEdge[];
}

/** What a module argument is currently set to. */
export interface Assignment {
  name: string;
  /** The value as written, e.g. `var.name` or `"my-bucket"`. */
  expression: string;
  /**
   * The value as plain data, or `null` when it is a reference, template or
   * anything else that only means something in HCL. This is what decides
   * whether an editor offers a value field or a reference picker.
   */
  literal: unknown | null;
}

/** A module call that needs catalog data before the stack can be composed. */
export interface Requirement {
  /** The `module` block label. */
  call: string;
  /** Where the module comes from: the catalog, or an OCI registry. */
  kind: "catalog" | "oci";
  /** Catalog id to look up; for an OCI call, its `oci://` address. */
  module: string;
  /** Release track; `oci` for an OCI call. */
  track: string;
  /** The version or constraint; for an OCI call, its tag or digest. */
  versionConstraint: string | null;
  /** The `oci://` address as written, for an OCI call. */
  source: string | null;
  /**
   * Ready-made API path to fetch catalog entries for this call from: every
   * published version, or for an OCI call, the package described.
   */
  versionsPath: string;
  /** Arguments currently assigned on this call. */
  inputs: Assignment[];
  /** How the module is repeated, if it is. */
  repeat: Repeat | null;
}

/** A `count` or `for_each` on a module call. */
export interface Repeat {
  kind: "count" | "for_each";
  /** The expression as written, e.g. `toset(var.regions)`. */
  expression: string;
}

export type RepeatKind = "count" | "for_each";

/** A change that would make a repeat expression work, ready to apply. */
export interface RepeatFix {
  /** What a button offering it should say, e.g. `Wrap in toset()`. */
  label: string;
  /** The expression to put in place of what is there. */
  expression: string;
  /** Which meta-argument the replacement belongs to; a fix may move the block
   *  from `count` to `for_each`, which is often the real answer. */
  kind: RepeatKind;
}

/** A name a repeated block can use, and what it holds. */
export interface RepeatBinding {
  /** The expression to write, e.g. `each.value.name`. */
  expression: string;
  /** The type it holds, rendered, e.g. `string`. */
  typeName: string;
  detail: string;
}

/** What repeating a module with a given expression would do. */
export interface RepeatCheck {
  /** False when the expression would fail; the detail is in `diagnostics`. */
  ok: boolean;
  /** The inferred type, rendered, or `null` when it cannot be known — in which
   *  case nothing is ever reported about it. */
  typeName: string | null;
  diagnostics: Diagnostic[];
  /** The instance keys, when they can be read straight off the expression. */
  instances: string[] | null;
  /** The one change most likely to be what was meant. */
  fix: RepeatFix | null;
  /** What the repetition brings into scope inside the block, e.g. `each.value`. */
  bindings: RepeatBinding[];
}

/** How well a value fits a port it could be wired into. */
export type Fit =
  /** Usable as written. */
  | "direct"
  /** Usable once rewritten — a list wrapped in `toset(...)` for `for_each`. */
  | "wrapped"
  /** Not known either way. Always offered: refusing it would be a guess. */
  | "unknown"
  /** Nothing would make this work. */
  | "no";

/** A port a value could be dropped on. */
export interface ConnectionTarget {
  /** The block, as the graph names it: `module.bucket`, `local.prefix`. */
  id: string;
  /** The argument, `count`, `for_each`, or `value` for a block that is one
   *  value in itself. */
  input: string;
  fit: Fit;
  /** The type the port holds, where it declares one. */
  typeName: string | null;
  /** What to write instead, when the value has to be rewritten to land here. */
  expression: string | null;
}

/** Something a module could be repeated over. */
export interface RepeatSuggestion {
  kind: RepeatKind;
  /** The expression to write, ready to use — a list arrives wrapped in
   *  `toset(...)`, a list of objects as a `for` that keys instances by name. */
  expression: string;
  /** What it is, in one short phrase, e.g. `var.regions`. */
  label: string;
  /** What it would do, in a sentence. */
  detail: string;
  /** The type the expression produces, rendered. */
  typeName: string;
  origin: "variable" | "local" | "module" | "pattern";
}

/** A `variable` block — one of the stack's own inputs. */
export interface Variable {
  name: string;
  /** The declared type as written, e.g. `string` or `map(string)`. */
  type: string | null;
  description: string | null;
  /** The default as written; `null` means the variable is required. */
  default: string | null;
}

/** An `output` block — part of the stack's public surface. */
export interface Output {
  name: string;
  /** The value as written, e.g. `module.bucket.arn`. */
  value: string | null;
  description: string | null;
}

/** A named value from a `locals` block. */
export interface Local {
  name: string;
  /** The value as written, e.g. `"${var.name}-prod"`. */
  expression: string;
}

export interface ParseResult {
  ok: boolean;
  diagnostics: Diagnostic[];
  requirements: Requirement[];
  graph: Graph;
  /** The stack's declared inputs. */
  variables: Variable[];
  /** The stack's declared outputs. */
  outputs: Output[];
  /** Named values declared in `locals` blocks. */
  locals: Local[];
}

export interface Resolution {
  call: string;
  module: string;
  track: string;
  version: string;
  kind: "module" | "stack";
  vendorDir: string;
}

export interface ComposeResult {
  ok: boolean;
  diagnostics: Diagnostic[];
  graph: Graph;
  /** The composed root module, as OpenTofu source. */
  tofu: string;
  providers: string[];
  resolved: Resolution[];
  /** Where the stack's interface comes from. */
  interface: StackInterface;
  /** With `"modules"`, the module inputs deployments can set. */
  exposedInputs: ExposedInput[];
  /** With `"modules"`, the module outputs the stack returns as its own. */
  returnedOutputs: ReturnedOutput[];
}

/** A value to assign to a module argument. */
export type InputValue =
  /** A plain value, rendered as an HCL literal. */
  | { kind: "literal"; value: unknown }
  /** Raw HCL, e.g. `module.bucket.bucket_arn` — how the visual editor wires blocks. */
  | { kind: "expression"; value: string };

/** The file a top-level block belongs in, by convention. */
export type ConventionalFile =
  | "main.tf"
  | "variables.tf"
  | "locals.tf"
  | "outputs.tf"
  | "providers.tf"
  | "versions.tf";

/** A new `module` block to append. */
export interface NewModule {
  name: string;
  source: string;
  version?: string | null;
  /** Arguments to set, in order. */
  inputs?: [string, InputValue][];
}

/**
 * Result of an edit. On failure `source` is returned unchanged, so a caller can
 * assign it either way and surface `error` in the UI.
 */
export interface EditResult {
  ok: boolean;
  source: string;
  error: string | null;
}

/**
 * A published module or stack version, shaped as the InfraWeave API returns it.
 * Extra fields are ignored, so an API response can be passed through unchanged.
 */
export interface CatalogEntry {
  module: string;
  module_name?: string;
  module_type?: string;
  track?: string;
  version: string;
  tf_variables?: {
    name: string;
    type?: unknown;
    description?: string;
    default?: unknown;
    nullable?: boolean;
    sensitive?: boolean;
  }[];
  tf_outputs?: { name: string; description?: string; sensitive?: boolean | null }[];
  tf_extra_environment_variables?: string[];
  manifest?: { spec?: { providers?: { name: string }[] } };
  /** The `oci://` address this entry describes, for an OCI package. */
  source?: string;
  /** `sha256:<hex>` of what the entry describes. */
  digest?: string;
  [key: string]: unknown;
}

/**
 * How a stack is written: `module` blocks in `.tf` files, or one YAML
 * deployment claim per module. Any claim makes it a claims stack, which is how
 * publishing decides.
 */
export type AuthoringMode = "opentofu" | "claims";

/** A claims stack, as the canvas shows it. */
export interface ClaimsView {
  /** The claims as OpenTofu: what the canvas parses and edits. Never written
   *  anywhere — the claims are the source. */
  files: SourceFile[];
  /** What is wrong with the claims themselves. */
  diagnostics: Diagnostic[];
  /** The real file each block is written in, by graph id:
   *  `module.bucket` → `bucket.yaml`. */
  locations: Record<string, string>;
  /** Codes of findings about the OpenTofu form that do not hold for claims —
   *  an input a claim leaves open is a stack input, not a missing one. */
  notApplicable: string[];
}

/**
 * Where a stack's inputs and outputs come from. `"modules"` adds every module
 * input — settable per deployment as `<call>__<input>` — and every module
 * output, which is the interface a stack written as claims has.
 */
export type StackInterface = "declared" | "modules";

/** A module input a deployment can set, in a stack with its modules' interface. */
export interface ExposedInput {
  call: string;
  input: string;
  /** The stack input it is set through: `bucket__bucket_name`. */
  variable: string;
  /** Where a deployment claim sets it: `bucket.bucketName`. */
  claimPath: string;
  variableType: string;
  default: unknown | null;
  /** Whether the default is a value the stack sets, rather than the module's. */
  setByStack: boolean;
  nullable: boolean;
  sensitive: boolean;
  description: string;
}

/** A module output the stack returns as its own: `bucket__bucket_arn`. */
export interface ReturnedOutput {
  call: string;
  output: string;
  name: string;
  description: string;
  sensitive: boolean | null;
}

/** A whole new working set, or why there is none. */
export interface FilesResult {
  ok: boolean;
  files: SourceFile[] | null;
  diagnostics: Diagnostic[];
}
"#;

/// Routes panics to the browser console instead of an opaque trap.
#[wasm_bindgen(start)]
pub fn start() {
    console_error_panic_hook::set_once();
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct JsSourceFile {
    pub name: String,
    pub contents: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct JsConfig {
    pub registry_hosts: Vec<String>,
}

impl From<JsConfig> for ComposeConfig {
    fn from(config: JsConfig) -> Self {
        ComposeConfig::with_registry_hosts(config.registry_hosts)
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Requirement {
    pub call: String,
    pub kind: &'static str,
    /// Catalog id; for an OCI call, its address, which keeps same-named packages apart.
    pub module: String,
    pub track: String,
    pub source: Option<String>,
    pub version_constraint: Option<String>,
    pub versions_path: String,
    pub inputs: Vec<Assignment>,
    pub repeat: Option<Repeat>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Repeat {
    pub kind: String,
    pub expression: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RepeatFix {
    pub label: String,
    pub expression: String,
    pub kind: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RepeatBinding {
    pub expression: String,
    pub type_name: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RepeatCheck {
    pub ok: bool,
    pub type_name: Option<String>,
    pub diagnostics: Vec<Diagnostic>,
    pub instances: Option<Vec<String>>,
    pub fix: Option<RepeatFix>,
    pub bindings: Vec<RepeatBinding>,
}

impl From<repeat::RepeatCheck> for RepeatCheck {
    fn from(checked: repeat::RepeatCheck) -> Self {
        RepeatCheck {
            ok: checked.ok(),
            type_name: checked.type_name,
            diagnostics: checked.diagnostics,
            instances: checked.instances,
            fix: checked.fix.map(|fix| RepeatFix {
                label: fix.label,
                expression: fix.expression,
                kind: fix.kind.as_str().to_string(),
            }),
            bindings: checked
                .bindings
                .into_iter()
                .map(|binding| RepeatBinding {
                    expression: binding.expression,
                    type_name: binding.type_name,
                    detail: binding.detail,
                })
                .collect(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionTarget {
    pub id: String,
    pub input: String,
    pub fit: String,
    pub type_name: Option<String>,
    pub expression: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RepeatSuggestion {
    pub kind: String,
    pub expression: String,
    pub label: String,
    pub detail: String,
    pub type_name: String,
    pub origin: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Assignment {
    pub name: String,
    pub expression: String,
    /// The value as plain data, or `None` when it only means something in HCL.
    pub literal: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ParseResult {
    pub ok: bool,
    pub diagnostics: Vec<Diagnostic>,
    pub requirements: Vec<Requirement>,
    pub graph: Graph,
    pub variables: Vec<Variable>,
    pub outputs: Vec<Output>,
    pub locals: Vec<Local>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Variable {
    pub name: String,
    #[serde(rename = "type")]
    pub variable_type: Option<String>,
    pub description: Option<String>,
    /// `None` means the variable is required.
    pub default: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Output {
    pub name: String,
    pub value: Option<String>,
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Local {
    pub name: String,
    pub expression: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Resolution {
    pub call: String,
    pub module: String,
    pub track: String,
    pub version: String,
    pub kind: String,
    pub vendor_dir: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComposeResult {
    pub ok: bool,
    pub diagnostics: Vec<Diagnostic>,
    pub graph: Graph,
    pub tofu: String,
    pub providers: Vec<String>,
    pub resolved: Vec<Resolution>,
    pub interface: StackInterface,
    pub exposed_inputs: Vec<stack_compose::ExposedInput>,
    pub returned_outputs: Vec<stack_compose::ReturnedOutput>,
}

/// Parses the stack without touching the network; cheap enough for every keystroke. Returns the
/// diagnostics, the graph and the catalog lookups [`compose_stack`] needs.
#[wasm_bindgen(js_name = parseStack, unchecked_return_type = "ParseResult")]
pub fn parse_stack(
    #[wasm_bindgen(unchecked_param_type = "SourceFile[]")] files: JsValue,
    #[wasm_bindgen(unchecked_param_type = "StackConfig")] config: JsValue,
) -> Result<JsValue, JsValue> {
    let files: Vec<JsSourceFile> = from_js(files, "files")?;
    let config: ComposeConfig = from_js::<JsConfig>(config, "config")?.into();

    let result = match parse_files(&files, &config) {
        Ok(parsed) => {
            let diagnostics = validate(&parsed);
            ParseResult {
                ok: !has_errors(&diagnostics),
                requirements: requirements_of(&parsed),
                graph: Graph::build(&parsed, &BTreeMap::new()),
                variables: parsed
                    .variables
                    .iter()
                    .map(|variable| Variable {
                        name: variable.name.clone(),
                        variable_type: variable.variable_type.clone(),
                        description: variable.description.clone(),
                        default: variable.default.clone(),
                    })
                    .collect(),
                outputs: parsed
                    .outputs
                    .iter()
                    .map(|output| Output {
                        name: output.name.clone(),
                        value: output.value.clone(),
                        description: output.description.clone(),
                    })
                    .collect(),
                locals: parsed
                    .locals
                    .iter()
                    .map(|local| Local {
                        name: local.name.clone(),
                        expression: local.expression.clone(),
                    })
                    .collect(),
                diagnostics,
            }
        }
        // Malformed HCL is an ordinary editing state, not an exception.
        Err(error) => ParseResult {
            ok: false,
            diagnostics: vec![parse_error_diagnostic(&error)],
            requirements: Vec::new(),
            graph: Graph::default(),
            variables: Vec::new(),
            outputs: Vec::new(),
            locals: Vec::new(),
        },
    };

    to_js(&result)
}

/// Composes the stack against catalog data fetched by the caller. Pass every version fetched,
/// unchanged; each call's constraint picks one.
#[wasm_bindgen(js_name = composeStack, unchecked_return_type = "ComposeResult")]
pub fn compose_stack(
    #[wasm_bindgen(unchecked_param_type = "SourceFile[]")] files: JsValue,
    #[wasm_bindgen(unchecked_param_type = "StackConfig")] config: JsValue,
    #[wasm_bindgen(unchecked_param_type = "CatalogEntry[]")] catalog: JsValue,
    #[wasm_bindgen(unchecked_param_type = "StackInterface | undefined")] interface: JsValue,
) -> Result<JsValue, JsValue> {
    let files: Vec<JsSourceFile> = from_js(files, "files")?;
    let config: ComposeConfig = from_js::<JsConfig>(config, "config")?.into();
    let catalog: Vec<CatalogEntry> = from_js(catalog, "catalog")?;
    let interface: StackInterface = if interface.is_undefined() || interface.is_null() {
        StackInterface::Declared
    } else {
        from_js(interface, "interface")?
    };

    let parsed = match parse_files(&files, &config) {
        Ok(parsed) => parsed,
        Err(error) => {
            return to_js(&ComposeResult {
                ok: false,
                diagnostics: vec![parse_error_diagnostic(&error)],
                graph: Graph::default(),
                tofu: String::new(),
                providers: Vec::new(),
                resolved: Vec::new(),
                interface,
                exposed_inputs: Vec::new(),
                returned_outputs: Vec::new(),
            })
        }
    };

    let (resolved, mut diagnostics) = resolve_against(&parsed, &catalog);

    let composition = match stack_compose::compose_with(&parsed, &resolved, interface) {
        Ok(composition) => composition,
        Err(error) => {
            if !diagnostics
                .iter()
                .any(|existing| existing.code == "module-not-in-catalog")
            {
                diagnostics.push(diagnostic("unresolved-module", error.to_string()));
            }
            // Report what did resolve, so one unfetched module does not blank out every interface.
            return to_js(&ComposeResult {
                ok: false,
                diagnostics,
                graph: Graph::build(&parsed, &resolved),
                tofu: String::new(),
                providers: providers_of(&resolved),
                resolved: resolutions(&resolved),
                interface,
                exposed_inputs: Vec::new(),
                returned_outputs: Vec::new(),
            });
        }
    };

    diagnostics.extend(composition.diagnostics.iter().cloned());
    let tofu = composition.render().unwrap_or_default();

    to_js(&ComposeResult {
        ok: !has_errors(&diagnostics),
        diagnostics,
        graph: composition.graph.clone(),
        tofu,
        providers: composition.providers.clone(),
        resolved: resolutions(&resolved),
        interface,
        exposed_inputs: composition.exposed_inputs.clone(),
        returned_outputs: composition.returned_outputs.clone(),
    })
}

/// Moves every block into the file its kind belongs in, keeping its formatting and comments.
/// Throws, moving nothing, if a file does not parse; non-root files are returned untouched.
#[wasm_bindgen(js_name = organizeFiles, unchecked_return_type = "SourceFile[]")]
pub fn organize_files(
    #[wasm_bindgen(unchecked_param_type = "SourceFile[]")] files: JsValue,
) -> Result<JsValue, JsValue> {
    let files: Vec<JsSourceFile> = from_js(files, "files")?;
    let sources: Vec<SourceFile> = files
        .iter()
        .map(|file| SourceFile::new(file.name.clone(), file.contents.clone()))
        .collect();

    let organized =
        stack_compose::organize(&sources).map_err(|error| JsValue::from_str(&error.to_string()))?;
    let result: Vec<JsSourceFile> = organized
        .into_iter()
        .map(|file| JsSourceFile {
            name: file.name,
            contents: file.contents,
        })
        .collect();
    to_js(&result)
}

/// Registry form (`registry.acme.com/module/eks/aws`) when a registry host is configured, else
/// `infraweave::dev/eks`. `provider` (`hashicorp/aws` or `aws-6`) names the target system.
#[wasm_bindgen(js_name = moduleSource)]
pub fn module_source(
    #[wasm_bindgen(unchecked_param_type = "StackConfig")] config: JsValue,
    track: &str,
    module: &str,
    provider: Option<String>,
) -> Result<String, JsValue> {
    let config: ComposeConfig = from_js::<JsConfig>(config, "config")?.into();
    Ok(stack_compose::module_source(
        &config,
        track,
        module,
        provider.as_deref(),
    ))
}

/// Which file a block of this kind belongs in, e.g. `"variable"` -> `"variables.tf"`.
#[wasm_bindgen(js_name = conventionalFile, unchecked_return_type = "ConventionalFile")]
pub fn conventional_file(identifier: &str) -> String {
    stack_compose::conventional_file(identifier).to_string()
}

/// Which manifest the working set needs and what is wrong with it. Takes every file: whether the
/// manifest is the right kind depends on what the OpenTofu calls.
#[wasm_bindgen(js_name = validateManifest, unchecked_return_type = "Diagnostic[]")]
pub fn validate_manifest(
    #[wasm_bindgen(unchecked_param_type = "SourceFile[]")] files: JsValue,
    #[wasm_bindgen(unchecked_param_type = "StackConfig")] config: JsValue,
    #[wasm_bindgen(unchecked_param_type = "AuthoringMode | undefined")] mode: JsValue,
) -> Result<JsValue, JsValue> {
    let files: Vec<JsSourceFile> = from_js(files, "files")?;
    let config: ComposeConfig = from_js::<JsConfig>(config, "config")?.into();
    let all: Vec<SourceFile> = files
        .iter()
        .map(|file| SourceFile::new(file.name.clone(), file.contents.clone()))
        .collect();
    // A new stack started as claims has no claim files yet, so the editor may say so.
    let mode: stack_compose::AuthoringMode = if mode.is_undefined() || mode.is_null() {
        stack_compose::authoring_mode(&all)
    } else {
        from_js(mode, "mode")?
    };
    let parsed = parse_root(&files, &config, mode);
    to_js(&stack_compose::validate_manifest_as(
        &all,
        parsed.as_ref(),
        mode,
    ))
}

/// A starting manifest named from `nameHint`: `module.yaml` listing `providers` for OpenTofu, or
/// `stack.yaml` for claims. `mode` is read from the files when not given.
#[wasm_bindgen(js_name = scaffoldManifest, unchecked_return_type = "SourceFile")]
pub fn scaffold_manifest(
    #[wasm_bindgen(unchecked_param_type = "SourceFile[]")] files: JsValue,
    name_hint: &str,
    #[wasm_bindgen(unchecked_param_type = "AuthoringMode | undefined")] mode: JsValue,
    #[wasm_bindgen(unchecked_param_type = "string[] | undefined")] providers: JsValue,
) -> Result<JsValue, JsValue> {
    let providers: Vec<String> = if providers.is_undefined() || providers.is_null() {
        Vec::new()
    } else {
        from_js(providers, "providers")?
    };
    let files: Vec<JsSourceFile> = from_js(files, "files")?;
    let mode: stack_compose::AuthoringMode = if mode.is_undefined() || mode.is_null() {
        stack_compose::authoring_mode(&owned(&files))
    } else {
        from_js(mode, "mode")?
    };
    let kind = match mode {
        stack_compose::AuthoringMode::Claims => stack_compose::ManifestKind::Stack,
        stack_compose::AuthoringMode::OpenTofu => stack_compose::ManifestKind::Module,
    };
    let scaffold = stack_compose::scaffold_manifest(kind, name_hint, &providers);
    to_js(&JsSourceFile {
        name: scaffold.name,
        contents: scaffold.contents,
    })
}

/// How a working set is written: `"opentofu"` or `"claims"`.
#[wasm_bindgen(js_name = authoringMode, unchecked_return_type = "AuthoringMode")]
pub fn authoring_mode(
    #[wasm_bindgen(unchecked_param_type = "SourceFile[]")] files: JsValue,
) -> Result<JsValue, JsValue> {
    let files = owned(&from_js::<Vec<JsSourceFile>>(files, "files")?);
    to_js(&stack_compose::authoring_mode(&files))
}

/// `"modules"` for a claims stack or one whose `stack.yaml` sets `interface: modules`, else
/// `"declared"`; an invalid value reads as declared and `validateManifest` reports it.
#[wasm_bindgen(js_name = stackInterface, unchecked_return_type = "StackInterface")]
pub fn stack_interface(
    #[wasm_bindgen(unchecked_param_type = "SourceFile[]")] files: JsValue,
) -> Result<JsValue, JsValue> {
    let files = owned(&from_js::<Vec<JsSourceFile>>(files, "files")?);
    to_js(&stack_compose::stack_interface(&files).unwrap_or_default())
}

/// Whether publishing reads this file as a deployment claim.
#[wasm_bindgen(js_name = isClaimFile)]
pub fn is_claim_file(name: &str) -> bool {
    stack_compose::is_claim_file(name)
}

#[derive(Serialize)]
struct JsClaimsView {
    files: Vec<JsSourceFile>,
    diagnostics: Vec<Diagnostic>,
    locations: BTreeMap<String, String>,
    #[serde(rename = "notApplicable")]
    not_applicable: Vec<String>,
}

#[derive(Serialize)]
struct JsFilesResult {
    ok: bool,
    files: Option<Vec<JsSourceFile>>,
    diagnostics: Vec<Diagnostic>,
}

impl JsFilesResult {
    fn of(result: Result<Vec<SourceFile>, Vec<Diagnostic>>) -> Self {
        match result {
            Ok(files) => JsFilesResult {
                ok: true,
                files: Some(borrowed(files)),
                diagnostics: Vec::new(),
            },
            Err(diagnostics) => JsFilesResult {
                ok: false,
                files: None,
                diagnostics,
            },
        }
    }
}

/// The claims written as OpenTofu for the canvas, their problems, and each block's real file.
#[wasm_bindgen(js_name = claimsView, unchecked_return_type = "ClaimsView")]
pub fn claims_view(
    #[wasm_bindgen(unchecked_param_type = "SourceFile[]")] files: JsValue,
    #[wasm_bindgen(unchecked_param_type = "StackConfig")] config: JsValue,
) -> Result<JsValue, JsValue> {
    let files = owned(&from_js::<Vec<JsSourceFile>>(files, "files")?);
    let config: ComposeConfig = from_js::<JsConfig>(config, "config")?.into();
    let view = stack_compose::claims_view(&files, &config);
    to_js(&JsClaimsView {
        files: borrowed(view.files),
        diagnostics: view.diagnostics,
        locations: view.locations,
        not_applicable: view.not_applicable,
    })
}

/// Writes the edited `files` of a `claimsView` back as claims. `kinds` maps catalog ids to
/// published names (`{ s3bucket: "S3Bucket" }`) for modules added on the canvas.
#[wasm_bindgen(js_name = claimsFromOpenTofu, unchecked_return_type = "FilesResult")]
pub fn claims_from_opentofu(
    #[wasm_bindgen(unchecked_param_type = "SourceFile[]")] tf_files: JsValue,
    #[wasm_bindgen(unchecked_param_type = "SourceFile[]")] files: JsValue,
    #[wasm_bindgen(unchecked_param_type = "StackConfig")] config: JsValue,
    #[wasm_bindgen(unchecked_param_type = "Record<string, string>")] kinds: JsValue,
) -> Result<JsValue, JsValue> {
    let tf = owned(&from_js::<Vec<JsSourceFile>>(tf_files, "tfFiles")?);
    let files = owned(&from_js::<Vec<JsSourceFile>>(files, "files")?);
    let config: ComposeConfig = from_js::<JsConfig>(config, "config")?.into();
    let kinds: BTreeMap<String, String> = from_js(kinds, "kinds")?;
    let result = match parse(&tf, &config) {
        Ok(parsed) => stack_compose::tf_to_claims(&parsed, &files, &kinds),
        Err(error) => Err(vec![parse_error_diagnostic(&error)]),
    };
    to_js(&JsFilesResult::of(result))
}

/// Converts a claims stack to OpenTofu that deploys the same way. `catalog` is optional: it gives
/// sources their target system and lets a placeholder read another claim's input.
#[wasm_bindgen(js_name = convertToOpenTofu, unchecked_return_type = "FilesResult")]
pub fn convert_to_opentofu(
    #[wasm_bindgen(unchecked_param_type = "SourceFile[]")] files: JsValue,
    #[wasm_bindgen(unchecked_param_type = "StackConfig")] config: JsValue,
    #[wasm_bindgen(unchecked_param_type = "CatalogEntry[]")] catalog: JsValue,
) -> Result<JsValue, JsValue> {
    let files = owned(&from_js::<Vec<JsSourceFile>>(files, "files")?);
    let config: ComposeConfig = from_js::<JsConfig>(config, "config")?.into();
    let catalog: Vec<CatalogEntry> = from_js(catalog, "catalog")?;

    let mut modules = BTreeMap::new();
    let view = stack_compose::claims_view(&files, &config);
    if let Ok(parsed) = parse(&view.files, &config) {
        let (resolved, _) = resolve_against(&parsed, &catalog);
        for (call, module) in resolved {
            modules.insert(
                call,
                stack_compose::ClaimModule {
                    inputs: module.variables.iter().map(|v| v.name.clone()).collect(),
                    outputs: module.outputs.clone(),
                    provider: module.providers.first().cloned(),
                },
            );
        }
    }

    to_js(&JsFilesResult::of(stack_compose::convert_to_opentofu(
        &files, &config, &modules,
    )))
}

fn owned(files: &[JsSourceFile]) -> Vec<SourceFile> {
    files
        .iter()
        .map(|file| SourceFile::new(file.name.clone(), file.contents.clone()))
        .collect()
}

fn borrowed(files: Vec<SourceFile>) -> Vec<JsSourceFile> {
    files
        .into_iter()
        .map(|file| JsSourceFile {
            name: file.name,
            contents: file.contents,
        })
        .collect()
}

/// What the manifest is judged by: the root OpenTofu, or for a claims stack the claims as the
/// canvas reads them. `None` when nothing parses or there is nothing yet to judge by.
fn parse_root(
    files: &[JsSourceFile],
    config: &ComposeConfig,
    mode: stack_compose::AuthoringMode,
) -> Option<ParsedStack> {
    let all = owned(files);
    if mode == stack_compose::AuthoringMode::Claims {
        if stack_compose::parse_claims(&all).0.claims.is_empty() {
            return None;
        }
        let view = stack_compose::claims_view(&all, config);
        return stack_compose::parse_stack(&view.files, config).ok();
    }
    let root: Vec<SourceFile> = all
        .into_iter()
        .filter(|file| file.name.ends_with(".tf") && !file.name.contains('/'))
        .collect();
    if root.is_empty() {
        return None;
    }
    stack_compose::parse_stack(&root, config).ok()
}

#[derive(Debug, Clone, Serialize)]
pub struct EditResult {
    pub ok: bool,
    pub source: String,
    pub error: Option<String>,
}

/// A failure returns the source untouched, so the editor can assign the result unconditionally.
fn edit_result(
    original: &str,
    outcome: Result<String, edit::EditError>,
) -> Result<JsValue, JsValue> {
    let result = match outcome {
        Ok(source) => EditResult {
            ok: true,
            source,
            error: None,
        },
        Err(error) => EditResult {
            ok: false,
            source: original.to_string(),
            error: Some(error.to_string()),
        },
    };
    to_js(&result)
}

/// Sets a module argument, adding it if absent; the rest of the file is preserved exactly.
#[wasm_bindgen(js_name = setModuleInput, unchecked_return_type = "EditResult")]
pub fn set_module_input(
    source: &str,
    module: &str,
    input: &str,
    #[wasm_bindgen(unchecked_param_type = "InputValue")] value: JsValue,
) -> Result<JsValue, JsValue> {
    let value: edit::InputValue = from_js(value, "value")?;
    edit_result(
        source,
        edit::set_module_input(source, module, input, &value),
    )
}

/// Removes a module argument. Removing one that is not set is not an error.
#[wasm_bindgen(js_name = removeModuleInput, unchecked_return_type = "EditResult")]
pub fn remove_module_input(source: &str, module: &str, input: &str) -> Result<JsValue, JsValue> {
    edit_result(source, edit::remove_module_input(source, module, input))
}

/// Sets a module's `version` argument.
#[wasm_bindgen(js_name = setModuleVersion, unchecked_return_type = "EditResult")]
pub fn set_module_version(source: &str, module: &str, version: &str) -> Result<JsValue, JsValue> {
    edit_result(source, edit::set_module_version(source, module, version))
}

/// Appends a new `module` block.
#[wasm_bindgen(js_name = addModule, unchecked_return_type = "EditResult")]
pub fn add_module(
    source: &str,
    #[wasm_bindgen(unchecked_param_type = "NewModule")] module: JsValue,
) -> Result<JsValue, JsValue> {
    let module: edit::NewModule = from_js(module, "module")?;
    edit_result(source, edit::add_module(source, &module))
}

/// Removes a `module` block.
#[wasm_bindgen(js_name = removeModule, unchecked_return_type = "EditResult")]
pub fn remove_module(source: &str, module: &str) -> Result<JsValue, JsValue> {
    edit_result(source, edit::remove_module(source, module))
}

/// Renames a `module` block; references are left for validation to report.
#[wasm_bindgen(js_name = renameModule, unchecked_return_type = "EditResult")]
pub fn rename_module(source: &str, from: &str, to: &str) -> Result<JsValue, JsValue> {
    edit_result(source, edit::rename_module(source, from, to))
}

/// Sets how a module is repeated, or clears it with `undefined`. The other meta-argument is removed
/// in the same edit, as OpenTofu allows only one.
#[wasm_bindgen(js_name = setModuleRepeat, unchecked_return_type = "EditResult")]
pub fn set_module_repeat(
    source: &str,
    module: &str,
    #[wasm_bindgen(unchecked_param_type = "\"count\" | \"for_each\" | undefined")] kind: Option<
        String,
    >,
    expression: Option<String>,
) -> Result<JsValue, JsValue> {
    let repeat = match (&kind, &expression) {
        (Some(kind), Some(expression)) => Some((kind.as_str(), expression.as_str())),
        _ => None,
    };
    edit_result(source, edit::set_module_repeat(source, module, repeat))
}

/// Checks whether an expression can repeat a module, with the same check the publisher runs.
/// Never throws: an expression that does not parse yet comes back as a diagnostic.
#[wasm_bindgen(js_name = checkRepeat, unchecked_return_type = "RepeatCheck")]
pub fn check_repeat(
    #[wasm_bindgen(unchecked_param_type = "SourceFile[]")] files: JsValue,
    #[wasm_bindgen(unchecked_param_type = "StackConfig")] config: JsValue,
    #[wasm_bindgen(unchecked_param_type = "RepeatKind")] kind: &str,
    expression: &str,
) -> Result<JsValue, JsValue> {
    let files: Vec<JsSourceFile> = from_js(files, "files")?;
    let config: ComposeConfig = from_js::<JsConfig>(config, "config")?.into();

    let Some(kind) = RepeatKind::parse(kind) else {
        return Err(JsValue::from_str(&format!(
            "invalid kind: expected \"count\" or \"for_each\", got \"{kind}\""
        )));
    };

    let checked = match parse_files(&files, &config) {
        Ok(parsed) => repeat::check_source(&parsed, kind, expression),
        // Without a parse there is no scope, so nothing is known, which is never an error.
        Err(_) => stack_compose::RepeatCheck::default(),
    };

    to_js(&RepeatCheck::from(checked))
}

/// Every port `expression` could be wired into, and how well it fits; a `"wrapped"` fit carries
/// the rewritten expression. A value of unknown type fits everywhere.
#[wasm_bindgen(js_name = connectionTargets, unchecked_return_type = "ConnectionTarget[]")]
pub fn connection_targets(
    #[wasm_bindgen(unchecked_param_type = "SourceFile[]")] files: JsValue,
    #[wasm_bindgen(unchecked_param_type = "StackConfig")] config: JsValue,
    #[wasm_bindgen(unchecked_param_type = "CatalogEntry[]")] catalog: JsValue,
    expression: &str,
) -> Result<JsValue, JsValue> {
    let files: Vec<JsSourceFile> = from_js(files, "files")?;
    let config: ComposeConfig = from_js::<JsConfig>(config, "config")?.into();
    let catalog: Vec<CatalogEntry> = from_js(catalog, "catalog")?;

    let Ok(parsed) = parse_files(&files, &config) else {
        return to_js(&Vec::<ConnectionTarget>::new());
    };

    let (resolved, _) = resolve_against(&parsed, &catalog);
    let interfaces: BTreeMap<String, stack_compose::ModuleInterface> = resolved
        .iter()
        .filter_map(|(call, module)| {
            let entry = catalog
                .iter()
                .find(|entry| entry.module == module.module && entry.version == module.version)?;
            Some((call.clone(), entry.interface()))
        })
        .collect();

    let targets: Vec<ConnectionTarget> = connect::targets(&parsed, &interfaces, expression)
        .into_iter()
        .map(|target| ConnectionTarget {
            id: target.id,
            input: target.input,
            fit: target.fit.as_str().to_string(),
            type_name: target.type_name,
            expression: target.expression,
        })
        .collect();

    to_js(&targets)
}

/// What this stack offers to repeat a module over, best first, as ready-to-use expressions.
#[wasm_bindgen(js_name = repeatSuggestions, unchecked_return_type = "RepeatSuggestion[]")]
pub fn repeat_suggestions(
    #[wasm_bindgen(unchecked_param_type = "SourceFile[]")] files: JsValue,
    #[wasm_bindgen(unchecked_param_type = "StackConfig")] config: JsValue,
    call: &str,
) -> Result<JsValue, JsValue> {
    let files: Vec<JsSourceFile> = from_js(files, "files")?;
    let config: ComposeConfig = from_js::<JsConfig>(config, "config")?.into();

    let suggestions = match parse_files(&files, &config) {
        Ok(parsed) => repeat::suggestions(&parsed, call)
            .into_iter()
            .map(|suggestion| RepeatSuggestion {
                kind: suggestion.kind.as_str().to_string(),
                expression: suggestion.expression,
                label: suggestion.label,
                detail: suggestion.detail,
                type_name: suggestion.type_name,
                origin: suggestion.origin.as_str().to_string(),
            })
            .collect(),
        Err(_) => Vec::new(),
    };

    to_js(&suggestions)
}

/// Sets an attribute on a top-level block, e.g. a variable's `type`.
#[wasm_bindgen(js_name = setBlockAttribute, unchecked_return_type = "EditResult")]
pub fn set_block_attribute(
    source: &str,
    identifier: &str,
    label: &str,
    attribute: &str,
    #[wasm_bindgen(unchecked_param_type = "InputValue")] value: JsValue,
) -> Result<JsValue, JsValue> {
    let value: edit::InputValue = from_js(value, "value")?;
    edit_result(
        source,
        edit::set_block_attribute(source, identifier, label, attribute, &value),
    )
}

/// Removes an attribute from a top-level block, e.g. a variable's `default`.
#[wasm_bindgen(js_name = removeBlockAttribute, unchecked_return_type = "EditResult")]
pub fn remove_block_attribute(
    source: &str,
    identifier: &str,
    label: &str,
    attribute: &str,
) -> Result<JsValue, JsValue> {
    edit_result(
        source,
        edit::remove_block_attribute(source, identifier, label, attribute),
    )
}

/// Renames a top-level block, e.g. a variable; references are left for validation to report.
#[wasm_bindgen(js_name = renameBlock, unchecked_return_type = "EditResult")]
pub fn rename_block(
    source: &str,
    identifier: &str,
    from: &str,
    to: &str,
) -> Result<JsValue, JsValue> {
    edit_result(source, edit::rename_block(source, identifier, from, to))
}

/// Sets an `output` block's value.
#[wasm_bindgen(js_name = setOutputValue, unchecked_return_type = "EditResult")]
pub fn set_output_value(
    source: &str,
    name: &str,
    #[wasm_bindgen(unchecked_param_type = "InputValue")] value: JsValue,
) -> Result<JsValue, JsValue> {
    let value: edit::InputValue = from_js(value, "value")?;
    edit_result(source, edit::set_output_value(source, name, &value))
}

/// Sets a named value in `locals`, adding the block if there is none.
#[wasm_bindgen(js_name = setLocal, unchecked_return_type = "EditResult")]
pub fn set_local(
    source: &str,
    name: &str,
    #[wasm_bindgen(unchecked_param_type = "InputValue")] value: JsValue,
) -> Result<JsValue, JsValue> {
    let value: edit::InputValue = from_js(value, "value")?;
    edit_result(source, edit::set_local(source, name, &value))
}

/// Removes a named value from `locals`. A block left empty goes with it.
#[wasm_bindgen(js_name = removeLocal, unchecked_return_type = "EditResult")]
pub fn remove_local(source: &str, name: &str) -> Result<JsValue, JsValue> {
    edit_result(source, edit::remove_local(source, name))
}

/// Renames a local, keeping its value; references are left for validation to report.
#[wasm_bindgen(js_name = renameLocal, unchecked_return_type = "EditResult")]
pub fn rename_local(source: &str, from: &str, to: &str) -> Result<JsValue, JsValue> {
    edit_result(source, edit::rename_local(source, from, to))
}

/// Appends a `variable` block declaring a stack input.
#[wasm_bindgen(js_name = addVariable, unchecked_return_type = "EditResult")]
pub fn add_variable(
    source: &str,
    name: &str,
    variable_type: &str,
    description: Option<String>,
    #[wasm_bindgen(unchecked_param_type = "unknown")] default_value: JsValue,
) -> Result<JsValue, JsValue> {
    let default_value: Option<serde_json::Value> = if default_value.is_undefined() {
        None
    } else {
        Some(from_js(default_value, "defaultValue")?)
    };
    edit_result(
        source,
        edit::add_variable(
            source,
            name,
            variable_type,
            description.as_deref(),
            default_value.as_ref(),
        ),
    )
}

/// Appends an `output` block exposing a value from the stack.
#[wasm_bindgen(js_name = addOutput, unchecked_return_type = "EditResult")]
pub fn add_output(
    source: &str,
    name: &str,
    #[wasm_bindgen(unchecked_param_type = "InputValue")] value: JsValue,
    description: Option<String>,
) -> Result<JsValue, JsValue> {
    let value: edit::InputValue = from_js(value, "value")?;
    edit_result(
        source,
        edit::add_output(source, name, &value, description.as_deref()),
    )
}

/// Removes a top-level block by identifier and label, e.g. `variable` / `name`.
#[wasm_bindgen(js_name = removeBlock, unchecked_return_type = "EditResult")]
pub fn remove_block(source: &str, identifier: &str, label: &str) -> Result<JsValue, JsValue> {
    edit_result(source, edit::remove_block(source, identifier, label))
}

fn resolutions(resolved: &BTreeMap<String, ResolvedModule>) -> Vec<Resolution> {
    resolved
        .iter()
        .map(|(call, module)| Resolution {
            call: call.clone(),
            module: module.module.clone(),
            track: module.track.clone(),
            version: module.version.clone(),
            kind: match module.kind {
                ModuleKind::Stack => "stack".to_string(),
                ModuleKind::Module => "module".to_string(),
            },
            vendor_dir: module.vendor_dir(),
        })
        .collect()
}

fn providers_of(resolved: &BTreeMap<String, ResolvedModule>) -> Vec<String> {
    let mut providers: Vec<String> = resolved
        .values()
        .flat_map(|module| module.providers.iter().cloned())
        .collect();
    providers.sort();
    providers.dedup();
    providers
}

fn parse_files(files: &[JsSourceFile], config: &ComposeConfig) -> Result<ParsedStack, ParseError> {
    let files: Vec<SourceFile> = files
        .iter()
        .map(|f| SourceFile::new(f.name.clone(), f.contents.clone()))
        .collect();
    parse(&files, config)
}

fn requirements_of(parsed: &ParsedStack) -> Vec<Requirement> {
    parsed
        .module_calls
        .iter()
        .filter_map(|call| {
            let (kind, module, track, version_constraint, source, versions_path) =
                match &call.source {
                    // A registry address names no track; the version says which one.
                    ModuleSource::InfraWeave(source) => {
                        let track = call.track();
                        (
                            "catalog",
                            source.module.clone(),
                            track.clone(),
                            call.version_constraint().map(str::to_string),
                            None,
                            format!("/api/v1/modules/versions/{}/{}", track, source.module),
                        )
                    }
                    // The browser cannot reach a registry; the API describes the package.
                    ModuleSource::Oci(source) => (
                        "oci",
                        source.raw.clone(),
                        "oci".to_string(),
                        Some(match &source.reference {
                            OciReference::Tag(tag) => tag.clone(),
                            OciReference::Digest(digest) => digest.clone(),
                        }),
                        Some(source.raw.clone()),
                        format!("/api/v1/oci/module?source={}", percent_encode(&source.raw)),
                    ),
                    _ => return None,
                };
            Some(Requirement {
                call: call.name.clone(),
                kind,
                versions_path,
                module,
                track,
                source,
                version_constraint,
                inputs: call
                    .inputs
                    .iter()
                    .map(|input| Assignment {
                        name: input.name.clone(),
                        expression: input.expression.clone(),
                        literal: input.literal.clone(),
                    })
                    .collect(),
                repeat: call
                    .meta
                    .for_each
                    .as_ref()
                    .map(|expression| Repeat {
                        kind: "for_each".to_string(),
                        expression: expression.clone(),
                    })
                    .or_else(|| {
                        call.meta.count.as_ref().map(|expression| Repeat {
                            kind: "count".to_string(),
                            expression: expression.clone(),
                        })
                    }),
            })
        })
        .collect()
}

fn resolve_against(
    parsed: &ParsedStack,
    catalog: &[CatalogEntry],
) -> (BTreeMap<String, ResolvedModule>, Vec<Diagnostic>) {
    let mut resolved = BTreeMap::new();
    let mut diagnostics = Vec::new();

    for call in &parsed.module_calls {
        if let ModuleSource::Oci(source) = &call.source {
            match catalog
                .iter()
                .find(|entry| entry.source.as_deref() == Some(source.raw.as_str()))
            {
                Some(entry) => {
                    let mut module = entry.to_resolved();
                    module.vendor_path = entry
                        .digest
                        .as_deref()
                        .map(|digest| source.vendor_path(digest));
                    resolved.insert(call.name.clone(), module);
                }
                None => diagnostics.push(diagnostic(
                    "module-not-in-catalog",
                    format!(
                        "module \"{}\": nothing was fetched for {}. Fetch the path listed in \
                         `requirements` before composing.",
                        call.name, source.raw
                    ),
                )),
            }
            continue;
        }
        let ModuleSource::InfraWeave(source) = &call.source else {
            continue;
        };
        // A call with no version is already reported by validation.
        let Some(constraint) = call.version_constraint() else {
            continue;
        };

        let track = call.track();
        let candidates: Vec<&CatalogEntry> = catalog
            .iter()
            .filter(|entry| entry.module == source.module && entry.effective_track() == track)
            .collect();

        if candidates.is_empty() {
            diagnostics.push(diagnostic(
                "module-not-in-catalog",
                format!(
                    "module \"{}\": nothing was fetched for {} on track {}. Fetch the versions \
                     listed in `requirements` before composing.",
                    call.name, source.module, track
                ),
            ));
            continue;
        }

        let versions: Vec<String> = candidates.iter().map(|e| e.version.clone()).collect();
        match version::select(constraint, &versions) {
            Ok(selected) => {
                if let Some(entry) = candidates.iter().find(|e| e.version == selected) {
                    resolved.insert(call.name.clone(), entry.to_resolved());
                }
            }
            Err(error) => diagnostics.push(diagnostic(
                "version-not-found",
                format!("module \"{}\": {error}", call.name),
            )),
        }
    }

    (resolved, diagnostics)
}

fn percent_encode(value: &str) -> String {
    value
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (byte as char).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

fn diagnostic(code: &str, message: String) -> Diagnostic {
    Diagnostic {
        severity: Severity::Error,
        code: code.to_string(),
        message,
        file: None,
        block: None,
    }
}

fn parse_error_diagnostic(error: &ParseError) -> Diagnostic {
    // The Display text already names the file.
    diagnostic("parse-error", error.to_string())
}

fn has_errors(diagnostics: &[Diagnostic]) -> bool {
    diagnostics.iter().any(|d| d.severity == Severity::Error)
}

fn from_js<T: serde::de::DeserializeOwned>(value: JsValue, what: &str) -> Result<T, JsValue> {
    serde_wasm_bindgen::from_value(value)
        .map_err(|e| JsValue::from_str(&format!("invalid {what}: {e}")))
}

fn to_js<T: Serialize>(value: &T) -> Result<JsValue, JsValue> {
    // By default `None` becomes `undefined`, which `JSON.stringify` drops, and a map becomes a JS
    // `Map`, which stringifies to `{}`.
    let serializer = serde_wasm_bindgen::Serializer::new()
        .serialize_missing_as_null(true)
        .serialize_maps_as_objects(true);
    value
        .serialize(&serializer)
        .map_err(|e| JsValue::from_str(&format!("failed to return a result: {e}")))
}

#[cfg(test)]
mod oci_tests {
    use super::*;

    const SOURCE: &str = "oci://registry.acme.example/modules/static-site?tag=1.2.0";

    fn parsed() -> ParsedStack {
        let main_tf =
            format!("module \"site\" {{\n  source = \"{SOURCE}\"\n  name   = \"docs\"\n}}\n");
        parse(
            &[SourceFile::new("main.tf", main_tf)],
            &ComposeConfig::default(),
        )
        .expect("parse")
    }

    #[test]
    fn an_oci_call_asks_the_api_to_describe_its_package() {
        let requirements = requirements_of(&parsed());
        assert_eq!(requirements.len(), 1);
        let requirement = &requirements[0];
        assert_eq!(requirement.kind, "oci");
        assert_eq!(requirement.source.as_deref(), Some(SOURCE));
        assert_eq!(requirement.version_constraint.as_deref(), Some("1.2.0"));
        assert_eq!(
            requirement.versions_path,
            "/api/v1/oci/module?source=oci%3A%2F%2Fregistry.acme.example%2Fmodules%2Fstatic-site%3Ftag%3D1.2.0"
        );
    }

    #[test]
    fn the_described_package_resolves_the_call_by_its_source() {
        let digest = format!("sha256:{}", "a".repeat(64));
        let entry: CatalogEntry = serde_json::from_value(serde_json::json!({
            "module": "static-site",
            "module_name": "static-site",
            "version": "1.2.0",
            "tf_variables": [{ "name": "name", "type": "string" }],
            "tf_outputs": [{ "name": "url" }],
            "source": SOURCE,
            "digest": digest
        }))
        .unwrap();

        let (resolved, diagnostics) = resolve_against(&parsed(), &[entry]);

        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert_eq!(resolved["site"].vendor_dir(), "./.modules/aaaaaaaaaaaa");
        assert_eq!(resolved["site"].outputs, vec!["url".to_string()]);
    }

    #[test]
    fn an_undescribed_package_is_reported() {
        let (resolved, diagnostics) = resolve_against(&parsed(), &[]);
        assert!(resolved.is_empty());
        assert_eq!(diagnostics[0].code, "module-not-in-catalog");
    }
}
