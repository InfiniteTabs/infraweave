//! Pushes a published module to an OCI registry as an OpenTofu module package, so plain OpenTofu
//! installs it from `oci://` without InfraWeave.

use std::collections::BTreeMap;

use env_defs::{ModulePackage, ModuleResp};
use log::info;
use oci_client::{
    client::{ClientConfig, Config, ImageLayer},
    manifest::{OciImageManifest, OCI_IMAGE_MEDIA_TYPE},
    Client, Reference,
};
use stack_compose::{parse_module_source, ModuleSource, OciReference, OciSource};

use crate::errors::ModuleError;
use crate::interface::GenericCloudHandler;
use crate::logic::api_promote::track_of_version;
use crate::logic::oci_module::{
    module_package_layer, protocol_for, registry_auth, MODULE_PACKAGE_ARTIFACT_TYPE,
    MODULE_PACKAGE_LAYER_TYPE,
};
use crate::logic::stack_hcl::{compose_config, fetch_version};

/// Where publishing pushes modules, e.g. `ghcr.io/acme/modules`. Unset, nothing is pushed.
pub const MODULE_OCI_REPOSITORY_ENV: &str = "INFRAWEAVE_MODULE_OCI_REPOSITORY";

const EMPTY_CONFIG_TYPE: &str = "application/vnd.oci.empty.v1+json";

