//! `sha256:<hex>` digests of published zips, written the way OCI writes them: recorded when a zip
//! is stored and checked when it is read back.

use sha2::{Digest, Sha256};

pub fn sha256_digest(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}

/// Only `sha256:` digests are recorded, so any other algorithm is refused rather than matched.
pub fn verify_digest(bytes: &[u8], expected: &str) -> anyhow::Result<()> {
    if !expected.starts_with("sha256:") {
        return Err(anyhow::anyhow!(
            "unsupported digest `{expected}`: only sha256 digests are recorded"
        ));
    }
    let actual = sha256_digest(bytes);
    if actual != expected {
        return Err(anyhow::anyhow!(
            "content does not match its recorded digest: expected {expected}, got {actual}"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const EMPTY: &str = "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    #[test]
    fn digests_are_written_the_way_oci_writes_them() {
        assert_eq!(sha256_digest(b""), EMPTY);
    }

    #[test]
    fn the_same_bytes_verify() {
        assert!(verify_digest(b"", EMPTY).is_ok());
    }

    #[test]
    fn different_bytes_name_both_digests() {
        let error = verify_digest(b"tampered", EMPTY).unwrap_err().to_string();
        assert!(error.contains(EMPTY), "{error}");
        assert!(error.contains(&sha256_digest(b"tampered")), "{error}");
    }

    #[test]
    fn an_unknown_algorithm_is_refused_not_matched() {
        assert!(verify_digest(b"", "md5:d41d8cd98f00b204e9800998ecf8427e").is_err());
    }
}
