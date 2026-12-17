//! Parsing of the `source` argument on a `module` block.
//!
//! Two spellings resolve to a published InfraWeave module:
//!
//! * registry — `source = "registry.example.com/module/s3bucket/aws"` with a
//!   `version` argument. This is the standard module registry syntax, which
//!   OpenTofu and Terraform both speak, so `tofu init`, editors and linters all
//!   work against a checkout. The `module` namespace is what marks it as ours —
//!   nothing else publishes under it — so any host is accepted unless
//!   [`ComposeConfig::registry_hosts`] narrows it to a list.
//! * shorthand — `source = "infraweave::dev/s3bucket"` with a separate
//!   `version` argument, or `source = "infraweave::dev/s3bucket/0.1.3"` with the
//!   version inline. Always available, needs no registry to be running.
//!
//! The registry form names no track, because a module registry address has no
//! room for one and inventing a segment would make it something only InfraWeave
//! could read. The track comes from the version instead — `0.3.4-dev` is the dev
//! track, `0.0.2` is stable — which is where InfraWeave has always encoded it.
//! See [`crate::version::track_of_constraint`]. The shorthand keeps its track
//! segment, since that spelling is ours to define.
//!
//! A module package in any OCI registry is called as OpenTofu 1.10 spells it:
//! `source = "oci://<registry>/<repository>?tag=<tag>"`.

use serde::{Deserialize, Serialize};

use crate::ComposeConfig;

pub const INFRAWEAVE_SCHEME: &str = "infraweave::";

pub const OCI_SCHEME: &str = "oci://";

/// Marks a registry address as InfraWeave's: `<host>/module/<name>/<system>`.
pub const MODULE_NAMESPACE: &str = "module";

/// The `<system>` segment for a module that names no provider of its own.
pub const DEFAULT_SYSTEM: &str = "infraweave";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ModuleSource {
    /// Resolved and vendored at publish time.
    InfraWeave(InfraWeaveSource),
    /// Pulled and vendored at publish time.
    Oci(OciSource),
    /// A relative path inside the stack directory; travels in the zip as-is.
    Local(String),
    /// Git, https or the public registry; rejected at publish, since `tofu init` runs offline.
    Foreign(String),
}

/// A reference to a module in the InfraWeave catalog, before version resolution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InfraWeaveSource {
    /// Only the shorthand names a track; use [`crate::parse::ModuleCall::track`] for what a call
    /// resolves against.
    pub track: Option<String>,
    pub module: String,
    /// From the three-segment shorthand; mutually exclusive with the `version` argument.
    pub inline_version: Option<String>,
    pub registry_host: Option<String>,
    /// Carried for round-tripping; resolution does not use it.
    pub system: Option<String>,
    pub raw: String,
}

/// Written as OpenTofu 1.10+ writes it, so the same `source` works in plain OpenTofu.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OciSource {
    /// Host, with its port if it has one.
    pub registry: String,
    pub repository: String,
    pub subdir: Option<String>,
    pub reference: OciReference,
    pub raw: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum OciReference {
    /// Resolved to a digest at publish; `latest` when the address names no tag or digest.
    Tag(String),
    Digest(String),
}

impl OciSource {
    pub fn name(&self) -> &str {
        self.repository
            .rsplit('/')
            .next()
            .unwrap_or(&self.repository)
    }

    /// Named by digest, since two registries can both publish a `static-site` tagged `1.2.0`.
    pub fn package_dir(digest: &str) -> String {
        let hex = digest.split_once(':').map_or(digest, |(_, hex)| hex);
        format!(".modules/{}", &hex[..hex.len().min(12)])
    }

    /// The `source` a call to this package is rewritten to once it is vendored.
    pub fn vendor_path(&self, digest: &str) -> String {
        let package = Self::package_dir(digest);
        match &self.subdir {
            Some(subdir) => format!("./{package}/{subdir}"),
            None => format!("./{package}"),
        }
    }
}

/// Sources that are not InfraWeave's come back as [`ModuleSource::Foreign`], not as an error.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SourceError {
    #[error("source \"{raw}\" is not a valid OCI address: {reason}")]
    InvalidOci { raw: String, reason: String },
    #[error("source \"{0}\" is not a valid InfraWeave module source; expected \"infraweave::<track>/<module>\" or \"infraweave::<track>/<module>/<version>\"")]
    MalformedShorthand(String),
    #[error("source \"{raw}\" has an empty {segment} segment")]
    EmptySegment { raw: String, segment: &'static str },
}

