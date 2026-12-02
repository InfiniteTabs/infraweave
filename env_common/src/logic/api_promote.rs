//! Promotes a published version to another track as it is, with the same zip and record. Nothing
//! is built or resolved again, so what deploys from the new track is exactly what was tested.

use env_defs::{CloudProvider, ModuleResp};
use env_utils::{get_timestamp, zero_pad_semver};
use log::info;

use crate::errors::ModuleError;
use crate::interface::GenericCloudHandler;
use crate::logic::api_module::{compare_latest_version, insert_module};
use crate::logic::utils::{ensure_track_matches_version, ModuleType};

pub fn track_of_version(version: &str) -> String {
    let core = version.split('+').next().unwrap_or(version);
    match core.split_once('-') {
        Some((_, pre)) if !pre.is_empty() => pre.to_string(),
        _ => "stable".to_string(),
    }
}

pub fn promoted_version(version: &str, track: &str) -> Result<String, ModuleError> {
    let (core, build) = match version.split_once('+') {
        Some((core, build)) => (core, Some(build)),
        None => (version, None),
    };
    let numbers = core.split('-').next().unwrap_or(core);
    let mut promoted = numbers.to_string();
    if track != "stable" {
        promoted.push('-');
        promoted.push_str(track);
    }
    if let Some(build) = build {
        promoted.push('+');
        promoted.push_str(build);
    }
    env_utils::semver_parse(&promoted).map_err(|e| {
        ModuleError::ValidationError(format!("{version} cannot become a version on {track}: {e}"))
    })?;
    ensure_track_matches_version(track, &promoted)?;
    Ok(promoted)
}

pub fn promoted_record(
    source: &ModuleResp,
    track: &str,
    version: &str,
) -> Result<ModuleResp, ModuleError> {
    let mut promoted = source.clone();
    promoted.track = track.to_string();
    promoted.track_version = format!(
        "{track}#{}",
        zero_pad_semver(version, 3).map_err(|e| ModuleError::ValidationError(e.to_string()))?
    );
    promoted.version = version.to_string();
    promoted.timestamp = get_timestamp();
    promoted.manifest.spec.version = Some(version.to_string());
    // The zip still holds the module under the name it was published as.
    promoted.zip_dir = Some(source.module_dir());
    promoted.deprecated = false;
    promoted.deprecated_message = None;
    Ok(promoted)
}

pub async fn plan_promotion(
    handler: &GenericCloudHandler,
    module_type: ModuleType,
    name: &str,
    version: &str,
    track: &str,
) -> Result<ModuleResp, ModuleError> {
    let entity = match module_type {
        ModuleType::Module => "Module",
        ModuleType::Stack => "Stack",
    };
    let from_track = track_of_version(version);
    if from_track == track {
        return Err(ModuleError::ValidationError(format!(
            "{entity} {name} {version} is already on {track}"
        )));
    }

    let source = match module_type {
        ModuleType::Module => handler.get_module_version(name, &from_track, version).await,
        ModuleType::Stack => handler.get_stack_version(name, &from_track, version).await,
    }
    .map_err(|e| {
        ModuleError::ValidationError(format!(
            "Could not look up {entity} {name} {version} on {from_track}: {e}"
        ))
    })?
    .ok_or_else(|| {
        ModuleError::ValidationError(format!(
            "{entity} {name} {version} is not published on {from_track}"
        ))
    })?;
    if source.deprecated {
        return Err(ModuleError::ValidationError(format!(
            "{entity} {name} {version} is deprecated, and a deprecated version is not promoted"
        )));
    }

    let target = promoted_version(version, track)?;
    compare_latest_version(handler, name, &target, track, module_type)
        .await
        .map_err(|e| ModuleError::ModuleVersionExists(target.clone(), e.to_string()))?;
    promoted_record(&source, track, &target)
}

