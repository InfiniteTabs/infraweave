//! Tests for the api_module logic.

mod test_deprecate_module {
    use std::sync::Arc;

    use env_defs::{ModuleResp, ModuleStackData};
    use tokio::test;

    use crate::interface::{GenericCloudHandler, TestCloudProvider};
    use crate::logic::deprecate_module;

    fn non_deprecated_module(version: &str) -> ModuleResp {
        let mut m = ModuleResp::default();
        m.version = version.to_string();
        m.deprecated = false;
        m.deprecated_message = None;
        m.stack_data = None;
        m
    }

    fn non_deprecated_stack_module(version: &str) -> ModuleResp {
        let mut m = non_deprecated_module(version);
        m.stack_data = Some(ModuleStackData { modules: vec![] });
        m
    }

    fn deprecated_module(version: &str) -> ModuleResp {
        let mut m = ModuleResp::default();
        m.version = version.to_string();
        m.deprecated = true;
        m.deprecated_message = Some("obsolete".to_string());
        m.stack_data = None;
        m
    }

    fn regions() -> Vec<String> {
        vec!["us-west-2".to_string()]
    }

    #[test]
    async fn err_when_module_version_not_found() {
        let mut mock = TestCloudProvider::new();
        mock.expect_get_module_version()
            .returning(|_m: &str, _t: &str, _v: &str| Ok(None));

        let handler = GenericCloudHandler::with_provider(Arc::new(mock), None);
        let result =
            deprecate_module(&handler, "my-mod", "stable", "1.0.0", None, &regions()).await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.to_string().contains("not found"));
    }

    #[test]
    async fn err_when_regions_are_empty() {
        let mock = TestCloudProvider::new();
        let handler = GenericCloudHandler::with_provider(Arc::new(mock), None);

        let result = deprecate_module(&handler, "my-mod", "stable", "1.0.0", None, &[]).await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.to_string().contains("At least one region"));
    }

    #[test]
    async fn err_when_already_deprecated() {
        let mut mock = TestCloudProvider::new();
        mock.expect_get_module_version()
            .returning(|_m: &str, _t: &str, _v: &str| Ok(Some(deprecated_module("1.0.0"))));

        let handler = GenericCloudHandler::with_provider(Arc::new(mock), None);
        let result =
            deprecate_module(&handler, "my-mod", "stable", "1.0.0", None, &regions()).await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.to_string().contains("already deprecated"));
    }

    #[test]
    async fn err_when_deprecating_latest_version() {
        let mut mock = TestCloudProvider::new();
        mock.expect_get_module_version()
            .returning(|_m: &str, _t: &str, _v: &str| Ok(Some(non_deprecated_module("1.0.0"))));
        mock.expect_get_latest_module_version()
            .returning(|_m: &str, _t: &str| Ok(Some(non_deprecated_module("1.0.0"))));

        let handler = GenericCloudHandler::with_provider(Arc::new(mock), None);
        let result =
            deprecate_module(&handler, "my-mod", "stable", "1.0.0", None, &regions()).await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err
            .to_string()
            .contains("Cannot deprecate the latest version"));
    }

    #[test]
    async fn err_when_deprecating_latest_stack_version() {
        let mut mock = TestCloudProvider::new();
        mock.expect_get_module_version()
            .returning(|_m: &str, _t: &str, _v: &str| {
                Ok(Some(non_deprecated_stack_module("1.0.0")))
            });
        mock.expect_get_latest_stack_version()
            .returning(|_m: &str, _t: &str| Ok(Some(non_deprecated_stack_module("1.0.0"))));

        let handler = GenericCloudHandler::with_provider(Arc::new(mock), None);
        let result =
            deprecate_module(&handler, "my-stack", "stable", "1.0.0", None, &regions()).await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err
            .to_string()
            .contains("Cannot deprecate the latest version"));
    }
}

mod test_promote_module {
    use anyhow::anyhow;
    use env_defs::ModuleResp;
    use pretty_assertions::assert_eq;
    use std::sync::Arc;
    use tokio::test;

    use crate::{
        interface::{GenericCloudHandler, TestCloudProvider},
        logic::promote_module,
    };

