//! Catalog data in the JSON shape of the API's `ModuleResp`. Every field is optional or defaulted
//! so a response gaining fields never breaks the browser.

use serde::Deserialize;
use stack_compose::{
    ModuleInterface, ModuleKind, ModuleVariable, OutputDetail, ResolvedModule, Type,
};

#[derive(Debug, Clone, Deserialize)]
pub struct CatalogEntry {
    /// Lowercase catalog id, e.g. `s3bucket`.
    pub module: String,
    /// Declared name, e.g. `S3Bucket`; the directory the code unpacks into.
    #[serde(default)]
    pub module_name: String,
    /// `"module"` or `"stack"`.
    #[serde(default)]
    pub module_type: String,
    #[serde(default)]
    pub track: String,
    pub version: String,
    #[serde(default)]
    pub tf_variables: Vec<CatalogVariable>,
    #[serde(default)]
    pub tf_outputs: Vec<CatalogOutput>,
    #[serde(default)]
    pub tf_extra_environment_variables: Vec<String>,
    #[serde(default)]
    pub manifest: CatalogManifest,
    /// The `oci://` address, when the entry came from an OCI registry rather than the catalog.
    #[serde(default)]
    pub source: Option<String>,
    /// `sha256:<hex>`; for an OCI package, of the manifest it was read from.
    #[serde(default)]
    pub digest: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CatalogVariable {
    pub name: String,
    #[serde(rename = "type", default)]
    pub variable_type: Option<serde_json::Value>,
    /// `None` is no default; `Some(Null)` is an explicit null default, which can make it required.
    #[serde(default, deserialize_with = "deserialize_default")]
    pub default: Option<serde_json::Value>,
    #[serde(default = "default_true")]
    pub nullable: bool,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub sensitive: bool,
}

fn default_true() -> bool {
    true
}

/// serde reads a JSON `null` as `None`; this keeps an explicit `null` default as `Some(Null)`.
fn deserialize_default<'de, D>(deserializer: D) -> Result<Option<serde_json::Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    serde_json::Value::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone, Deserialize)]
pub struct CatalogOutput {
    pub name: String,
    /// The `value` expression; OpenTofu outputs declare no type, so it is the only hint to one.
    #[serde(default)]
    pub value: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub sensitive: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct CatalogManifest {
    #[serde(default)]
    pub spec: CatalogSpec,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct CatalogSpec {
    #[serde(default)]
    pub providers: Vec<CatalogProvider>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CatalogProvider {
    pub name: String,
}

impl CatalogVariable {
    /// Mirrors `env_defs::TfVariable::required`, which cannot build for wasm.
    pub fn required(&self) -> bool {
        match &self.default {
            None => true,
            Some(serde_json::Value::Null) if !self.nullable => true,
            Some(_) => false,
        }
    }
}

impl CatalogEntry {
    /// Output types are inferred from their expression against the module's inputs, else `any`.
    pub fn interface(&self) -> ModuleInterface {
        ModuleInterface::declared(
            self.tf_variables.iter().map(|variable| {
                let declared = variable
                    .variable_type
                    .as_ref()
                    .map(Type::from_json)
                    .unwrap_or(Type::Any);
                (variable.name.clone(), declared, variable.required())
            }),
            self.tf_outputs
                .iter()
                .map(|output| (output.name.clone(), output.value.clone())),
        )
    }

    /// Falls back to the semver prerelease, where InfraWeave encodes the track.
    pub fn effective_track(&self) -> String {
        if !self.track.is_empty() {
            return self.track.clone();
        }
        match self.version.split_once('-') {
            Some((_, rest)) => rest.split('+').next().unwrap_or("stable").to_string(),
            None => "stable".to_string(),
        }
    }

    pub fn to_resolved(&self) -> ResolvedModule {
        ResolvedModule {
            vendor_path: None,
            kind: if self.module_type == "stack" {
                ModuleKind::Stack
            } else {
                ModuleKind::Module
            },
            module: self.module.clone(),
            module_name: if self.module_name.is_empty() {
                self.module.clone()
            } else {
                self.module_name.clone()
            },
            track: self.effective_track(),
            version: self.version.clone(),
            variables: self
                .tf_variables
                .iter()
                .map(|v| ModuleVariable {
                    name: v.name.clone(),
                    required: v.required(),
                    variable_type: v
                        .variable_type
                        .as_ref()
                        .and_then(|declared| declared.as_str().map(str::to_string)),
                    default: v.default.clone(),
                    nullable: v.nullable,
                    sensitive: v.sensitive,
                    description: v.description.clone(),
                })
                .collect(),
            outputs: self.tf_outputs.iter().map(|o| o.name.clone()).collect(),
            output_details: self
                .tf_outputs
                .iter()
                .map(|o| {
                    (
                        o.name.clone(),
                        OutputDetail {
                            description: o.description.clone(),
                            sensitive: o.sensitive,
                        },
                    )
                })
                .collect(),
            providers: self
                .manifest
                .spec
                .providers
                .iter()
                .map(|p| p.name.clone())
                .collect(),
            environment_variables: self.tf_extra_environment_variables.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn entry(json: serde_json::Value) -> CatalogEntry {
        serde_json::from_value(json).expect("deserializes")
    }

    #[test]
    fn an_api_response_deserializes_without_reshaping() {
        let e = entry(serde_json::json!({
            "module": "s3bucket",
            "module_name": "S3Bucket",
            "module_type": "module",
            "track": "dev",
            "version": "0.1.3-dev",
            "timestamp": "2026-01-01T00:00:00Z",
            "s3_key": "s3bucket/s3bucket-0.1.3-dev.zip",
            "description": "unused",
            "tf_variables": [
                { "name": "bucket_name", "type": "string", "nullable": true },
                { "name": "tags", "type": "map(string)", "default": {}, "nullable": true }
            ],
            "tf_outputs": [{ "name": "bucket_arn", "value": "", "description": "" }],
            "tf_extra_environment_variables": ["INFRAWEAVE_DEPLOYMENT_ID"],
            "manifest": { "spec": { "providers": [{ "name": "aws-6" }] } }
        }));

        let resolved = e.to_resolved();
        assert_eq!(resolved.vendor_dir(), "./S3Bucket-0.1.3-dev");
        assert_eq!(resolved.kind, ModuleKind::Module);
        assert_eq!(resolved.outputs, vec!["bucket_arn".to_string()]);
        assert_eq!(resolved.providers, vec!["aws-6".to_string()]);
        assert_eq!(
            resolved.environment_variables,
            vec!["INFRAWEAVE_DEPLOYMENT_ID".to_string()]
        );
        assert_eq!(
            resolved.variables,
            vec![
                ModuleVariable::required("bucket_name").of_type("string"),
                ModuleVariable::optional("tags")
                    .of_type("map(string)")
                    .with_default(serde_json::json!({})),
            ]
        );
    }

    #[test]
    fn a_missing_default_means_required() {
        let v: CatalogVariable =
            serde_json::from_value(serde_json::json!({ "name": "a" })).expect("ok");
        assert_eq!(v.default, None, "an absent default must stay absent");
        assert!(v.required());
    }

    #[test]
    fn an_absent_default_is_distinguishable_from_an_explicit_null() {
        let absent: CatalogVariable =
            serde_json::from_value(serde_json::json!({ "name": "a" })).expect("ok");
        let explicit: CatalogVariable =
            serde_json::from_value(serde_json::json!({ "name": "a", "default": null }))
                .expect("ok");

        assert_eq!(absent.default, None);
        assert_eq!(explicit.default, Some(serde_json::Value::Null));
    }

    #[test]
    fn an_explicit_null_default_is_required_only_when_not_nullable() {
        let nullable: CatalogVariable =
            serde_json::from_value(serde_json::json!({ "name": "a", "default": null }))
                .expect("ok");
        assert!(!nullable.required());

        let not_nullable: CatalogVariable = serde_json::from_value(
            serde_json::json!({ "name": "a", "default": null, "nullable": false }),
        )
        .expect("ok");
        assert!(not_nullable.required());
    }

    #[test]
    fn a_stack_entry_is_projected_as_a_stack() {
        let e = entry(serde_json::json!({
            "module": "networking",
            "module_name": "Networking",
            "module_type": "stack",
            "version": "3.0.0-dev"
        }));
        assert!(e.to_resolved().is_stack());
    }

    #[test]
    fn the_track_falls_back_to_the_version_prerelease() {
        for (version, expected) in [
            ("0.1.3-dev", "dev"),
            ("0.0.36-dev+test.10", "dev"),
            ("1.0.0", "stable"),
        ] {
            let e = entry(serde_json::json!({ "module": "m", "version": version }));
            assert_eq!(e.effective_track(), expected, "for {version}");
        }
    }

    #[test]
    fn an_explicit_track_wins_over_the_prerelease() {
        let e = entry(serde_json::json!({
            "module": "m", "version": "1.0.0", "track": "stable"
        }));
        assert_eq!(e.effective_track(), "stable");
    }
}