/// Writes only the record: every region already holds the zip.
pub async fn promote(
    handler: &GenericCloudHandler,
    module_type: ModuleType,
    name: &str,
    version: &str,
    track: &str,
    all_regions: &[String],
) -> Result<ModuleResp, ModuleError> {
    if all_regions.is_empty() {
        return Err(ModuleError::ValidationError(
            "At least one region is required to promote".to_string(),
        ));
    }
    let promoted = plan_promotion(handler, module_type, name, version, track).await?;
    for region in all_regions {
        let region_handler = handler.copy_with_region(region).await;
        insert_module(&region_handler, &promoted)
            .await
            .map_err(|e| {
                ModuleError::UploadModuleError(format!(
                    "Failed to promote {name} {version} in region {region}: {e}"
                ))
            })?;
        info!(
            "Promoted {name} {version} to {} in region {region}",
            promoted.version
        );
    }
    Ok(promoted)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use env_defs::{CachedModule, CachedPackage, ModuleStackData};
    use mockall::predicate::eq;

    use super::*;
    use crate::interface::TestCloudProvider;

    #[test]
    fn a_version_moves_tracks_by_its_prerelease() {
        assert_eq!(track_of_version("0.4.7-dev"), "dev");
        assert_eq!(track_of_version("0.4.7"), "stable");
        assert_eq!(track_of_version("0.4.7-rc+2"), "rc");
        assert_eq!(promoted_version("0.4.7-dev", "stable").unwrap(), "0.4.7");
        assert_eq!(promoted_version("0.4.7-dev", "rc").unwrap(), "0.4.7-rc");
        assert_eq!(
            promoted_version("0.4.7-beta+7", "stable").unwrap(),
            "0.4.7+7"
        );
        assert!(promoted_version("0.4.7-dev", "nightly").is_err());
    }

    fn published() -> ModuleResp {
        ModuleResp {
            module: "s3bucket".to_string(),
            module_name: "S3Bucket".to_string(),
            module_type: "module".to_string(),
            track: "dev".to_string(),
            track_version: "dev#000.004.007-dev".to_string(),
            version: "0.4.7-dev".to_string(),
            timestamp: "2026-12-01T00:00:00Z".to_string(),
            s3_key: format!("mirror/sha256/{}", "a".repeat(64)),
            digest: Some(format!("sha256:{}", "a".repeat(64))),
            module_cache: vec![CachedModule {
                key: "site".to_string(),
                source: "oci://registry.acme.example/modules/site?tag=1".to_string(),
                version: None,
                package: CachedPackage {
                    kind: "oci".to_string(),
                    digest: format!("sha256:{}", "b".repeat(64)),
                    key: format!("mirror/sha256/{}", "b".repeat(64)),
                },
                dir: String::new(),
            }],
            ..Default::default()
        }
    }

    #[test]
    fn a_promoted_record_is_the_published_one_on_another_track() {
        let source = published();
        let promoted = promoted_record(&source, "stable", "0.4.7").unwrap();

        assert_eq!(promoted.track, "stable");
        assert_eq!(promoted.version, "0.4.7");
        assert_eq!(promoted.track_version, "stable#000.004.007");
        assert_eq!(promoted.manifest.spec.version.as_deref(), Some("0.4.7"));
        assert_eq!(promoted.s3_key, source.s3_key);
        assert_eq!(promoted.digest, source.digest);
        assert_eq!(promoted.module_cache, source.module_cache);
        assert_eq!(promoted.module_dir(), "S3Bucket-0.4.7-dev");
        assert_eq!(source.module_dir(), "S3Bucket-0.4.7-dev");
    }

    #[tokio::test]
    async fn a_version_already_on_the_track_is_not_promoted_again() {
        let mut mock = TestCloudProvider::new();
        mock.expect_get_module_version()
            .with(eq("s3bucket"), eq("dev"), eq("0.4.7-dev"))
            .returning(|_, _, _| Ok(Some(published())));
        mock.expect_get_latest_module_version()
            .with(eq("s3bucket"), eq("stable"))
            .returning(|_, _| {
                let mut latest = published();
                latest.track = "stable".to_string();
                latest.version = "0.4.7".to_string();
                Ok(Some(latest))
            });
        let handler = GenericCloudHandler::with_provider(Arc::new(mock), None);

        let error = plan_promotion(
            &handler,
            ModuleType::Module,
            "s3bucket",
            "0.4.7-dev",
            "stable",
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("already exists"), "{error}");
    }

    #[tokio::test]
    async fn a_promotion_is_planned_without_building_anything() {
        let mut mock = TestCloudProvider::new();
        mock.expect_get_module_version()
            .returning(|_, _, _| Ok(Some(published())));
        mock.expect_get_latest_module_version()
            .returning(|_, _| Ok(None));
        mock.expect_upload_file_base64().never();
        let handler = GenericCloudHandler::with_provider(Arc::new(mock), None);

        let promoted = plan_promotion(
            &handler,
            ModuleType::Module,
            "s3bucket",
            "0.4.7-dev",
            "stable",
        )
        .await
        .unwrap();
        assert_eq!(promoted.version, "0.4.7");

        let written = Arc::new(Mutex::new(None));
        let sink = written.clone();
        let mut mock = TestCloudProvider::new();
        mock.expect_transact_write().returning(move |items| {
            *sink.lock().unwrap() = Some(items.clone());
            Ok(())
        });
        mock.expect_upload_file_base64().never();
        let handler = GenericCloudHandler::with_provider(Arc::new(mock), None);
        insert_module(&handler, &promoted).await.unwrap();
        let items = written.lock().unwrap().clone().unwrap();
        assert_eq!(items[0]["Put"]["Item"]["SK"], "VERSION#000.004.007");
        assert_eq!(items[0]["Put"]["Item"]["zip_dir"], "S3Bucket-0.4.7-dev");
    }

    #[tokio::test]
    async fn a_deprecated_version_is_not_promoted() {
        let mut mock = TestCloudProvider::new();
        mock.expect_get_stack_version().returning(|_, _, _| {
            let mut stack = published();
            stack.stack_data = Some(ModuleStackData { modules: vec![] });
            stack.deprecated = true;
            Ok(Some(stack))
        });
        let handler = GenericCloudHandler::with_provider(Arc::new(mock), None);
        let error = plan_promotion(
            &handler,
            ModuleType::Stack,
            "webhost",
            "0.4.7-dev",
            "stable",
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("deprecated"), "{error}");
    }
}