    #[test]
    async fn error_get_module_version_from_track() {
        let mut mock = TestCloudProvider::new();
        mock.expect_get_module_version()
            .returning(|_m: &str, _t: &str, _v: &str| Err(anyhow!("ERROR-INITIAL")));

        let handler = GenericCloudHandler::with_provider(Arc::new(mock), None);
        let result = promote_module(
            &handler,
            "my-mod",
            "1.0.0-alpha",
            "alpha",
            "1.0.0",
            "stable",
            None,
        )
        .await;
        assert!(result.is_err(), "Should return error");
        let err = result.unwrap_err();
        assert_eq!(
            err.to_string(),
            "unable to query for my-mod@1.0.0-alpha in track: alpha: ERROR-INITIAL"
        )
    }

    #[test]
    async fn error_get_module_version_from_to_track() {
        let mut mock = TestCloudProvider::new();
        mock.expect_get_module_version()
            .returning(|_m: &str, _t: &str, _v: &str| {
                if _t == "alpha" {
                    Ok(Some(ModuleResp {
                        module: _m.to_string(),
                        track: _t.to_string(),
                        version: _v.to_string(),
                        ..Default::default()
                    }))
                } else {
                    Err(anyhow!("ERROR-SECOND"))
                }
            });

        let handler = GenericCloudHandler::with_provider(Arc::new(mock), None);
        let result = promote_module(
            &handler,
            "my-mod",
            "1.0.0-alpha",
            "alpha",
            "1.0.0",
            "stable",
            None,
        )
        .await;
        assert!(result.is_err(), "Should return error");
        let err = result.unwrap_err();
        assert_eq!(
            err.to_string(),
            "unable to query for my-mod@1.0.0 in track: stable: ERROR-SECOND"
        )
    }

    #[test]
    async fn missing_from() {
        let mut mock = TestCloudProvider::new();
        mock.expect_get_module_version()
            .returning(|_m: &str, _t: &str, _v: &str| Ok(None));

        let handler = GenericCloudHandler::with_provider(Arc::new(mock), None);
        let result = promote_module(
            &handler,
            "my-mod",
            "1.0.0-alpha",
            "alpha",
            "1.0.0",
            "stable",
            None,
        )
        .await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert_eq!(
            err.to_string(),
            "can't find module to promote: my-mod@1.0.0-alpha in track: alpha"
        );
    }

    #[test]
    async fn is_deprecated() {
        let mut mock = TestCloudProvider::new();
        mock.expect_get_module_version()
            .returning(|_m: &str, _t: &str, _v: &str| {
                Ok(Some(ModuleResp {
                    module: _m.to_string(),
                    track: _t.to_string(),
                    version: _v.to_string(),
                    deprecated: true,
                    ..Default::default()
                }))
            });

        let handler = GenericCloudHandler::with_provider(Arc::new(mock), None);
        let result = promote_module(
            &handler,
            "my-mod",
            "1.0.0-alpha",
            "alpha",
            "1.0.0",
            "stable",
            None,
        )
        .await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert_eq!(
            err.to_string(),
            "source module my-mod@1.0.0-alpha in track: alpha is deprecated!"
        );
    }

    #[test]
    async fn already_in_track() {
        let mut mock = TestCloudProvider::new();
        mock.expect_get_module_version()
            .returning(|_m: &str, _t: &str, _v: &str| {
                if _t == "alpha" {
                    Ok(Some(ModuleResp {
                        module: _m.to_string(),
                        track: _t.to_string(),
                        version: _v.to_string(),
                        ..Default::default()
                    }))
                } else {
                    Ok(Some(ModuleResp {
                        module: _m.to_string(),
                        track: _t.to_string(),
                        version: _v.to_string(),
                        ..Default::default()
                    }))
                }
            });

        let handler = GenericCloudHandler::with_provider(Arc::new(mock), None);
        let result = promote_module(
            &handler,
            "my-mod",
            "1.0.0-alpha",
            "alpha",
            "1.0.0",
            "stable",
            None,
        )
        .await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert_eq!(
            err.to_string(),
            "there is already a version: my-mod@1.0.0 in track: stable"
        );
    }

    #[test]
    async fn wrong_to_version_for_stable() {
        let mut mock = TestCloudProvider::new();
        mock.expect_get_module_version()
            .returning(|_m: &str, _t: &str, _v: &str| {
                if _t == "alpha" {
                    Ok(Some(ModuleResp {
                        module: _m.to_string(),
                        track: _t.to_string(),
                        version: _v.to_string(),
                        ..Default::default()
                    }))
                } else {
                    Ok(None)
                }
            });

        let handler = GenericCloudHandler::with_provider(Arc::new(mock), None);
        let result = promote_module(
            &handler,
            "my-mod",
            "1.0.0-alpha",
            "alpha",
            "1.0.0-beta",
            "stable",
            None,
        )
        .await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert_eq!(
            &err.to_string()[0..56],
            "Track 'stable' must match the pre-release version 'beta'"
        );
    }

