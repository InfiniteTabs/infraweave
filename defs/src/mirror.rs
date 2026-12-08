use serde::{Deserialize, Serialize};

/// What the mirror holds of one OCI module package, stored once per region
/// under `MIRROR#<digest>` the first time a stack is published with it.
///
/// Every object it names is stored under `mirror/sha256/<hex>` by its own
/// digest, exactly as the registry served it, so the copy can be verified,
/// and pushed to a registry again, without the original registry.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MirrorRecord {
    /// The package's manifest digest, `sha256:<hex>`.
    pub digest: String,
    /// The address it was first pulled from, as written.
    pub source: String,
    pub registry: String,
    pub repository: String,
    /// The module zip: the manifest's one `archive/zip` layer.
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

/// The partition key of the record for a package with this manifest digest.
pub fn get_mirror_record_identifier(digest: &str) -> String {
    format!("MIRROR#{digest}")
}

pub const MIRROR_RECORD_SORT_KEY: &str = "META";
