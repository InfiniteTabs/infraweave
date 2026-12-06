//! Keeps what the registry served for each OCI package (manifest, blobs, signatures, attestations)
//! under `mirror/sha256/<hex>`, so it can be checked or pushed again after the original changes.
//! The `MIRROR#<digest>` record is written after the objects, so a record means they are there.

use std::collections::{btree_map::Entry, BTreeMap};

use base64::engine::general_purpose::STANDARD as base64;
use base64::Engine;
use env_defs::{
    get_mirror_record_identifier, CloudProvider, MirrorRecord, MirroredArtifact, ModuleResp,
    MIRROR_RECORD_SORT_KEY,
};
use log::info;
use oci_client::{
    client::ClientConfig,
    manifest::{
        OciImageIndex, OciImageManifest, IMAGE_MANIFEST_MEDIA_TYPE, OCI_IMAGE_INDEX_MEDIA_TYPE,
        OCI_IMAGE_MEDIA_TYPE,
    },
    secrets::RegistryAuth,
    Client, Reference,
};
use serde_json::json;
use stack_compose::{parse_module_source, ModuleSource, OciReference, OciSource};

use crate::logic::api_module::mirror_key;
use crate::logic::oci_module::{module_package_layer, protocol_for, registry_auth};
use crate::logic::stack_hcl::compose_config;
use crate::{errors::ModuleError, interface::GenericCloudHandler};

/// cosign's tag-based artifacts beside the package: `sha256-<hex>.sig` and `sha256-<hex>.att`.
const COSIGN_TAGS: [(&str, &str); 2] = [("sig", "cosign-signature"), ("att", "cosign-attestation")];

#[derive(Debug, Clone)]
pub struct LockedPackage {
    pub source: OciSource,
    /// The manifest digest it was vendored at.
    pub digest: String,
}

/// The OCI packages a stack record's lock names, nested ones included, and those a module bundled.
pub fn locked_packages(module: &ModuleResp) -> Vec<LockedPackage> {
    let config = compose_config();
    module
        .stack_data
        .iter()
        .flat_map(|data| &data.modules)
        .chain(&module.bundled_modules)
        .filter_map(|entry| {
            let Ok(ModuleSource::Oci(source)) =
                parse_module_source(entry.source.as_deref()?, &config)
            else {
                return None;
            };
            Some(LockedPackage {
                source,
                digest: entry.digest.clone()?,
            })
        })
        .collect()
}

/// A package as the registry served it, with what refers to it.
#[derive(Debug, Clone)]
pub struct MirrorCopy {
    pub record: MirrorRecord,
    /// Every object to store, by digest.
    pub objects: BTreeMap<String, Vec<u8>>,
}

/// Signatures, attestations and the like, with every object they consist of, by digest.
#[derive(Debug, Clone, Default)]
pub struct Referrers {
    pub artifacts: Vec<MirroredArtifact>,
    pub objects: BTreeMap<String, Vec<u8>>,
}

fn client_for(source: &OciSource) -> (Client, RegistryAuth) {
    let client = Client::new(ClientConfig {
        protocol: protocol_for(&source.registry),
        ..Default::default()
    });
    (client, registry_auth(&source.registry))
}

fn package_reference(source: &OciSource, digest: &str) -> Reference {
    Reference::with_digest(
        source.registry.clone(),
        source.repository.clone(),
        digest.to_string(),
    )
}