    #[test]
    async fn error_get_latest_version() {
        let mut mock = TestCloudProvider::new();
        mock.expect_get_module_version()
            .returning(|_m: &str, _t: &str, _v: &str| {
                if _t == "alpha" {
                    Ok(Some(ModuleResp {
                        module: _m.to_string(),
                        track: _t.to_string(),
                        version: _v.to_string(),
                        ..Default::default()
                    }))
                } else {
                    Ok(None)
                }
            });
        mock.expect_get_latest_module_version()
            .returning(|_m: &str, _t: &str| Err(anyhow!("ERROR-LATEST")));

        let handler = GenericCloudHandler::with_provider(Arc::new(mock), None);
        let result = promote_module(
            &handler,
            "my-mod",
            "1.0.0-alpha",
            "alpha",
            "1.0.0",
            "stable",
            None,
        )
        .await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert_eq!(
            &err.to_string(),
            "unable to get latest version for my-mod in track stable: ERROR-LATEST"
        );
    }

    #[test]
    async fn to_version_to_track_missmatch() {
        let mut mock = TestCloudProvider::new();
        mock.expect_get_module_version()
            .returning(|_m: &str, _t: &str, _v: &str| {
                if _t == "alpha" {
                    Ok(Some(ModuleResp {
                        module: _m.to_string(),
                        track: _t.to_string(),
                        version: _v.to_string(),
                        ..Default::default()
                    }))
                } else {
                    Ok(None)
                }
            });

        let handler = GenericCloudHandler::with_provider(Arc::new(mock), None);
        let result = promote_module(
            &handler,
            "my-mod",
            "1.0.0-alpha",
            "alpha",
            "1.0.0-beta",
            "rc",
            None,
        )
        .await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert_eq!(
            &err.to_string()[0..52],
            "Track 'rc' must match the pre-release version 'beta'"
        );
    }
}

mod test_compare_with_latest_version {
    use env_defs::ModuleResp;
    use pretty_assertions::assert_eq;
    use std::sync::Arc;
    use tokio::test;

    use crate::{
        interface::{GenericCloudHandler, TestCloudProvider},
        logic::api_module::compare_with_latest_version,
    };

    #[test]
    async fn error_equal_version() {
        let mut mock = TestCloudProvider::new();
        mock.expect_get_latest_module_version()
            .returning(|_m: &str, _t: &str| {
                Ok(Some(ModuleResp {
                    version: "1.1.0".to_string(),
                    ..Default::default()
                }))
            });

        let handler = GenericCloudHandler::with_provider(Arc::new(mock), None);
        let result = compare_with_latest_version(
            &handler,
            &ModuleResp {
                version: "1.1.0".to_string(),
                track: "stable".to_string(),
                ..Default::default()
            },
        )
        .await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert_eq!(
            &err.to_string(),
            "module @1.1.0 already exists with an equal or higher version(1.1.0) in track stable"
        );
    }

    #[test]
    async fn error_smaller_version() {
        let mut mock = TestCloudProvider::new();
        mock.expect_get_latest_module_version()
            .returning(|_m: &str, _t: &str| {
                Ok(Some(ModuleResp {
                    version: "1.1.1".to_string(),
                    ..Default::default()
                }))
            });

        let handler = GenericCloudHandler::with_provider(Arc::new(mock), None);
        let result = compare_with_latest_version(
            &handler,
            &ModuleResp {
                version: "1.1.0".to_string(),
                track: "stable".to_string(),
                ..Default::default()
            },
        )
        .await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert_eq!(
            &err.to_string(),
            "module @1.1.0 already exists with an equal or higher version(1.1.1) in track stable"
        );
    }

