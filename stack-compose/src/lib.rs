//! Composition of InfraWeave stacks written in OpenTofu: [`parse_stack`], resolve each call to a
//! version (the caller's I/O), then [`compose`]. Parsing and composing are pure so the crate builds
//! for wasm and the web UI runs the same validator as the publisher.

pub mod claims;
pub mod compose;
pub mod connect;
pub mod edit;
pub mod graph;
pub mod interface;
pub mod manifest;
pub mod organize;
pub mod parse;
pub mod refs;
pub mod repeat;
pub mod solution;
pub mod source;
pub mod types;
pub mod validate;
pub mod version;

pub use claims::{
    authoring_mode, check_claim_example, claims_to_tf, claims_view, convert_to_opentofu,
    is_claim_file, parse_claims, tf_to_claims, validate_claims, AuthoringMode, Claim, ClaimModule,
    ClaimsStack, ClaimsView,
};
pub use compose::{
    compose, compose_with, ComposeError, Composition, ModuleKind, ModuleVariable, OutputDetail,
    ResolvedModule,
};
pub use connect::{Fit, ModuleInterface, Target};
pub use edit::{
    add_module, add_output, add_variable, remove_block, remove_block_attribute, remove_local,
    remove_module, remove_module_input, rename_block, rename_local, rename_module,
    set_block_attribute, set_local, set_module_input, set_module_repeat, set_module_version,
    set_output_value, EditError, InputValue, NewModule,
};
pub use graph::{Edge, EdgeKind, Graph, Node, NodeKind};
pub use interface::{
    claim_path, claim_variables, declared_interface, generated_interface, stack_interface,
    ExposedInput, GeneratedInterface, ReturnedOutput, StackInterface, INTERFACE_FIELD,
};
pub use manifest::{
    check_stack_example, claims_only_sections, is_manifest, required_kind, scaffold_manifest,
    validate_manifest, validate_manifest_as, ManifestKind, MODULE_MANIFEST, STACK_MANIFEST,
};
pub use organize::{conventional_file, organize};
pub use parse::{
    parse_stack, DeclaredLocal, DeclaredOutput, DeclaredVariable, MetaArguments, ModuleCall,
    ModuleInput, OtherBlock, ParseError, ParsedStack, SourceFile,
};
pub use refs::{ModuleUse, Reference};
pub use repeat::{Binding, RepeatCheck, RepeatFix, RepeatKind, Suggestion};
pub use solution::{naming, review, Candidate, Exposure, Naming, Port, Replacement, Review, Wire};
pub use source::{
    module_source, parse_module_source, target_system, InfraWeaveSource, ModuleSource,
    OciReference, OciSource, SourceError,
};
pub use types::{infer, infer_source, Type, TypeEnv};
pub use validate::{validate, Diagnostic, Severity};

/// Comma-separated registry hosts that belong to this installation; unset accepts any host.
pub const REGISTRY_HOSTS_ENV: &str = "INFRAWEAVE_REGISTRY_HOSTS";

/// Installation-specific settings that affect how sources are interpreted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ComposeConfig {
    /// Empty accepts any host: the `module` namespace, not the host, is what tells an InfraWeave
    /// module from a public-registry one.
    pub registry_hosts: Vec<String>,
}

impl ComposeConfig {
    /// An installation publishes modules from the host serving its API, so that host is the
    /// registry.
    pub fn for_api_endpoint(endpoint: &str) -> Self {
        let without_scheme = endpoint
            .split_once("://")
            .map(|(_, rest)| rest)
            .unwrap_or(endpoint);
        let host = without_scheme.split('/').next().unwrap_or_default();
        if host.is_empty() {
            return ComposeConfig::default();
        }
        ComposeConfig::with_registry_hosts([host])
    }

    pub fn with_registry_hosts<I, S>(hosts: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        ComposeConfig {
            registry_hosts: hosts.into_iter().map(Into::into).collect(),
        }
    }

    pub fn is_registry_host(&self, host: &str) -> bool {
        self.registry_hosts
            .iter()
            .any(|known| known.eq_ignore_ascii_case(host))
    }

    pub fn accepts_registry_host(&self, host: &str) -> bool {
        self.registry_hosts.is_empty() || self.is_registry_host(host)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn the_registry_is_the_api_host() {
        assert_eq!(
            ComposeConfig::for_api_endpoint("https://api.example.com/prod").registry_hosts,
            vec!["api.example.com".to_string()]
        );
        assert_eq!(
            ComposeConfig::for_api_endpoint("api.example.com").registry_hosts,
            vec!["api.example.com".to_string()]
        );
        assert_eq!(
            ComposeConfig::for_api_endpoint("").registry_hosts,
            Vec::<String>::new()
        );
    }

    #[test]
    fn registry_hosts_match_case_insensitively() {
        let cfg = ComposeConfig::with_registry_hosts(["Registry.Example.COM"]);
        assert!(cfg.is_registry_host("registry.example.com"));
        assert!(!cfg.is_registry_host("registry.terraform.io"));
    }

    #[test]
    fn an_unconfigured_installation_accepts_any_host() {
        let cfg = ComposeConfig::default();
        assert_eq!(cfg.registry_hosts, Vec::<String>::new());
        assert!(!cfg.is_registry_host("anything"));
        assert!(cfg.accepts_registry_host("anything"));
    }

    #[test]
    fn a_configured_installation_accepts_only_what_it_names() {
        let cfg = ComposeConfig::with_registry_hosts(["registry.example.com"]);
        assert!(cfg.accepts_registry_host("registry.example.com"));
        assert!(!cfg.accepts_registry_host("registry.elsewhere.com"));
    }
}