/// Pulls the package and everything that refers to it, checking every object against its digest.
pub async fn pull_mirror_copy(source: &OciSource, digest: &str) -> Result<MirrorCopy, ModuleError> {
    let failed = |what: &str, e: &dyn std::fmt::Display| {
        ModuleError::ValidationError(format!(
            "Could not {what} {} ({digest}) for the mirror: {e}",
            source.raw
        ))
    };
    let (client, auth) = client_for(source);
    let reference = package_reference(source, digest);

    let (_, manifest, mut objects) = pull_artifact(&client, &auth, &reference, Some(digest))
        .await
        .map_err(|e| failed("pull", &e))?;
    let layer = module_package_layer(&manifest)
        .map_err(|reason| failed("mirror", &reason))?
        .clone();
    let size = objects.get(&layer.digest).map_or(0, |zip| zip.len() as u64);

    let referrers = referrers_with(&client, &auth, source, digest).await?;
    objects.extend(referrers.objects);

    Ok(MirrorCopy {
        record: MirrorRecord {
            digest: digest.to_string(),
            kind: "oci".to_string(),
            resolved: match &source.reference {
                OciReference::Tag(tag) => Some(tag.clone()),
                OciReference::Digest(_) => None,
            },
            source: source.raw.clone(),
            registry: source.registry.clone(),
            repository: source.repository.clone(),
            layer_digest: layer.digest.clone(),
            size,
            referrers: referrers.artifacts,
            mirrored_at: env_utils::get_timestamp(),
        },
        objects,
    })
}

async fn referrers_with(
    client: &Client,
    auth: &RegistryAuth,
    source: &OciSource,
    digest: &str,
) -> Result<Referrers, ModuleError> {
    let mut referrers = Referrers::default();
    for (kind, artifact) in referring_artifacts(client, auth, source, digest).await {
        let (artifact_digest, manifest, objects) = pull_artifact(client, auth, &artifact, None)
            .await
            .map_err(|e| {
                ModuleError::ValidationError(format!(
                    "Could not pull {artifact}, which refers to {} ({digest}): {e}",
                    source.raw
                ))
            })?;
        referrers.artifacts.push(MirroredArtifact {
            digest: artifact_digest,
            kind: manifest.artifact_type.clone().unwrap_or(kind),
            blobs: blob_digests(&manifest),
        });
        referrers.objects.extend(objects);
    }
    referrers.artifacts.sort_by(|a, b| a.digest.cmp(&b.digest));
    referrers.artifacts.dedup();
    Ok(referrers)
}

fn blob_digests(manifest: &OciImageManifest) -> Vec<String> {
    std::iter::once(&manifest.config)
        .chain(&manifest.layers)
        .map(|descriptor| descriptor.digest.clone())
        .collect()
}

/// Every object is checked against its digest; `expected` is the manifest's, when known.
async fn pull_artifact(
    client: &Client,
    auth: &RegistryAuth,
    reference: &Reference,
    expected: Option<&str>,
) -> anyhow::Result<(String, OciImageManifest, BTreeMap<String, Vec<u8>>)> {
    let (raw, _) = client
        .pull_manifest_raw(
            reference,
            auth,
            &[OCI_IMAGE_MEDIA_TYPE, IMAGE_MANIFEST_MEDIA_TYPE],
        )
        .await?;
    let digest = env_utils::sha256_digest(&raw);
    if let Some(expected) = expected.or(reference.digest()) {
        env_utils::verify_digest(&raw, expected)?;
    }
    let manifest: OciImageManifest = serde_json::from_slice(&raw)?;

    let mut objects = BTreeMap::from([(digest.clone(), raw.to_vec())]);
    for descriptor in std::iter::once(&manifest.config).chain(&manifest.layers) {
        let mut blob = Vec::new();
        client.pull_blob(reference, descriptor, &mut blob).await?;
        env_utils::verify_digest(&blob, &descriptor.digest)?;
        objects.insert(descriptor.digest.clone(), blob);
    }
    Ok((digest, manifest, objects))
}