pub fn configured_repository() -> Option<String> {
    std::env::var(MODULE_OCI_REPOSITORY_ENV)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// OCI tags allow `[A-Za-z0-9_.-]`, so a version's `+build` becomes `_build`.
pub fn package_tag(version: &str) -> String {
    version.replace('+', "_")
}

struct Target {
    registry: String,
    repository: String,
    tag: String,
}

fn target(prefix: &str, module: &str, version: &str) -> Result<Target, ModuleError> {
    let prefix = prefix.trim_start_matches("oci://").trim_end_matches('/');
    match prefix.split_once('/') {
        Some((registry, path)) if !registry.is_empty() && !path.is_empty() => Ok(Target {
            registry: registry.to_string(),
            repository: format!("{path}/{module}"),
            tag: package_tag(version),
        }),
        _ => Err(ModuleError::ValidationError(format!(
            "{MODULE_OCI_REPOSITORY_ENV} must name a registry and a repository, e.g. \
             ghcr.io/acme/modules; it is `{prefix}`"
        ))),
    }
}

fn annotations(module: &ModuleResp) -> BTreeMap<String, String> {
    let mut annotations = BTreeMap::from([
        (
            "org.opencontainers.image.title".to_string(),
            module.module_name.clone(),
        ),
        (
            "org.opencontainers.image.version".to_string(),
            module.version.clone(),
        ),
    ]);
    if !module.description.is_empty() {
        annotations.insert(
            "org.opencontainers.image.description".to_string(),
            module.description.clone(),
        );
    }
    if module.reference.starts_with("https://") {
        annotations.insert(
            "org.opencontainers.image.source".to_string(),
            module.reference.clone(),
        );
    }
    annotations
}

/// The module as written: the published zip holds it under the module's directory, beside the
/// root InfraWeave deploys it with, which is no part of the module.
fn module_as_written(module: &ModuleResp, zip: &[u8]) -> Result<Vec<u8>, ModuleError> {
    let failed = |e: &dyn std::fmt::Display| {
        ModuleError::PublishError(format!(
            "Could not take {} {} out of its zip: {e}",
            module.module, module.version
        ))
    };
    let unpacked = tempfile::tempdir().map_err(|e| failed(&e))?;
    env_utils::unzip_vec_to(zip, unpacked.path()).map_err(|e| failed(&e))?;
    let dir = unpacked.path().join(module.module_dir());
    if !dir.is_dir() {
        return Err(failed(&format!("it has no {}/", module.module_dir())));
    }
    env_utils::zip_directory_deterministic(&dir).map_err(|e| failed(&e))
}

/// Pushes `zip` for `module` when [`MODULE_OCI_REPOSITORY_ENV`] is set.
pub async fn push_module_package(
    module: &ModuleResp,
    zip: &[u8],
) -> Result<Option<ModulePackage>, ModuleError> {
    match configured_repository() {
        Some(prefix) => push_to(&prefix, module, zip).await.map(Some),
        None => Ok(None),
    }
}

/// Pushes the module in the published `zip` as `<prefix>/<module>:<version>`. A tag already
/// holding it is kept as it is; one holding anything else is refused, since a published version
/// is never replaced.
pub(crate) async fn push_to(
    prefix: &str,
    module: &ModuleResp,
    zip: &[u8],
) -> Result<ModulePackage, ModuleError> {
    let target = target(prefix, &module.module, &module.version)?;
    let zip = &module_as_written(module, zip)?;
    let source = format!(
        "oci://{}/{}?tag={}",
        target.registry, target.repository, target.tag
    );
    let reference = Reference::with_tag(
        target.registry.clone(),
        target.repository.clone(),
        target.tag.clone(),
    );
    let failed = |what: &str, e: &dyn std::fmt::Display| {
        ModuleError::PublishError(format!("Could not {what} {source}: {e}"))
    };

    let auth = registry_auth(&target.registry);
    let client = Client::new(ClientConfig {
        protocol: protocol_for(&target.registry),
        ..Default::default()
    });
    let zip_digest = env_utils::sha256_digest(zip);

    if let Some(digest) = existing(&client, &reference, &auth, &zip_digest, &source).await? {
        info!("{source} already holds this module ({digest})");
        return Ok(ModulePackage { source, digest });
    }

    let config = Config::new(b"{}".to_vec(), EMPTY_CONFIG_TYPE.to_string(), None);
    let layer = ImageLayer::new(zip.to_vec(), MODULE_PACKAGE_LAYER_TYPE.to_string(), None);
    let mut manifest = OciImageManifest::build(
        std::slice::from_ref(&layer),
        &config,
        Some(annotations(module)),
    );
    manifest.media_type = Some(OCI_IMAGE_MEDIA_TYPE.to_string());
    manifest.artifact_type = Some(MODULE_PACKAGE_ARTIFACT_TYPE.to_string());

    client
        .push(&reference, &[layer], config, &auth, Some(manifest))
        .await
        .map_err(|e| failed("push", &e))?;

    // Read back, so the recorded digest is of what the registry holds.
    let digest = existing(&client, &reference, &auth, &zip_digest, &source)
        .await?
        .ok_or_else(|| failed("find what was pushed to", &"the tag is missing"))?;
    println!("Pushed {source} ({digest})");
    Ok(ModulePackage { source, digest })
}

/// The manifest digest when the tag already holds this zip; an error when it holds another.
async fn existing(
    client: &Client,
    reference: &Reference,
    auth: &oci_client::secrets::RegistryAuth,
    zip_digest: &str,
    source: &str,
) -> Result<Option<String>, ModuleError> {
    let Ok((raw, _)) = client
        .pull_manifest_raw(reference, auth, &[OCI_IMAGE_MEDIA_TYPE])
        .await
    else {
        return Ok(None);
    };
    let digest = env_utils::sha256_digest(&raw);
    let holds = serde_json::from_slice::<OciImageManifest>(&raw)
        .ok()
        .and_then(|manifest| {
            module_package_layer(&manifest)
                .ok()
                .map(|layer| layer.digest == zip_digest)
        })
        .unwrap_or(false);
    if holds {
        Ok(Some(digest))
    } else {
        Err(ModuleError::PublishError(format!(
            "{source} already exists with other content ({digest}); a published version is \
             never replaced"
        )))
    }
}

/// The catalog version publishing pushed as `source`'s tag, if it was one.
pub async fn published_version(
    handler: &GenericCloudHandler,
    source: &OciSource,
) -> Option<ModuleResp> {
    let OciReference::Tag(tag) = &source.reference else {
        return None;
    };
    let module = source.repository.rsplit('/').next()?;
    // Semver has no `_`, so it can only be a `+` that `package_tag` replaced.
    let version = tag.replace('_', "+");
    env_utils::semver_parse(&version).ok()?;
    let record = fetch_version(handler, module, &track_of_version(&version), &version)
        .await
        .ok()??;
    let pushed = record.package.as_ref()?;
    match parse_module_source(&pushed.source, &compose_config()) {
        Ok(ModuleSource::Oci(pushed))
            if pushed.registry == source.registry
                && pushed.repository == source.repository
                && pushed.reference == source.reference =>
        {
            Some(record)
        }
        _ => None,
    }
}

/// Whether `source`'s tag is one publishing pushed, pulled as `digest`. Publishing never moves
/// such a tag, so it pins its version as surely as a digest; one moved since is refused.
pub async fn published_tag(
    handler: &GenericCloudHandler,
    source: &OciSource,
    digest: &str,
) -> Result<bool, ModuleError> {
    let Some(record) = published_version(handler, source).await else {
        return Ok(false);
    };
    let pushed = record
        .package
        .unwrap_or_else(|| unreachable!("a published package"));
    if pushed.digest == digest {
        return Ok(true);
    }
    Err(ModuleError::ValidationError(format!(
        "{} is {} {} as InfraWeave published it, {}, but the tag now points at {digest}: it \
         was moved",
        source.raw, record.module, record.version, pushed.digest
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_module_is_pushed_under_the_prefix_by_name_and_version() {
        let ghcr = target("ghcr.io/acme/modules/", "s3bucket", "1.2.3-dev+7").unwrap();
        assert_eq!(ghcr.registry, "ghcr.io");
        assert_eq!(ghcr.repository, "acme/modules/s3bucket");
        assert_eq!(ghcr.tag, "1.2.3-dev_7");

        let local = target("oci://localhost:5000/modules", "site", "0.1.0").unwrap();
        assert_eq!(local.registry, "localhost:5000");
        assert_eq!(local.repository, "modules/site");

        assert!(target("ghcr.io", "site", "0.1.0").is_err());
    }
}

#[cfg(test)]
mod oci_registry_tests {
    //! Against a local registry:
    //! `docker run -d -p 5055:5000 registry:2`, then
    //! `INFRAWEAVE_TEST_OCI_REGISTRY=localhost:5055 cargo test -p env_common -- --ignored`.
    //! Without a stored InfraWeave login (e.g. `HOME=$(mktemp -d)`), which would send catalog
    //! lookups to the API instead of the test's catalog.

    use std::sync::Arc;

    use stack_compose::{parse_module_source, ComposeConfig, ModuleSource};

    use super::*;
    use crate::interface::TestCloudProvider;
    use crate::logic::oci_module::{pull_module_package, OCI_REGISTRIES_ENV};
    use crate::logic::stack_hcl::describe_oci_source;
    use crate::logic::vendor_plan::plan_directory;

    fn registry() -> String {
        std::env::var("INFRAWEAVE_TEST_OCI_REGISTRY").expect("INFRAWEAVE_TEST_OCI_REGISTRY")
    }

    fn module(version: &str) -> ModuleResp {
        ModuleResp {
            module: format!("pushed{}", std::process::id()),
            module_name: "Pushed".to_string(),
            module_type: "module".to_string(),
            track: "dev".to_string(),
            version: version.to_string(),
            description: "A module pushed by a test.".to_string(),
            // Where `zip_of` puts it, whatever the version.
            zip_dir: Some("Pushed-0.1.0-dev".to_string()),
            ..Default::default()
        }
    }

    /// As publishing zips it: the module in its directory, beside the root that deploys it.
    fn zip_of(main_tf: &str) -> Vec<u8> {
        let dir = tempfile::tempdir().unwrap();
        let module_dir = dir.path().join("Pushed-0.1.0-dev");
        std::fs::create_dir_all(&module_dir).unwrap();
        std::fs::write(module_dir.join("main.tf"), main_tf).unwrap();
        std::fs::write(
            dir.path().join("main.tf"),
            "module \"pushed\" {\n  source = \"./Pushed-0.1.0-dev\"\n}\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("providers.tf"), "provider \"aws\" {}\n").unwrap();
        env_utils::zip_directory_deterministic(dir.path()).unwrap()
    }

    #[tokio::test]
    #[ignore = "needs a local OCI registry"]
    async fn oci_registry_a_published_module_is_an_opentofu_module_package() {
        let prefix = format!("{}/modules", registry());
        let zip = zip_of("variable \"name\" {}\n");
        let module = module("0.1.0-dev");

        let package = push_to(&prefix, &module, &zip).await.expect("pushes");
        assert!(
            package
                .source
                .ends_with(&format!("/modules/{}?tag=0.1.0-dev", module.module)),
            "{}",
            package.source
        );

        // What OpenTofu reads: the right artifact type, one zip layer, these bytes.
        let ModuleSource::Oci(source) =
            parse_module_source(&package.source, &ComposeConfig::default()).unwrap()
        else {
            panic!("an oci source");
        };
        let pulled = pull_module_package(&source).await.expect("pulls");
        assert_eq!(pulled.digest, package.digest);
        // The module as written, at the package's root, without the root that deploys it.
        let files = env_utils::read_tf_files_from_zip(&pulled.zip).unwrap();
        assert_eq!(
            files,
            vec![("main.tf".to_string(), "variable \"name\" {}\n".to_string())]
        );

        // Publishing the same module again finds it there.
        let again = push_to(&prefix, &module, &zip).await.expect("idempotent");
        assert_eq!(again, package);

        // Other content under a published version is refused.
        let error = push_to(&prefix, &module, &zip_of("variable \"other\" {}\n"))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("never replaced"), "{error}");
    }

    /// A catalog holding `record` and nothing else.
    fn catalog_with(record: ModuleResp) -> GenericCloudHandler {
        let mut provider = TestCloudProvider::new();
        provider
            .expect_get_module_version()
            .returning(move |module, track, version| {
                Ok(
                    (module == record.module && track == record.track && version == record.version)
                        .then(|| record.clone()),
                )
            });
        GenericCloudHandler::with_provider(Arc::new(provider), None)
    }

    #[tokio::test]
    #[ignore = "needs a local OCI registry"]
    async fn oci_registry_a_published_tag_pins_its_version_until_it_is_moved() {
        let prefix = format!("{}/modules", registry());
        let mut record = module("0.2.0-dev");
        let package = push_to(&prefix, &record, &zip_of("variable \"name\" {}\n"))
            .await
            .expect("pushes");
        record.package = Some(package.clone());
        let handler = catalog_with(record.clone());

        // Described from the catalog, with no registry allowed for pulling.
        std::env::remove_var(OCI_REGISTRIES_ENV);
        let described = describe_oci_source(&handler, &package.source)
            .await
            .expect("described from the catalog");
        assert_eq!(described.version, "0.2.0-dev");
        assert_eq!(described.digest.as_deref(), Some(package.digest.as_str()));

        // A module calling it by its tag is published without a warning about the tag.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("main.tf"),
            format!("module \"dep\" {{\n  source = \"{}\"\n}}\n", package.source),
        )
        .unwrap();
        let plan = plan_directory(&handler, dir.path(), "web")
            .await
            .expect("plans");
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);

        // Pointed at other content by hand, the tag is refused.
        let other = push_to(
            &prefix,
            &module("0.2.0-dev.moved"),
            &zip_of("variable \"other\" {}\n"),
        )
        .await
        .expect("pushes");
        let ModuleSource::Oci(target) =
            parse_module_source(&package.source, &ComposeConfig::default()).unwrap()
        else {
            panic!("an oci source");
        };
        let client = Client::new(ClientConfig {
            protocol: protocol_for(&target.registry),
            ..Default::default()
        });
        let auth = registry_auth(&target.registry);
        let moved_from = Reference::with_digest(
            target.registry.clone(),
            target.repository.clone(),
            other.digest.clone(),
        );
        let (raw, _) = client
            .pull_manifest_raw(&moved_from, &auth, &[OCI_IMAGE_MEDIA_TYPE])
            .await
            .unwrap();
        let version_tag = Reference::with_tag(
            target.registry.clone(),
            target.repository.clone(),
            "0.2.0-dev".to_string(),
        );
        client
            .push_manifest_raw(&version_tag, raw, OCI_IMAGE_MEDIA_TYPE.parse().unwrap())
            .await
            .unwrap();

        let error = match plan_directory(&handler, dir.path(), "web").await {
            Ok(_) => panic!("a moved tag is refused"),
            Err(e) => e.to_string(),
        };
        assert!(error.contains("was moved"), "{error}");
    }
}