pub fn parse_module_source(raw: &str, cfg: &ComposeConfig) -> Result<ModuleSource, SourceError> {
    if let Some(rest) = raw.strip_prefix(INFRAWEAVE_SCHEME) {
        return parse_shorthand(raw, rest);
    }

    if let Some(rest) = raw.strip_prefix(OCI_SCHEME) {
        return parse_oci(raw, rest).map(ModuleSource::Oci);
    }

    if raw.starts_with("./") || raw.starts_with("../") {
        return Ok(ModuleSource::Local(raw.to_string()));
    }

    let segments: Vec<&str> = raw.split('/').collect();
    if segments.len() == 4
        && segments[1] == MODULE_NAMESPACE
        && cfg.accepts_registry_host(segments[0])
    {
        for (segment, name) in [(segments[2], "module"), (segments[3], "system")] {
            if segment.is_empty() {
                return Err(SourceError::EmptySegment {
                    raw: raw.to_string(),
                    segment: name,
                });
            }
        }
        return Ok(ModuleSource::InfraWeave(InfraWeaveSource {
            track: None,
            module: segments[2].to_string(),
            inline_version: None,
            registry_host: Some(segments[0].to_string()),
            system: Some(segments[3].to_string()),
            raw: raw.to_string(),
        }));
    }

    Ok(ModuleSource::Foreign(raw.to_string()))
}

/// Registry form when a host is configured, since plain `tofu init` resolves it; otherwise the
/// shorthand, the only form with room for `track`. `provider` sets the target-system segment.
pub fn module_source(
    cfg: &ComposeConfig,
    track: &str,
    module: &str,
    provider: Option<&str>,
) -> String {
    match cfg.registry_hosts.first() {
        Some(host) => {
            let system = provider
                .map(target_system)
                .unwrap_or_else(|| DEFAULT_SYSTEM.to_string());
            format!("{host}/{MODULE_NAMESPACE}/{module}/{system}")
        }
        None => format!("{INFRAWEAVE_SCHEME}{track}/{module}"),
    }
}

/// `hashicorp/aws` (OpenTofu's spelling) and `aws-6` (InfraWeave's) both mean `aws`.
pub fn target_system(provider: &str) -> String {
    let name = provider.rsplit('/').next().unwrap_or(provider);
    let name = match name.rsplit_once('-') {
        Some((base, suffix)) if !base.is_empty() && suffix.chars().all(|c| c.is_ascii_digit()) => {
            base
        }
        _ => name,
    };
    if name.is_empty() {
        return DEFAULT_SYSTEM.to_string();
    }
    name.to_string()
}

fn parse_shorthand(raw: &str, rest: &str) -> Result<ModuleSource, SourceError> {
    let segments: Vec<&str> = rest.split('/').collect();
    let (track, module, inline_version) = match segments.as_slice() {
        [track, module] => (*track, *module, None),
        [track, module, version] => (*track, *module, Some((*version).to_string())),
        _ => return Err(SourceError::MalformedShorthand(raw.to_string())),
    };

    for (segment, name) in [(track, "track"), (module, "module")] {
        if segment.is_empty() {
            return Err(SourceError::EmptySegment {
                raw: raw.to_string(),
                segment: name,
            });
        }
    }
    if inline_version.as_deref() == Some("") {
        return Err(SourceError::EmptySegment {
            raw: raw.to_string(),
            segment: "version",
        });
    }

    Ok(ModuleSource::InfraWeave(InfraWeaveSource {
        track: Some(track.to_string()),
        module: module.to_string(),
        inline_version,
        registry_host: None,
        system: None,
        raw: raw.to_string(),
    }))
}