/// The referrers API's list, or the OCI spec's fallback referrers tag where it has none, plus
/// cosign's tags; each with a kind to use if its manifest has no `artifactType`.
async fn referring_artifacts(
    client: &Client,
    auth: &RegistryAuth,
    source: &OciSource,
    digest: &str,
) -> Vec<(String, Reference)> {
    let at_tag =
        |tag: String| Reference::with_tag(source.registry.clone(), source.repository.clone(), tag);
    let at_digest = |digest: String| {
        Reference::with_digest(source.registry.clone(), source.repository.clone(), digest)
    };
    let fallback_tag = digest.replacen(':', "-", 1);

    let index = match client
        .pull_referrers(&at_digest(digest.to_string()), None)
        .await
    {
        Ok(index) => Some(index),
        Err(_) => match client
            .pull_manifest_raw(
                &at_tag(fallback_tag.clone()),
                auth,
                &[OCI_IMAGE_INDEX_MEDIA_TYPE],
            )
            .await
        {
            Ok((raw, _)) => serde_json::from_slice::<OciImageIndex>(&raw).ok(),
            Err(_) => None,
        },
    };

    let mut artifacts: Vec<(String, Reference)> = index
        .into_iter()
        .flat_map(|index| index.manifests)
        // Each referrer's own manifest names its artifactType.
        .map(|entry| ("referrer".to_string(), at_digest(entry.digest)))
        .collect();

    for (suffix, kind) in COSIGN_TAGS {
        let reference = at_tag(format!("{fallback_tag}.{suffix}"));
        // Most packages have none; a tag that is not there is not an error.
        if client.fetch_manifest_digest(&reference, auth).await.is_ok() {
            artifacts.push((kind.to_string(), reference));
        }
    }
    artifacts
}

async fn store(
    handler: &GenericCloudHandler,
    region: &str,
    copy: &MirrorCopy,
) -> Result<(), ModuleError> {
    let failed = |e: &dyn std::fmt::Display| {
        ModuleError::UploadModuleError(format!(
            "Failed to mirror {} ({}) in region {region}: {e}",
            copy.record.source, copy.record.digest,
        ))
    };
    for (digest, bytes) in &copy.objects {
        handler
            .upload_file_base64(&mirror_key(digest), "modules", &base64.encode(bytes))
            .await
            .map_err(|e| failed(&e))?;
    }

    let mut item = json!({
        "PK": get_mirror_record_identifier(&copy.record.digest),
        "SK": MIRROR_RECORD_SORT_KEY,
    });
    env_utils::merge_json_dicts(
        &mut item,
        &serde_json::to_value(&copy.record).map_err(|e| failed(&e))?,
    );
    handler
        .transact_write(&json!([{ "Put": { "TableName": "modules", "Item": item } }]))
        .await
        .map_err(|e| failed(&e))
}

/// The records, each object named by digest for the API to take from uploads.
pub fn mirror_payload(copies: &[MirrorCopy]) -> serde_json::Value {
    serde_json::Value::Array(
        copies
            .iter()
            .map(|copy| {
                json!({
                    "record": copy.record,
                    "objects": copy
                        .objects
                        .keys()
                        .map(|digest| (digest.clone(), serde_json::Value::Null))
                        .collect::<serde_json::Map<String, serde_json::Value>>(),
                })
            })
            .collect(),
    )
}

/// The objects a payload names, to be taken from uploads.
pub fn uploaded_objects(payload: Option<&serde_json::Value>) -> Vec<String> {
    payload
        .and_then(|p| p.as_array())
        .into_iter()
        .flatten()
        .flat_map(|entry| entry["objects"].as_object().into_iter().flatten())
        .map(|(digest, _)| digest.clone())
        .collect()
}

/// Each object's bytes are in `uploaded`, by digest. Refuses a copy whose objects do not match
/// their digests or that lacks what its record names.
pub fn mirror_copies_from_payload(
    payload: Option<&serde_json::Value>,
    uploaded: &BTreeMap<String, Vec<u8>>,
) -> Result<Vec<MirrorCopy>, ModuleError> {
    let invalid = |reason: String| ModuleError::ValidationError(format!("mirror: {reason}"));
    let mut copies = Vec::new();
    for entry in payload.and_then(|p| p.as_array()).into_iter().flatten() {
        let record: MirrorRecord = serde_json::from_value(entry["record"].clone())
            .map_err(|e| invalid(format!("a record could not be read: {e}")))?;
        let mut objects = BTreeMap::new();
        for digest in entry["objects"]
            .as_object()
            .into_iter()
            .flat_map(|o| o.keys())
        {
            let bytes = uploaded
                .get(digest)
                .cloned()
                .ok_or_else(|| invalid(format!("{digest} was not uploaded")))?;
            objects.insert(digest.clone(), bytes);
        }
        copies.push(MirrorCopy { record, objects });
    }
    check_copies(&copies)?;
    Ok(copies)
}

