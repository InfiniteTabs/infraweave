//! Pulls OpenTofu module packages (what OpenTofu 1.10+ installs from `oci://`) from OCI registries,
//! checked against their digests, so the runner never contacts the registry.

use docker_credential::DockerCredential;
use log::{info, warn};
use oci_client::{
    client::{ClientConfig, ClientProtocol},
    manifest::{OciDescriptor, OciImageManifest, OCI_IMAGE_MEDIA_TYPE},
    secrets::RegistryAuth,
    Client, Reference,
};
use stack_compose::{OciReference, OciSource};

use crate::errors::ModuleError;

/// The `artifactType` OpenTofu requires of a module package.
pub const MODULE_PACKAGE_ARTIFACT_TYPE: &str = "application/vnd.opentofu.modulepkg";

pub const MODULE_PACKAGE_LAYER_TYPE: &str = "archive/zip";

/// Comma-separated registries the API may pull from for a user, with ports: `a.example,b:5000`.
pub const OCI_REGISTRIES_ENV: &str = "INFRAWEAVE_OCI_REGISTRIES";

/// The server fetches from a host someone named, so only listed registries are reached; anything
/// else could be inside the installation's own network. None are allowed until some are listed.
pub fn registry_allowed(registry: &str) -> bool {
    registry_listed(
        &std::env::var(OCI_REGISTRIES_ENV).unwrap_or_default(),
        registry,
    )
}

fn registry_listed(list: &str, registry: &str) -> bool {
    list.split(',')
        .map(str::trim)
        .any(|allowed| !allowed.is_empty() && allowed.eq_ignore_ascii_case(registry))
}

#[derive(Debug, Clone)]
pub struct OciModulePackage {
    /// Of the manifest: what `?digest=` pins and the stack records.
    pub digest: String,
    pub zip: Vec<u8>,
}

/// A tag resolves to whatever manifest it points at now; a digest must match it exactly.
pub async fn pull_module_package(source: &OciSource) -> Result<OciModulePackage, ModuleError> {
    let reference = match &source.reference {
        OciReference::Tag(tag) => Reference::with_tag(
            source.registry.clone(),
            source.repository.clone(),
            tag.clone(),
        ),
        OciReference::Digest(digest) => Reference::with_digest(
            source.registry.clone(),
            source.repository.clone(),
            digest.clone(),
        ),
    };
    let failed = |what: &str, e: &dyn std::fmt::Display| {
        ModuleError::ValidationError(format!("Could not {what} {}: {e}", source.raw))
    };

    let auth = registry_auth(&source.registry);
    let client = Client::new(ClientConfig {
        protocol: protocol_for(&source.registry),
        ..Default::default()
    });

    let (raw, _) = client
        .pull_manifest_raw(&reference, &auth, &[OCI_IMAGE_MEDIA_TYPE])
        .await
        .map_err(|e| failed("pull the manifest of", &e))?;
    // Computed from the bytes rather than taken from the registry's header.
    let digest = env_utils::sha256_digest(&raw);
    if let OciReference::Digest(pinned) = &source.reference {
        if pinned != &digest {
            return Err(ModuleError::ValidationError(format!(
                "{} pins {pinned}, but the registry returned a manifest with digest {digest}",
                source.raw
            )));
        }
    }

    let manifest: OciImageManifest =
        serde_json::from_slice(&raw).map_err(|e| failed("read the manifest of", &e))?;
    let layer = module_package_layer(&manifest)
        .map_err(|reason| ModuleError::ValidationError(format!("{}: {reason}", source.raw)))?;

    let mut zip = Vec::new();
    client
        .pull_blob(&reference, layer, &mut zip)
        .await
        .map_err(|e| failed("pull the module zip of", &e))?;
    env_utils::verify_digest(&zip, &layer.digest)
        .map_err(|e| failed("verify the module zip of", &e))?;

    info!("Pulled {} ({digest}, {} bytes)", source.raw, zip.len());
    Ok(OciModulePackage { digest, zip })
}