    #[test]
    async fn error_smaller_version_same_major_version() {
        let mut mock = TestCloudProvider::new();
        mock.expect_get_latest_module_version()
            .returning(|_m: &str, _t: &str| {
                Ok(Some(ModuleResp {
                    version: "5.1.1".to_string(),
                    ..Default::default()
                }))
            });
        mock.expect_get_all_module_versions()
            .once()
            .returning(|_m: &str, _t: &str| {
                Ok(vec![
                    ModuleResp {
                        version: "1.2.1".to_string(),
                        track_version: "stable#001.002.001".to_string(),
                        ..Default::default()
                    },
                    ModuleResp {
                        version: "1.2.0".to_string(),
                        track_version: "stable#001.002.000".to_string(),
                        ..Default::default()
                    },
                    ModuleResp {
                        version: "10.0.1".to_string(),
                        track_version: "stable#010.000.001".to_string(),
                        ..Default::default()
                    },
                    ModuleResp {
                        version: "0.1.2".to_string(),
                        track_version: "stable#000.001.002".to_string(),
                        ..Default::default()
                    },
                    ModuleResp {
                        version: "1.2.3".to_string(),
                        track_version: "stable#001.002.003".to_string(),
                        ..Default::default()
                    },
                ])
            });

        let handler = GenericCloudHandler::with_provider(Arc::new(mock), None);
        let result = compare_with_latest_version(
            &handler,
            &ModuleResp {
                module: "my_module".to_string(),
                version: "1.1.0".to_string(),
                track: "stable".to_string(),
                ..Default::default()
            },
        )
        .await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert_eq!(
            &err.to_string(),
            "module my_module already exists with a higher version(1.2.3, same major) in track stable"
        );
    }

    #[test]
    async fn none_and_latest_when_no_versions() {
        let mut mock = TestCloudProvider::new();
        mock.expect_get_latest_module_version()
            .returning(|_m: &str, _t: &str| Ok(None));

        let handler = GenericCloudHandler::with_provider(Arc::new(mock), None);
        let result = compare_with_latest_version(
            &handler,
            &ModuleResp {
                version: "1.1.0".to_string(),
                track: "stable".to_string(),
                ..Default::default()
            },
        )
        .await;

        assert!(result.is_ok());
        let (diff, latest) = result.unwrap();
        assert!(
            diff.is_none(),
            "If there is no latest, the response should be none"
        );
        assert!(
            latest,
            "Since there is no latest, this will become the latest"
        );
    }
}

mod test_get_latest_version_before_next_major {
    use anyhow::anyhow;
    use env_defs::ModuleResp;
    use pretty_assertions::assert_eq;
    use std::sync::Arc;
    use tokio::test;

    use crate::{
        interface::{GenericCloudHandler, TestCloudProvider},
        logic::api_module::get_latest_version_before_next_major,
    };

    #[test]
    async fn latest_version_in_previous_major() {
        let mut mock = TestCloudProvider::new();
        mock.expect_get_all_module_versions()
            .returning(|_m: &str, _t: &str| {
                Ok(vec![
                    ModuleResp {
                        version: "1.2.1".to_string(),
                        track: "stable".to_string(),
                        track_version: "stable#001.002.001".to_string(),
                        ..Default::default()
                    },
                    ModuleResp {
                        version: "1.2.3".to_string(),
                        track: "stable".to_string(),
                        track_version: "stable#001.002.003".to_string(),
                        ..Default::default()
                    },
                    ModuleResp {
                        version: "1.2.0".to_string(),
                        track: "stable".to_string(),
                        track_version: "stable#001.002.000".to_string(),
                        ..Default::default()
                    },
                    ModuleResp {
                        version: "10.0.1".to_string(),
                        track: "stable".to_string(),
                        track_version: "stable#010.000.001".to_string(),
                        ..Default::default()
                    },
                    ModuleResp {
                        version: "0.1.2".to_string(),
                        track: "stable".to_string(),
                        track_version: "stable#000.001.002".to_string(),
                        ..Default::default()
                    },
                ])
            });

        let handler = GenericCloudHandler::with_provider(Arc::new(mock), None);
        let result = get_latest_version_before_next_major(
            &handler,
            &ModuleResp {
                version: "2.3.4".to_string(),
                track: "stable".to_string(),
                track_version: "stable#002.003.004".to_string(),
                ..Default::default()
            },
        )
        .await;

        assert!(result.is_ok());
        assert_eq!(
            result.unwrap().unwrap().track_version,
            "stable#001.002.003".to_string(),
            "Should be a version from the previous major"
        );
    }

    #[test]
    async fn none_when_no_previous_version() {
        let mut mock = TestCloudProvider::new();
        mock.expect_get_all_module_versions()
            .returning(|_m: &str, _t: &str| {
                Ok(vec![ModuleResp {
                    version: "10.0.1".to_string(),
                    track: "stable".to_string(),
                    track_version: "stable#010.000.001".to_string(),
                    ..Default::default()
                }])
            });

        let handler = GenericCloudHandler::with_provider(Arc::new(mock), None);
        let result = get_latest_version_before_next_major(
            &handler,
            &ModuleResp {
                version: "2.3.4".to_string(),
                track: "stable".to_string(),
                track_version: "stable#002.003.004".to_string(),
                ..Default::default()
            },
        )
        .await;

        assert!(result.is_ok());
        assert!(
            result.unwrap().is_none(),
            "Should be none, no earlier with same major, or earlier major"
        );
    }