fn check_copies(copies: &[MirrorCopy]) -> Result<(), ModuleError> {
    for copy in copies {
        for (digest, bytes) in &copy.objects {
            env_utils::verify_digest(bytes, digest).map_err(|e| {
                ModuleError::ValidationError(format!("mirror: {digest} is not itself: {e}"))
            })?;
        }
        for needed in [&copy.record.digest, &copy.record.layer_digest] {
            if !copy.objects.contains_key(needed) {
                return Err(ModuleError::ValidationError(format!(
                    "mirror: {} names {needed}, which it does not hold",
                    copy.record.source
                )));
            }
        }
    }
    Ok(())
}

pub async fn store_mirror_copies(
    handler: &GenericCloudHandler,
    copies: &[MirrorCopy],
    all_regions: &[String],
) -> Result<(), ModuleError> {
    check_copies(copies)?;
    for region in all_regions {
        let region_handler = handler.copy_with_region(region).await;
        for copy in copies {
            let mirrored = region_handler
                .get_mirror_record(&copy.record.digest)
                .await
                .map_err(|e| {
                    ModuleError::ValidationError(format!(
                        "Could not look up {} in the mirror in region {region}: {e}",
                        copy.record.digest
                    ))
                })?;
            if mirrored.is_some() {
                continue;
            }
            let copy = MirrorCopy {
                record: MirrorRecord {
                    mirrored_at: env_utils::get_timestamp(),
                    ..copy.record.clone()
                },
                objects: copy.objects.clone(),
            };
            store(&region_handler, region, &copy).await?;
            info!(
                "Mirrored {} ({}) in region {region}",
                copy.record.source, copy.record.digest
            );
        }
    }
    Ok(())
}

/// Runs before the module itself is stored, so a stored one never names a package its region
/// lacks. Each package is pulled at most once.
pub async fn mirror_locked_packages(
    handler: &GenericCloudHandler,
    module: &ModuleResp,
    all_regions: &[String],
) -> Result<(), ModuleError> {
    in_every_region(handler, module, all_regions, true).await
}

/// The API pulls nothing: only the machine publishing needs access to the registries, and it sends
/// the copies. This refuses a module or stack whose packages some region still lacks.
pub async fn require_locked_packages(
    handler: &GenericCloudHandler,
    module: &ModuleResp,
    all_regions: &[String],
) -> Result<(), ModuleError> {
    in_every_region(handler, module, all_regions, false).await
}

/// Each OCI package the record names, pulled with what refers to it, to send to the API.
pub async fn pull_locked_copies(module: &ModuleResp) -> Result<Vec<MirrorCopy>, ModuleError> {
    let mut copies = BTreeMap::new();
    for package in locked_packages(module) {
        if let Entry::Vacant(slot) = copies.entry(package.digest) {
            let copy = pull_mirror_copy(&package.source, slot.key()).await?;
            slot.insert(copy);
        }
    }
    Ok(copies.into_values().collect())
}

async fn in_every_region(
    handler: &GenericCloudHandler,
    module: &ModuleResp,
    all_regions: &[String],
    pull: bool,
) -> Result<(), ModuleError> {
    let mut packages = locked_packages(module);
    packages.sort_by(|a, b| a.digest.cmp(&b.digest));
    packages.dedup_by(|a, b| a.digest == b.digest);
    if packages.is_empty() {
        return Ok(());
    }

    let mut copies: BTreeMap<String, MirrorCopy> = BTreeMap::new();
    for region in all_regions {
        let region_handler = handler.copy_with_region(region).await;
        mirror_in_region(&region_handler, region, &packages, &mut copies, pull).await?;
    }
    Ok(())
}

