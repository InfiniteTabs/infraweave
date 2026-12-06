//! Bytes a publisher puts straight into storage, so a publish request names them by digest and
//! stays within the API's request size limits however large the module and what it calls are.

use std::collections::BTreeMap;

use env_defs::CloudProvider;

use crate::errors::ModuleError;
use crate::interface::GenericCloudHandler;

const BUCKET: &str = "modules";
const MAX_UPLOADS: usize = 1000;

/// Uploads wait apart from `mirror/`, which records point at: a publish copies them there only
/// once their bytes match their digest.
fn upload_key(digest: &str) -> String {
    format!("uploads/{}", digest.replacen(':', "/", 1))
}

/// The digest becomes part of a storage key, so nothing but `sha256:<64 hex>` is accepted.
fn check_digest(digest: &str) -> Result<(), ModuleError> {
    let valid = digest.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    });
    if valid {
        Ok(())
    } else {
        Err(ModuleError::ValidationError(format!(
            "\"{digest}\" is not a sha256 digest"
        )))
    }
}

/// A URL to upload each object to, by its digest.
pub async fn upload_urls(
    handler: &GenericCloudHandler,
    digests: &[String],
) -> Result<BTreeMap<String, String>, ModuleError> {
    if digests.len() > MAX_UPLOADS {
        return Err(ModuleError::ValidationError(format!(
            "a publish uploads at most {MAX_UPLOADS} objects, not {}",
            digests.len()
        )));
    }
    let mut urls = BTreeMap::new();
    for digest in digests {
        check_digest(digest)?;
        if urls.contains_key(digest) {
            continue;
        }
        let url = handler
            .generate_presigned_upload_url(&upload_key(digest), BUCKET)
            .await
            .map_err(|e| {
                ModuleError::ValidationError(format!("No upload URL for {digest}: {e}"))
            })?;
        urls.insert(digest.clone(), url);
    }
    Ok(urls)
}

/// The uploaded objects, by digest; one whose bytes are not what its digest names is refused.
pub async fn take_uploads(
    handler: &GenericCloudHandler,
    digests: &[String],
) -> Result<BTreeMap<String, Vec<u8>>, ModuleError> {
    let mut taken = BTreeMap::new();
    for digest in digests {
        check_digest(digest)?;
        if taken.contains_key(digest) {
            continue;
        }
        let missing = |e: &dyn std::fmt::Display| {
            ModuleError::ValidationError(format!("The upload of {digest} cannot be read: {e}"))
        };
        let url = handler
            .generate_presigned_url(&upload_key(digest), BUCKET)
            .await
            .map_err(|e| missing(&e))?;
        let bytes = reqwest::get(&url)
            .await
            .and_then(|response| response.error_for_status())
            .map_err(|e| missing(&e))?
            .bytes()
            .await
            .map_err(|e| missing(&e))?;
        env_utils::verify_digest(&bytes, digest).map_err(|e| {
            ModuleError::ValidationError(format!("The upload of {digest} is refused: {e}"))
        })?;
        taken.insert(digest.clone(), bytes.to_vec());
    }
    Ok(taken)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::interface::TestCloudProvider;
    use crate::logic::test_http::serve;

    fn handler(address: String) -> GenericCloudHandler {
        let mut provider = TestCloudProvider::new();
        provider
            .expect_generate_presigned_url()
            .returning(move |key, _| Ok(format!("http://{address}/{key}")));
        provider
            .expect_generate_presigned_upload_url()
            .returning(|key, _| Ok(format!("https://storage.invalid/{key}?signed")));
        GenericCloudHandler::with_provider(Arc::new(provider), None)
    }

    #[tokio::test]
    async fn an_upload_is_taken_only_when_its_bytes_match_its_digest() {
        let digest = env_utils::sha256_digest(b"module");
        let other = env_utils::sha256_digest(b"other");
        let objects = BTreeMap::from([
            (format!("/{}", upload_key(&digest)), b"module".to_vec()),
            (format!("/{}", upload_key(&other)), b"not other".to_vec()),
        ]);
        let server =
            serve(move |path| objects.get(path).map(|body| (200, vec![], body.clone()))).await;
        let handler = handler(server.address.clone());

        let taken = take_uploads(&handler, &[digest.clone(), digest.clone()])
            .await
            .unwrap();
        assert_eq!(taken, BTreeMap::from([(digest, b"module".to_vec())]));

        let error = take_uploads(&handler, &[other])
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("is refused"), "{error}");

        let missing = env_utils::sha256_digest(b"never uploaded");
        let error = take_uploads(&handler, &[missing])
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("cannot be read"), "{error}");
    }

    #[tokio::test]
    async fn uploads_go_apart_from_the_mirror_and_only_by_digest() {
        let handler = handler(String::new());
        let digest = env_utils::sha256_digest(b"module");

        let urls = upload_urls(&handler, std::slice::from_ref(&digest))
            .await
            .unwrap();
        assert_eq!(
            urls[&digest],
            format!(
                "https://storage.invalid/uploads/sha256/{}?signed",
                &digest["sha256:".len()..]
            )
        );

        for bad in ["sha256:../../mirror/sha256/x", "md5:abc", "sha256:ABC"] {
            let error = upload_urls(&handler, &[bad.to_string()])
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains("is not a sha256 digest"), "{error}");
        }
    }
}