    #[test]
    async fn version_is_higher_with_same_major() {
        let mut mock = TestCloudProvider::new();
        mock.expect_get_all_module_versions()
            .returning(|_m: &str, _t: &str| {
                Ok(vec![
                    ModuleResp {
                        version: "2.0.0".to_string(),
                        track: "stable".to_string(),
                        track_version: "stable#002.000.000".to_string(),
                        ..Default::default()
                    },
                    ModuleResp {
                        version: "10.0.1".to_string(),
                        track: "stable".to_string(),
                        track_version: "stable#010.000.001".to_string(),
                        ..Default::default()
                    },
                    ModuleResp {
                        version: "2.5.0".to_string(),
                        track: "stable".to_string(),
                        track_version: "stable#002.005.000".to_string(),
                        ..Default::default()
                    },
                ])
            });

        let handler = GenericCloudHandler::with_provider(Arc::new(mock), None);
        let result = get_latest_version_before_next_major(
            &handler,
            &ModuleResp {
                version: "2.3.4".to_string(),
                track: "stable".to_string(),
                track_version: "stable#002.003.004".to_string(),
                ..Default::default()
            },
        )
        .await;

        assert!(result.is_ok());
        assert_eq!(
            result.unwrap().unwrap().track_version,
            "stable#002.005.000".to_string(),
            "Should be a version from same major but higher than input"
        );
    }

    #[test]
    async fn error_get_all_module_versions() {
        let mut mock = TestCloudProvider::new();
        mock.expect_get_all_module_versions()
            .once()
            .returning(|_m: &str, _t: &str| Err(anyhow!("ERROR-ALL-VERSIONS")));

        let handler = GenericCloudHandler::with_provider(Arc::new(mock), None);
        let result = get_latest_version_before_next_major(
            &handler,
            &ModuleResp {
                module: "my_module".to_string(),
                version: "2.3.4".to_string(),
                track: "stable".to_string(),
                track_version: "stable#002.003.004".to_string(),
                ..Default::default()
            },
        )
        .await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert_eq!(
            err.to_string(),
            "unable to get versions for my_module in track stable: ERROR-ALL-VERSIONS".to_string(),
        );
    }
}

mod test_module_digest {
    use std::sync::{Arc, Mutex};

    use base64::engine::general_purpose::STANDARD as base64;
    use base64::Engine;
    use env_defs::ModuleResp;
    use tokio::test;

    use crate::interface::{GenericCloudHandler, TestCloudProvider};
    use crate::logic::api_module::{content_addressed, mirror_key, upload_module};

    const ZIP: &[u8] = b"PK\x03\x04 stands in for a module zip";

    fn module() -> ModuleResp {
        ModuleResp {
            module: "s3bucket".to_string(),
            track: "stable".to_string(),
            version: "0.0.56".to_string(),
            s3_key: "s3bucket/s3bucket-0.0.56.zip".to_string(),
            ..Default::default()
        }
    }

    #[test]
    async fn the_record_carries_the_digest_of_the_stored_bytes() {
        let record = content_addressed(&module(), &base64.encode(ZIP)).unwrap();
        assert_eq!(record.digest, Some(env_utils::sha256_digest(ZIP)));
    }

    #[test]
    async fn the_zip_is_stored_under_its_digest_not_its_name() {
        let record = content_addressed(&module(), &base64.encode(ZIP)).unwrap();
        let hex = env_utils::sha256_digest(ZIP).replace("sha256:", "");
        assert_eq!(record.s3_key, format!("mirror/sha256/{hex}"));
    }

    #[test]
    async fn the_mirror_key_keeps_the_algorithm_as_a_directory() {
        assert_eq!(mirror_key("sha256:abc123"), "mirror/sha256/abc123");
    }

    #[test]
    async fn a_record_claiming_other_bytes_is_refused() {
        let mut claimed = module();
        claimed.digest = Some(env_utils::sha256_digest(b"something else"));

        let error = content_addressed(&claimed, &base64.encode(ZIP))
            .unwrap_err()
            .to_string();

        assert!(error.contains("claims digest"), "{error}");
    }