async fn mirror_in_region(
    handler: &GenericCloudHandler,
    region: &str,
    packages: &[LockedPackage],
    copies: &mut BTreeMap<String, MirrorCopy>,
    pull: bool,
) -> Result<(), ModuleError> {
    for package in packages {
        let mirrored = handler
            .get_mirror_record(&package.digest)
            .await
            .map_err(|e| {
                ModuleError::ValidationError(format!(
                    "Could not look up {} in the mirror in region {region}: {e}",
                    package.digest
                ))
            })?;
        if mirrored.is_some() {
            info!(
                "{} ({}) is already mirrored in region {region}",
                package.source.raw, package.digest
            );
            continue;
        }
        if !pull {
            return Err(ModuleError::ValidationError(format!(
                "{} ({}) is not in the mirror in region {region}, and no copy of it was sent",
                package.source.raw, package.digest
            )));
        }
        if !copies.contains_key(&package.digest) {
            let copy = pull_mirror_copy(&package.source, &package.digest).await?;
            copies.insert(package.digest.clone(), copy);
        }
        let copy = &copies[&package.digest];
        store(handler, region, copy).await?;
        info!(
            "Mirrored {} ({}, {} object(s), {} referrer(s)) in region {region}",
            package.source.raw,
            package.digest,
            copy.objects.len(),
            copy.record.referrers.len()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use env_defs::{ModuleStackData, StackModule};

    use super::*;
    use crate::interface::TestCloudProvider;

    fn stack_with(modules: Vec<StackModule>) -> ModuleResp {
        let mut module: ModuleResp = serde_json::from_value(json!({
            "track": "stable", "track_version": "", "version": "1.0.0", "timestamp": "",
            "module": "web", "module_name": "Web", "module_type": "stack",
            "description": "", "reference": "",
            "manifest": {
                "apiVersion": "infraweave.io/v1", "kind": "Stack",
                "metadata": { "name": "web" },
                "spec": { "moduleName": "Web", "description": "", "reference": "" }
            },
            "tf_variables": [], "tf_outputs": [], "tf_required_providers": [],
            "tf_lock_providers": [], "s3_key": "", "version_diff": null,
            "cpu": "1024", "memory": "2048",
        }))
        .unwrap();
        module.stack_data = Some(ModuleStackData { modules });
        module
    }

    fn entry(path: &str, source: Option<&str>, digest: &str) -> StackModule {
        StackModule {
            module: path.rsplit('.').next().unwrap().to_string(),
            version: "1.0.0".to_string(),
            track: "stable".to_string(),
            s3_key: String::new(),
            source: source.map(str::to_string),
            digest: Some(digest.to_string()),
            path: Some(path.to_string()),
        }
    }

    #[test]
    fn the_lock_names_the_oci_packages_at_any_depth() {
        let site = format!("sha256:{}", "a".repeat(64));
        let cdn = format!("sha256:{}", "b".repeat(64));
        let stack = stack_with(vec![
            entry(
                "site",
                Some("oci://registry.acme.example/modules/site?tag=1.0"),
                &site,
            ),
            entry(
                "site.cdn",
                Some(&format!(
                    "oci://registry.acme.example/modules/cdn?digest={cdn}"
                )),
                &cdn,
            ),
            entry("bucket", None, &format!("sha256:{}", "c".repeat(64))),
        ]);

        let packages = locked_packages(&stack);
        let found: Vec<(&str, &str)> = packages
            .iter()
            .map(|p| (p.source.repository.as_str(), p.digest.as_str()))
            .collect();
        assert_eq!(
            found,
            vec![
                ("modules/site", site.as_str()),
                ("modules/cdn", cdn.as_str()),
            ]
        );
    }

    fn copy() -> MirrorCopy {
        let manifest = b"{\"manifest\":true}".to_vec();
        let zip = b"zip".to_vec();
        let digest = env_utils::sha256_digest(&manifest);
        let layer_digest = env_utils::sha256_digest(&zip);
        MirrorCopy {
            record: MirrorRecord {
                digest: digest.clone(),
                kind: "oci".to_string(),
                resolved: Some("1.0".to_string()),
                source: "oci://registry.acme.example/modules/site?tag=1.0".to_string(),
                registry: "registry.acme.example".to_string(),
                repository: "modules/site".to_string(),
                layer_digest: layer_digest.clone(),
                size: zip.len() as u64,
                referrers: vec![],
                mirrored_at: "2026-12-02T00:00:00Z".to_string(),
            },
            objects: BTreeMap::from([(digest, manifest), (layer_digest, zip)]),
        }
    }

    fn package(copy: &MirrorCopy) -> LockedPackage {
        let ModuleSource::Oci(source) =
            parse_module_source(&copy.record.source, &compose_config()).unwrap()
        else {
            unreachable!()
        };
        LockedPackage {
            source,
            digest: copy.record.digest.clone(),
        }
    }

    #[tokio::test]
    async fn objects_are_stored_by_digest_before_the_record() {
        let copy = copy();
        let writes = Arc::new(Mutex::new(Vec::new()));
        let mut mock = TestCloudProvider::new();
        mock.expect_get_mirror_record().returning(|_| Ok(None));
        let sink = writes.clone();
        mock.expect_upload_file_base64()
            .returning(move |key: &str, bucket: &str, _: &str| {
                sink.lock().unwrap().push(format!("{bucket}:{key}"));
                Ok(())
            });
        let sink = writes.clone();
        mock.expect_transact_write()
            .returning(move |items: &serde_json::Value| {
                let item = &items[0]["Put"]["Item"];
                sink.lock().unwrap().push(format!(
                    "record:{}:{}:{}",
                    item["PK"].as_str().unwrap(),
                    item["SK"].as_str().unwrap(),
                    item["layer_digest"].as_str().unwrap()
                ));
                Ok(())
            });
        let handler = GenericCloudHandler::with_provider(Arc::new(mock), None);

        let mut copies = BTreeMap::from([(copy.record.digest.clone(), copy.clone())]);
        mirror_in_region(&handler, "eu-north-1", &[package(&copy)], &mut copies, true)
            .await
            .unwrap();

        let writes = writes.lock().unwrap().clone();
        let mut uploads: Vec<String> = writes[..2].to_vec();
        uploads.sort();
        let mut expected: Vec<String> = copy
            .objects
            .keys()
            .map(|digest| format!("modules:{}", mirror_key(digest)))
            .collect();
        expected.sort();
        assert_eq!(uploads, expected);
        assert_eq!(
            writes[2],
            format!(
                "record:MIRROR#{}:META:{}",
                copy.record.digest, copy.record.layer_digest
            )
        );
        assert_eq!(writes.len(), 3);
    }

    #[tokio::test]
    async fn a_package_the_region_holds_is_left_alone() {
        let copy = copy();
        let record = copy.record.clone();
        let mut mock = TestCloudProvider::new();
        mock.expect_get_mirror_record()
            .returning(move |_| Ok(Some(record.clone())));
        mock.expect_upload_file_base64().never();
        mock.expect_transact_write().never();
        let handler = GenericCloudHandler::with_provider(Arc::new(mock), None);

        // Nothing to pull either: `copies` is empty and the registry is fictional.
        mirror_in_region(
            &handler,
            "eu-north-1",
            &[package(&copy)],
            &mut BTreeMap::new(),
            true,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn the_api_refuses_a_package_it_was_sent_no_copy_of_instead_of_pulling_it() {
        let copy = copy();
        let mut mock = TestCloudProvider::new();
        mock.expect_get_mirror_record().returning(|_| Ok(None));
        mock.expect_upload_file_base64().never();
        mock.expect_transact_write().never();
        let handler = GenericCloudHandler::with_provider(Arc::new(mock), None);

        // The registry is fictional, so a pull would fail differently.
        let error = mirror_in_region(
            &handler,
            "eu-north-1",
            &[package(&copy)],
            &mut BTreeMap::new(),
            false,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("no copy of it was sent"), "{error}");
    }

    #[test]
    fn a_copy_takes_the_objects_it_names_from_uploads() {
        let copy = copy();
        let payload = mirror_payload(std::slice::from_ref(&copy));

        assert_eq!(
            uploaded_objects(Some(&payload)),
            copy.objects.keys().cloned().collect::<Vec<_>>()
        );
        let copies = mirror_copies_from_payload(Some(&payload), &copy.objects).unwrap();
        assert_eq!(copies.len(), 1);
        assert_eq!(copies[0].objects, copy.objects);

        let error = mirror_copies_from_payload(Some(&payload), &BTreeMap::new())
            .unwrap_err()
            .to_string();
        assert!(error.contains("was not uploaded"), "{error}");
    }
}