/// `<registry>/<repository>[//<subdir>][?tag=<tag> | ?digest=<digest>]`, after `oci://`.
fn parse_oci(raw: &str, rest: &str) -> Result<OciSource, SourceError> {
    let invalid = |reason: &str| SourceError::InvalidOci {
        raw: raw.to_string(),
        reason: reason.to_string(),
    };

    let (location, query) = rest.split_once('?').unwrap_or((rest, ""));
    let (address, subdir) = match location.split_once("//") {
        Some((address, subdir)) => (address, Some(subdir.trim_end_matches('/'))),
        None => (location, None),
    };
    let Some((registry, repository)) = address.split_once('/') else {
        return Err(invalid("expected oci://<registry>/<repository>"));
    };
    if registry.is_empty() || repository.is_empty() || repository.ends_with('/') {
        return Err(invalid("expected oci://<registry>/<repository>"));
    }
    if subdir == Some("") {
        return Err(invalid("the `//` sub-directory is empty"));
    }

    let mut tag = None;
    let mut digest = None;
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        match pair.split_once('=') {
            Some(("tag", value)) if !value.is_empty() => tag = Some(value),
            Some(("digest", value)) if !value.is_empty() => digest = Some(value),
            Some(("tag" | "digest", _)) => return Err(invalid("`tag` and `digest` need a value")),
            _ => {
                return Err(invalid(&format!(
                    "unknown argument `{pair}`; only `tag` or `digest` can be given"
                )))
            }
        }
    }

    let reference = match (tag, digest) {
        (Some(_), Some(_)) => {
            return Err(invalid(
                "only one of `tag` and `digest` can be given, as in OpenTofu",
            ))
        }
        (None, Some(digest)) => {
            // Publishing verifies the manifest against this; registries address them by sha256.
            let well_formed = digest.strip_prefix("sha256:").is_some_and(|hex| {
                hex.len() == 64 && hex.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f'))
            });
            if !well_formed {
                return Err(invalid(
                    "`digest` must be `sha256:` followed by 64 lowercase hex characters",
                ));
            }
            OciReference::Digest(digest.to_string())
        }
        (Some(tag), None) => OciReference::Tag(tag.to_string()),
        (None, None) => OciReference::Tag("latest".to_string()),
    };

    Ok(OciSource {
        registry: registry.to_string(),
        repository: repository.to_string(),
        subdir: subdir.map(str::to_string),
        reference,
        raw: raw.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn oci(raw: &str) -> OciSource {
        match parse_module_source(raw, &cfg()).unwrap() {
            ModuleSource::Oci(source) => source,
            other => panic!("{raw} parsed as {other:?}"),
        }
    }

    #[test]
    fn an_oci_address_names_registry_repository_and_tag() {
        let source = oci("oci://registry.acme.example:5000/modules/static-site?tag=1.2.0");
        assert_eq!(source.registry, "registry.acme.example:5000");
        assert_eq!(source.repository, "modules/static-site");
        assert_eq!(source.name(), "static-site");
        assert_eq!(source.reference, OciReference::Tag("1.2.0".to_string()));
        assert_eq!(source.subdir, None);
    }

    #[test]
    fn an_oci_address_without_tag_or_digest_asks_for_latest() {
        let source = oci("oci://registry.acme.example/modules/static-site");
        assert_eq!(source.reference, OciReference::Tag("latest".to_string()));
    }

    #[test]
    fn an_oci_address_can_pin_a_digest_and_name_a_subdirectory() {
        let digest = format!("sha256:{}", "a".repeat(64));
        let source = oci(&format!(
            "oci://registry.acme.example/net//modules/vpc?digest={digest}"
        ));
        assert_eq!(source.repository, "net");
        assert_eq!(source.subdir.as_deref(), Some("modules/vpc"));
        assert_eq!(source.reference, OciReference::Digest(digest.clone()));
        assert_eq!(
            source.vendor_path(&digest),
            "./.modules/aaaaaaaaaaaa/modules/vpc"
        );
    }

    #[test]
    fn an_oci_address_with_both_tag_and_digest_is_refused() {
        let raw = format!(
            "oci://registry.acme.example/net?tag=1&digest=sha256:{}",
            "a".repeat(64)
        );
        assert!(matches!(
            parse_module_source(&raw, &cfg()),
            Err(SourceError::InvalidOci { .. })
        ));
    }

    #[test]
    fn malformed_oci_addresses_are_refused() {
        for raw in [
            "oci://registry.acme.example",
            "oci:///net",
            "oci://registry.acme.example/net?version=1",
            "oci://registry.acme.example/net?digest=sha256:abc",
            "oci://registry.acme.example/net?tag=",
            "oci://registry.acme.example/net//?tag=1",
        ] {
            assert!(
                matches!(
                    parse_module_source(raw, &cfg()),
                    Err(SourceError::InvalidOci { .. })
                ),
                "{raw}"
            );
        }
    }

    fn cfg() -> ComposeConfig {
        ComposeConfig {
            registry_hosts: vec!["registry.example.com".to_string()],
        }
    }

    fn infraweave(raw: &str) -> InfraWeaveSource {
        match parse_module_source(raw, &cfg()).unwrap() {
            ModuleSource::InfraWeave(s) => s,
            other => panic!("expected an InfraWeave source, got {other:?}"),
        }
    }

    #[test]
    fn shorthand_without_version() {
        let s = infraweave("infraweave::dev/s3bucket");
        assert_eq!(s.track.as_deref(), Some("dev"));
        assert_eq!(s.module, "s3bucket");
        assert_eq!(s.inline_version, None);
        assert_eq!(s.registry_host, None);
    }

    #[test]
    fn shorthand_with_inline_version() {
        let s = infraweave("infraweave::stable/sqsqueue/2.1.0");
        assert_eq!(s.track.as_deref(), Some("stable"));
        assert_eq!(s.module, "sqsqueue");
        assert_eq!(s.inline_version.as_deref(), Some("2.1.0"));
    }

    #[test]
    fn registry_form_on_a_known_host() {
        let s = infraweave("registry.example.com/module/s3bucket/aws");
        assert_eq!(s.module, "s3bucket");
        assert_eq!(s.system.as_deref(), Some("aws"));
        assert_eq!(s.registry_host.as_deref(), Some("registry.example.com"));
        assert_eq!(s.inline_version, None);
        assert_eq!(
            s.track, None,
            "a registry address has no track segment; the version carries it"
        );
    }

    #[test]
    fn a_registry_address_has_to_use_the_module_namespace() {
        assert_eq!(
            parse_module_source("registry.example.com/dev/s3bucket/aws", &cfg()).unwrap(),
            ModuleSource::Foreign("registry.example.com/dev/s3bucket/aws".to_string())
        );
    }

    #[test]
    fn registry_form_on_an_unknown_host_is_foreign() {
        assert_eq!(
            parse_module_source("registry.terraform.io/hashicorp/consul/aws", &cfg()).unwrap(),
            ModuleSource::Foreign("registry.terraform.io/hashicorp/consul/aws".to_string())
        );
    }

    #[test]
    fn public_registry_shorthand_is_foreign() {
        assert_eq!(
            parse_module_source("hashicorp/consul/aws", &cfg()).unwrap(),
            ModuleSource::Foreign("hashicorp/consul/aws".to_string())
        );
    }

    #[test]
    fn relative_paths_are_local() {
        assert_eq!(
            parse_module_source("./vendored", &cfg()).unwrap(),
            ModuleSource::Local("./vendored".to_string())
        );
        assert_eq!(
            parse_module_source("../shared/net", &cfg()).unwrap(),
            ModuleSource::Local("../shared/net".to_string())
        );
    }

    #[test]
    fn git_sources_are_foreign() {
        let raw = "git::https://example.com/net.git";
        assert_eq!(
            parse_module_source(raw, &cfg()).unwrap(),
            ModuleSource::Foreign(raw.to_string())
        );
    }

    #[test]
    fn malformed_shorthand_is_an_error() {
        assert_eq!(
            parse_module_source("infraweave::s3bucket", &cfg()),
            Err(SourceError::MalformedShorthand(
                "infraweave::s3bucket".to_string()
            ))
        );
        assert_eq!(
            parse_module_source("infraweave::a/b/c/d", &cfg()),
            Err(SourceError::MalformedShorthand(
                "infraweave::a/b/c/d".to_string()
            ))
        );
    }

    #[test]
    fn empty_segments_are_an_error() {
        assert_eq!(
            parse_module_source("infraweave::/s3bucket", &cfg()),
            Err(SourceError::EmptySegment {
                raw: "infraweave::/s3bucket".to_string(),
                segment: "track"
            })
        );
    }

    #[test]
    fn a_source_is_written_in_registry_form_when_there_is_a_registry() {
        let cfg = ComposeConfig::with_registry_hosts(["registry.acme.com"]);
        assert_eq!(
            module_source(&cfg, "dev", "eks", Some("hashicorp/aws")),
            "registry.acme.com/module/eks/aws"
        );
        assert_eq!(
            module_source(&cfg, "dev", "eks", Some("aws-6")),
            "registry.acme.com/module/eks/aws"
        );
        assert_eq!(
            module_source(&cfg, "dev", "eks", None),
            "registry.acme.com/module/eks/infraweave"
        );
        // The track is not in the address; it rides on the version.
        assert_eq!(
            module_source(&cfg, "stable", "eks", Some("aws-6")),
            module_source(&cfg, "dev", "eks", Some("aws-6"))
        );
    }

    #[test]
    fn a_source_falls_back_to_the_shorthand_with_no_registry_configured() {
        assert_eq!(
            module_source(
                &ComposeConfig::default(),
                "dev",
                "eks",
                Some("hashicorp/aws")
            ),
            "infraweave::dev/eks"
        );
    }

    #[test]
    fn what_is_written_is_what_is_read_back() {
        let cfg = ComposeConfig::with_registry_hosts(["registry.acme.com"]);
        for provider in [Some("hashicorp/aws"), Some("aws-6"), None] {
            let raw = module_source(&cfg, "dev", "eks", provider);
            let parsed = parse_module_source(&raw, &cfg).expect("parses");
            let ModuleSource::InfraWeave(source) = parsed else {
                panic!("{raw} should be an InfraWeave module, got {parsed:?}");
            };
            assert_eq!(source.track, None);
            assert_eq!(source.module, "eks");
            assert_eq!(
                source.inline_version, None,
                "the version stays its own argument"
            );
            assert_eq!(source.registry_host.as_deref(), Some("registry.acme.com"));
        }

        let shorthand = module_source(&ComposeConfig::default(), "dev", "eks", None);
        let parsed = parse_module_source(&shorthand, &ComposeConfig::default()).expect("parses");
        assert!(matches!(parsed, ModuleSource::InfraWeave(_)));
    }

    #[test]
    fn a_target_system_is_the_provider_without_its_version() {
        assert_eq!(target_system("hashicorp/google"), "google");
        assert_eq!(target_system("azurerm-4"), "azurerm");
        assert_eq!(target_system("aws"), "aws");
        assert_eq!(target_system("vsphere-lab"), "vsphere-lab");
        assert_eq!(target_system(""), "infraweave");
    }

    #[test]
    fn an_unconfigured_installation_still_reads_its_own_addresses() {
        // Nobody set INFRAWEAVE_REGISTRY_HOSTS, but the editor wrote the host it talks to.
        let unconfigured = ComposeConfig::default();
        let s = match parse_module_source("infraweave.acme.com/module/eks/aws", &unconfigured) {
            Ok(ModuleSource::InfraWeave(source)) => source,
            other => panic!("expected an InfraWeave source, got {other:?}"),
        };
        assert_eq!(s.module, "eks");
        assert_eq!(s.registry_host.as_deref(), Some("infraweave.acme.com"));
    }

    #[test]
    fn the_namespace_is_what_keeps_other_registries_out() {
        let unconfigured = ComposeConfig::default();
        for raw in [
            "registry.terraform.io/hashicorp/consul/aws",
            "registry.terraform.io/terraform-aws-modules/vpc/aws",
        ] {
            assert_eq!(
                parse_module_source(raw, &unconfigured).unwrap(),
                ModuleSource::Foreign(raw.to_string()),
                "{raw}"
            );
        }
    }

    #[test]
    fn a_configured_host_list_narrows_what_is_accepted() {
        let cfg = ComposeConfig::with_registry_hosts(["registry.acme.com"]);
        assert!(matches!(
            parse_module_source("registry.acme.com/module/eks/aws", &cfg),
            Ok(ModuleSource::InfraWeave(_))
        ));
        assert_eq!(
            parse_module_source("registry.elsewhere.com/module/eks/aws", &cfg).unwrap(),
            ModuleSource::Foreign("registry.elsewhere.com/module/eks/aws".to_string())
        );
    }
}