    #[test]
    async fn the_version_and_the_latest_pointer_both_carry_the_digest() {
        let written = Arc::new(Mutex::new(None));
        let sink = written.clone();
        let uploaded_to = Arc::new(Mutex::new(None));
        let key_sink = uploaded_to.clone();
        let mut mock = TestCloudProvider::new();
        mock.expect_upload_file_base64().returning(
            move |key: &str, _bucket: &str, _content: &str| {
                *key_sink.lock().unwrap() = Some(key.to_string());
                Ok(())
            },
        );
        mock.expect_transact_write()
            .returning(move |items: &serde_json::Value| {
                *sink.lock().unwrap() = Some(items.clone());
                Ok(())
            });
        let handler = GenericCloudHandler::with_provider(Arc::new(mock), None);

        upload_module(&handler, &module(), &base64.encode(ZIP), true)
            .await
            .unwrap();

        let key = uploaded_to.lock().unwrap().clone().expect("zip uploaded");
        assert_eq!(key, mirror_key(&env_utils::sha256_digest(ZIP)));

        let items = written.lock().unwrap().clone().expect("records written");
        let puts = items.as_array().unwrap();
        assert_eq!(puts.len(), 2);
        for put in puts {
            assert_eq!(
                put["Put"]["Item"]["digest"],
                env_utils::sha256_digest(ZIP),
                "{put}"
            );
            assert_eq!(put["Put"]["Item"]["s3_key"], key, "{put}");
        }
    }
}

mod test_module_calls {
    use std::collections::BTreeSet;

    use crate::errors::ModuleError;
    use crate::logic::api_module::check_module_calls;

    /// Nothing kept for the runner, as for a module zip whose calls were not resolved.
    fn check(files: &[(String, String)]) -> Result<Vec<String>, ModuleError> {
        check_module_calls(files, &BTreeSet::new())
    }

    #[test]
    fn a_call_kept_for_the_runner_is_not_reported() {
        let source = "oci://registry.acme.example/modules/site?tag=1";
        let files = files(&[(
            "Web-0.1.0/main.tf",
            &format!("module \"site\" {{\n  source = \"{source}\"\n}}\n"),
        )]);
        assert_eq!(check(&files).unwrap().len(), 1);
        assert!(check_module_calls(&files, &BTreeSet::from([source]))
            .unwrap()
            .is_empty());
    }

    fn files(entries: &[(&str, &str)]) -> Vec<(String, String)> {
        entries
            .iter()
            .map(|(path, contents)| (path.to_string(), contents.to_string()))
            .collect()
    }

    #[test]
    fn relative_calls_travel_with_the_module() {
        let warnings = check(&files(&[
            (
                "main.tf",
                r#"module "s3bucket" { source = "./S3Bucket-0.0.56" }"#,
            ),
            (
                "S3Bucket-0.0.56/main.tf",
                r#"module "policy" { source = "./modules/policy" }"#,
            ),
        ]))
        .unwrap();

        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn a_published_module_call_is_refused_with_the_way_out() {
        let error = check(&files(&[(
            "S3Bucket-0.0.56/main.tf",
            r#"
module "inner" {
  source  = "registry.acme.example/module/s3bucket/aws"
  version = "0.0.56"
}
"#,
        )]))
        .unwrap_err()
        .to_string();

        assert!(
            error.contains("module \"inner\" in S3Bucket-0.0.56/main.tf"),
            "{error}"
        );
        assert!(error.contains("infraweave module publish"), "{error}");
    }

    #[test]
    fn the_shorthand_for_a_published_module_is_refused_too() {
        let result = check(&files(&[(
            "S3Bucket-0.0.56/main.tf",
            r#"module "inner" { source = "infraweave::dev/s3bucket/0.1.0-dev" }"#,
        )]));

        assert!(result.is_err());
    }

    #[test]
    fn a_remote_call_is_reported_rather_than_refused() {
        // The runner can reach these, so refusing them would break modules that deploy fine.
        let warnings = check(&files(&[(
            "Network-1.0.0/main.tf",
            r#"
module "vpc" {
  source  = "terraform-aws-modules/vpc/aws"
  version = "5.0.0"
}

module "peering" {
  source = "git::https://example.com/peering.git?ref=v1.2.0"
}
"#,
        )]))
        .unwrap();

        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(
            warnings[0].contains("module \"vpc\" in Network-1.0.0/main.tf"),
            "{warnings:?}"
        );
        assert!(warnings[1].contains("git::https://"), "{warnings:?}");
    }
}
