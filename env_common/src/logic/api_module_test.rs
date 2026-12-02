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

        upload_module(&handler, &module(), &base64.encode(ZIP))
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
