use serde::{Deserialize, Serialize};

/// One module fetched from outside the catalog (OCI, git, archive or registry), stored once per
/// region under `MIRROR#<digest>`. An OCI package is kept exactly as served, so it can be verified
/// and pushed again without the original registry; anything else as a zip of the fetched tree.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MirrorRecord {
    /// The OCI package's manifest digest, or the zip's, `sha256:<hex>`.
    pub digest: String,
    /// `oci`, `git`, `archive` or `registry`.
    #[serde(default = "oci_kind")]
    pub kind: String,
    /// The address it was first fetched from, as written.
    pub source: String,
    /// The host it was fetched from.
    pub registry: String,
    pub repository: String,
    /// What the address resolved to: the OCI tag (its digest is `digest`), a git commit or a
    /// registry version. Empty for an archive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved: Option<String>,
    /// The module zip: the manifest's `archive/zip` layer, or `digest` itself for a zip.
    pub layer_digest: String,
    pub size: u64,
    /// Signatures, attestations and other artifacts that referred to the package when mirrored.
    #[serde(default)]
    pub referrers: Vec<MirroredArtifact>,
    pub mirrored_at: String,
}

/// An artifact referring to a mirrored package, such as a cosign signature, stored the same way.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirroredArtifact {
    /// Its manifest digest.
    pub digest: String,
    /// Its `artifactType`, or `cosign-signature` / `cosign-attestation` for cosign's tag artifacts.
    pub kind: String,
    /// The config and layer blobs its manifest names.
    pub blobs: Vec<String>,
}

fn oci_kind() -> String {
    "oci".to_string()
}

/// The partition key of the record for a package with this manifest digest.
pub fn get_mirror_record_identifier(digest: &str) -> String {
    format!("MIRROR#{digest}")
}

pub const MIRROR_RECORD_SORT_KEY: &str = "META";