/// The rules OpenTofu applies, so a package publishing accepts is one `tofu init` installs.
pub fn module_package_layer(manifest: &OciImageManifest) -> Result<&OciDescriptor, String> {
    match manifest.artifact_type.as_deref() {
        Some(MODULE_PACKAGE_ARTIFACT_TYPE) => {}
        other => {
            return Err(format!(
                "not an OpenTofu module package: its artifactType is {}, not \
                 {MODULE_PACKAGE_ARTIFACT_TYPE}",
                other.map_or("missing".to_string(), |t| format!("`{t}`"))
            ))
        }
    }
    let mut zips = manifest
        .layers
        .iter()
        .filter(|layer| layer.media_type == MODULE_PACKAGE_LAYER_TYPE);
    match (zips.next(), zips.next()) {
        (Some(layer), None) => Ok(layer),
        (None, _) => Err(format!(
            "the package has no {MODULE_PACKAGE_LAYER_TYPE} layer holding the module"
        )),
        (Some(_), Some(_)) => Err(format!(
            "the package has more than one {MODULE_PACKAGE_LAYER_TYPE} layer; a module \
             package has exactly one"
        )),
    }
}

/// Credentials for `registry`, found where OpenTofu looks for them: Podman's
/// and Docker's config files, including their credential helpers. Anonymous
/// when there are none, which public repositories accept.
pub(crate) fn registry_auth(registry: &str) -> RegistryAuth {
    let found = docker_credential::get_podman_credential(registry)
        .or_else(|_| docker_credential::get_credential(registry));
    match found {
        Ok(DockerCredential::UsernamePassword(username, password)) => {
            RegistryAuth::Basic(username, password)
        }
        Ok(DockerCredential::IdentityToken(_)) => {
            warn!(
                "The stored login for {registry} is an identity token, which is not supported \
                 yet; pulling anonymously"
            );
            RegistryAuth::Anonymous
        }
        Err(_) => RegistryAuth::Anonymous,
    }
}

/// HTTPS, except for a local test registry on this machine.
pub(crate) fn protocol_for(registry: &str) -> ClientProtocol {
    let host = registry.split(':').next().unwrap_or(registry);
    if host == "localhost" || host == "127.0.0.1" {
        ClientProtocol::HttpsExcept(vec![registry.to_string()])
    } else {
        ClientProtocol::Https
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(json: serde_json::Value) -> OciImageManifest {
        serde_json::from_value(json).expect("a manifest")
    }

    fn layer(media_type: &str) -> serde_json::Value {
        serde_json::json!({
            "mediaType": media_type,
            "digest": format!("sha256:{}", "a".repeat(64)),
            "size": 1024
        })
    }

    fn package(layers: Vec<serde_json::Value>) -> serde_json::Value {
        serde_json::json!({
            "schemaVersion": 2,
            "mediaType": OCI_IMAGE_MEDIA_TYPE,
            "artifactType": MODULE_PACKAGE_ARTIFACT_TYPE,
            "config": {
                "mediaType": "application/vnd.oci.empty.v1+json",
                "digest": "sha256:44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a",
                "size": 2
            },
            "layers": layers
        })
    }

    #[test]
    fn only_listed_registries_are_allowed() {
        let list = "registry.acme.example, localhost:5055";
        assert!(registry_listed(list, "registry.acme.example"));
        assert!(registry_listed(list, "localhost:5055"));
        assert!(!registry_listed(list, "localhost"));
        assert!(!registry_listed(list, "169.254.169.254"));
        assert!(!registry_listed("", "registry.acme.example"));
    }

    #[test]
    fn a_module_package_yields_its_zip_layer() {
        let manifest = manifest(package(vec![layer("archive/zip")]));
        assert_eq!(
            module_package_layer(&manifest).unwrap().media_type,
            "archive/zip"
        );
    }

    #[test]
    fn a_container_image_is_not_a_module_package() {
        let mut json = package(vec![layer("archive/zip")]);
        json["artifactType"] = serde_json::Value::Null;
        let error = module_package_layer(&manifest(json)).unwrap_err();
        assert!(error.contains("not an OpenTofu module package"), "{error}");
    }

    #[test]
    fn a_package_needs_exactly_one_zip_layer() {
        assert!(module_package_layer(&manifest(package(vec![layer(
            "application/vnd.oci.image.layer.v1.tar+gzip"
        )])))
        .unwrap_err()
        .contains("no archive/zip layer"));
        assert!(module_package_layer(&manifest(package(vec![
            layer("archive/zip"),
            layer("archive/zip")
        ])))
        .unwrap_err()
        .contains("more than one"));
    }
}
