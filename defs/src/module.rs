use serde::{Deserialize, Serialize};

use crate::{oci::OciArtifactSet, ProviderResp, TfOutput, TfVariable};

#[allow(dead_code)]
pub fn get_module_identifier(module: &str, track: &str) -> String {
    format!("{}::{}", track, module)
}

#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct TfValidation {
    pub expression: String,
    pub message: String,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct ModuleStackData {
    pub modules: Vec<StackModule>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct StackModule {
    pub module: String,
    pub version: String,
    pub s3_key: String,
    #[serde(default)]
    pub track: String,
    /// The call's `source`, for an OCI package; a catalog module is identified by `module` and
    /// `version`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// `sha256:<hex>` of what was vendored: the zip for a catalog module, the manifest for an OCI
    /// package. Together these are the stack's module lock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    /// Where the call sits, by block label from the stack down: `site` for a
    /// call in the stack, `site.cdn` for one inside the package `site` pulled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// A module OpenTofu would download for a call, taken from the mirror instead.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Eq)]
pub struct CachedModule {
    /// OpenTofu's key for the call from the module's (or stack's) root: `site`, `edge.cdn`.
    pub key: String,
    /// The `source` as written; OpenTofu uses the copy only while the call still says this.
    pub source: String,
    /// For a module registry address, the version it resolved to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub package: CachedPackage,
    /// The module's directory in the package; empty for its root.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub dir: String,
}

/// What the runner fetches for a cached module, and checks it against.
/// A published module as an OpenTofu module package, which plain OpenTofu installs from `oci://`.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Eq)]
pub struct ModulePackage {
    /// `oci://<registry>/<repository>?tag=<version>`, as a call writes it.
    pub source: String,
    /// `sha256:<hex>` of the manifest the tag pointed at when the version was published.
    pub digest: String,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct CachedPackage {
    /// `oci`: an OpenTofu module package, whose manifest is at `key` and whose
    /// zip is the blob it names, beside it. `zip`: a zip at `key`.
    pub kind: String,
    /// `sha256:<hex>` of the manifest, or of the zip.
    pub digest: String,
    /// Where it is in the modules storage, usually `mirror/sha256/<hex>`.
    pub key: String,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
pub struct TfRequiredProvider {
    pub name: String,
    pub version: String,
    pub source: String,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
pub struct TfLockProvider {
    pub source: String,
    pub version: String,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
pub struct ModuleDiffAddition {
    pub path: String,
    pub value: serde_json::Value,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
pub struct ModuleDiffRemoval {
    pub path: String,
    pub value: serde_json::Value,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
pub struct ModuleDiffChange {
    pub path: String,
    pub old_value: serde_json::Value,
    pub new_value: serde_json::Value,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct ModuleVersionDiff {
    pub added: Vec<ModuleDiffAddition>,
    pub changed: Vec<ModuleDiffChange>,
    pub removed: Vec<ModuleDiffRemoval>,
    pub previous_version: String,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Deserialize, Serialize, Clone, Debug, Default)]
pub struct ModuleResp {
    pub track: String,
    pub track_version: String,
    pub version: String,
    pub timestamp: String,
    #[serde(rename = "module_name")]
    pub module_name: String,
    pub module: String,
    pub module_type: String,
    pub description: String,
    pub reference: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    #[serde(deserialize_with = "deserialize_module_manifest")]
    pub manifest: ModuleManifest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub module_path: Option<String>,
    pub tf_variables: Vec<TfVariable>,
    pub tf_outputs: Vec<TfOutput>,
    #[serde(default)]
    pub tf_providers: Vec<ProviderResp>,
    #[serde(default)]
    pub tf_required_providers: Vec<TfRequiredProvider>,
    #[serde(default)]
    pub tf_lock_providers: Vec<TfLockProvider>,
    #[serde(default)]
    pub tf_extra_environment_variables: Vec<String>,
    pub s3_key: String,
    /// `sha256:<hex>` of the zip at `s3_key`. Absent on versions published before digests were
    /// recorded; those are read without a check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    pub oci_artifact_set: Option<OciArtifactSet>,
    pub stack_data: Option<ModuleStackData>,
    /// Every module it calls that is not inside it, at any depth, as bundled at publish. A stack
    /// keeps the same in `stack_data`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bundled_modules: Vec<StackModule>,
    /// The modules OpenTofu installs for its calls, as resolved at publish. The runner checks each
    /// digest and puts it where `tofu init` looks, so nothing is downloaded at deploy time.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub module_cache: Vec<CachedModule>,
    /// Where publishing pushed the module as an OpenTofu module package, if it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<ModulePackage>,
    pub version_diff: Option<ModuleVersionDiff>,
    pub cpu: String,
    pub memory: String,
    #[serde(default)]
    pub deprecated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deprecated_message: Option<String>,
}

pub fn deserialize_module_manifest<'de, D>(deserializer: D) -> Result<ModuleManifest, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val = Deserialize::deserialize(deserializer)?;
    let env = "aws"; // TODO: std::env::var("ENV").unwrap_or("aws".to_string());

    // Since Storage Database does not support map types, we need to deserialize the manifest as a string and then parse it
    // However AWS does support map types, so we can directly deserialize the manifest as a map
    match env {
        "aws" => {
            if let serde_json::Value::Object(map) = val {
                serde_json::from_value(serde_json::Value::Object(map))
                    .map_err(serde::de::Error::custom)
            } else {
                Err(serde::de::Error::custom(
                    "Expected a JSON object for AWS manifest",
                ))
            }
        }
        "azure" => {
            if let serde_json::Value::String(str) = val {
                serde_json::from_str(&str).map_err(serde::de::Error::custom)
            } else {
                Err(serde::de::Error::custom(
                    "Expected a JSON string for Azure manifest",
                ))
            }
        }
        _ => Err(serde::de::Error::custom("Invalid ENV value")),
    }
}

impl ModuleResp {
    pub fn module_path(&self) -> String {
        if let Some(module_path) = self.module_path.clone() {
            return module_path.clone();
        }
        return format!("{}-{}", self.module_name, self.version);
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Deserialize, Serialize, Clone, Debug, Default)]
pub struct ModuleManifest {
    pub metadata: Metadata,
    #[serde(rename = "apiVersion")]
    pub api_version: String,
    pub kind: String,
    pub spec: ModuleSpec,
}

impl ModuleManifest {
    /// Runs all module manifest validations (metadata name, spec module name, kind, and name consistency).
    pub fn validate_all(&self) -> Result<(), String> {
        self.metadata.validate_name()?;
        self.spec.validate_module_name()?;
        self.validate_name_consistency()?;
        self.validate_kind()?;
        Ok(())
    }

    /// Validates that `metadata.name` equals lowercase of `spec.moduleName`.
    pub fn validate_name_consistency(&self) -> Result<(), String> {
        stack_compose::manifest::check_name_consistency(
            stack_compose::ManifestKind::Module,
            &self.metadata.name,
            &self.spec.module_name,
        )
    }

    /// Validates `kind` field: must be `"Module"`.
    pub fn validate_kind(&self) -> Result<(), String> {
        stack_compose::manifest::check_kind(stack_compose::ManifestKind::Module, &self.kind)
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct ModuleExample {
    pub name: String,
    pub description: String,
    pub variables: serde_yaml::Value,
}

// This struct represents the actual spec part of the manifest
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Deserialize, Serialize, Clone, Debug, Default)]
pub struct ModuleSpec {
    #[serde(rename = "moduleName")]
    pub module_name: String,
    pub version: Option<String>,
    pub description: String,
    pub reference: String,
    pub examples: Option<Vec<ModuleExample>>,
    pub cpu: Option<String>,
    pub memory: Option<String>,
    #[serde(default)]
    pub providers: Vec<Provider>,
}

impl ModuleSpec {
    /// Validates `spec.moduleName`: must start with uppercase and contain only alphanumeric characters.
    pub fn validate_module_name(&self) -> Result<(), String> {
        stack_compose::manifest::check_display_name(
            stack_compose::ManifestKind::Module,
            &self.module_name,
        )
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct Metadata {
    pub name: String,
    // pub group: String,
}

impl Metadata {
    /// Validates `metadata.name`: must match `^[a-z][a-z0-9]+$` (lowercase letter then lowercase/digits).
    pub fn validate_name(&self) -> Result<(), String> {
        stack_compose::manifest::check_metadata_name(
            stack_compose::ManifestKind::Module,
            &self.name,
        )
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Provider {
    pub name: String,
}

pub enum Casings {
    CamelCase,
    SnakeCase,
}
