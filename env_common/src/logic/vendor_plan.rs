//! Following the modules an OCI package calls, so a stack is vendored whole.
//!
//! A package is unpacked into the stack as it is, so whatever its own modules
//! call has to come with it. Publishing follows each call:
//!
//! * another OCI package is pulled, checked and walked in turn;
//! * a catalog module is resolved and vendored, and not walked, since it is a
//!   published artifact;
//! * a relative path travels inside its package.
//!
//! Anything else would be fetched by `tofu init` at deploy time, so it is
//! refused. A package reached twice is vendored once; a package that calls
//! itself, directly or not, is refused with the loop spelled out. Once the
//! packages are unpacked, each call is rewritten to the vendored copy.

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;

use stack_compose::{
    parse_module_source, InputValue, ModuleCall, ModuleSource, OciReference, OciSource, SourceFile,
};

use crate::logic::oci_module::pull_module_package;
use crate::logic::stack_hcl::{compose_config, download_catalog_zip, resolve_one};
use crate::{errors::ModuleError, interface::GenericCloudHandler};

/// How deep calls may nest before publishing gives up.
const MAX_DEPTH: usize = 16;

/// Everything one top-level OCI call brings into the stack.
#[derive(Debug, Clone, Default)]
pub struct VendorPlan {
    /// Each package to unpack, by the directory it goes in.
    pub packages: BTreeMap<String, VendoredPackage>,
    /// The modules called from inside the packages, for the stack record.
    pub lock: Vec<LockEntry>,
}

#[derive(Debug, Clone)]
pub struct VendoredPackage {
    pub dir: String,
    pub zip: Vec<u8>,
    /// A catalog module's zip carries a generated root next to the module,
    /// which is removed once unpacked. Catalog modules are not walked.
    pub catalog: bool,
    pub rewrites: Vec<Rewrite>,
}

/// A module call to point at a vendored copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rewrite {
    /// Relative to the package directory.
    pub file: String,
    /// The module block's label.
    pub module: String,
    pub source: String,
}

/// A module called from inside a package.
#[derive(Debug, Clone)]
pub struct LockEntry {
    /// Where the call sits, by block label from the stack down: `site.cdn`.
    pub path: String,
    pub module: String,
    pub version: String,
    /// The `source` as written, for an OCI package.
    pub source: Option<String>,
    pub digest: String,
    pub track: String,
    pub s3_key: String,
}

struct Pending {
    path: String,
    raw: String,
    digest: String,
    zip: Vec<u8>,
    /// The packages above this one, outermost first: `(path, source, digest)`.
    ancestors: Vec<(String, String, String)>,
}

/// Walks the package a top-level call pulled, and everything it calls.
pub async fn plan_package(
    handler: &GenericCloudHandler,
    call_path: &str,
    source: &OciSource,
    digest: &str,
    zip: &[u8],
) -> Result<VendorPlan, ModuleError> {
    let mut plan = VendorPlan::default();
    let mut queue = VecDeque::from([Pending {
        path: call_path.to_string(),
        raw: source.raw.clone(),
        digest: digest.to_string(),
        zip: zip.to_vec(),
        ancestors: Vec::new(),
    }]);

    while let Some(pending) = queue.pop_front() {
        let dir = OciSource::package_dir(&pending.digest);
        if plan.packages.contains_key(&dir) {
            continue;
        }
        if pending.ancestors.len() >= MAX_DEPTH {
            return Err(ModuleError::ValidationError(format!(
                "{} is nested more than {MAX_DEPTH} packages deep",
                pending.raw
            )));
        }
        let mut chain = pending.ancestors.clone();
        chain.push((
            pending.path.clone(),
            pending.raw.clone(),
            pending.digest.clone(),
        ));

        let mut rewrites = Vec::new();
        for call in package_calls(&pending.zip, &pending.raw)? {
            let path = format!("{}.{}", pending.path, call.name);
            let file_dir = Path::new(&dir)
                .join(&call.file)
                .parent()
                .map(|parent| parent.to_string_lossy().into_owned())
                .unwrap_or_else(|| dir.clone());
            match &call.source {
                ModuleSource::Local(_) => {}
                ModuleSource::Oci(nested) => {
                    let package = pull_module_package(nested).await?;
                    if let Some(start) = chain.iter().position(|(_, _, d)| d == &package.digest) {
                        let mut loop_ = chain[start..]
                            .iter()
                            .map(|(path, raw, _)| format!("{path} ({raw})"))
                            .collect::<Vec<_>>();
                        loop_.push(format!("{path} ({})", nested.raw));
                        return Err(ModuleError::ValidationError(format!(
                            "Module cycle: {}",
                            loop_.join(" -> ")
                        )));
                    }
                    let target = nested.vendor_path(&package.digest);
                    rewrites.push(Rewrite {
                        file: call.file.clone(),
                        module: call.name.clone(),
                        source: relative_to(&file_dir, target.trim_start_matches("./")),
                    });
                    plan.lock.push(LockEntry {
                        path: path.clone(),
                        module: nested.name().to_string(),
                        version: match &nested.reference {
                            OciReference::Tag(tag) => tag.clone(),
                            OciReference::Digest(digest) => digest.clone(),
                        },
                        source: Some(nested.raw.clone()),
                        digest: package.digest.clone(),
                        track: String::new(),
                        s3_key: String::new(),
                    });
                    queue.push_back(Pending {
                        path,
                        raw: nested.raw.clone(),
                        digest: package.digest,
                        zip: package.zip,
                        ancestors: chain.clone(),
                    });
                }
                ModuleSource::InfraWeave(catalog) => {
                    let constraint = call.version_constraint().ok_or_else(|| {
                        ModuleError::ValidationError(format!(
                            "module \"{}\" in {} has no version to resolve",
                            call.name, pending.raw
                        ))
                    })?;
                    let module =
                        resolve_one(handler, &catalog.module, &call.track(), constraint).await?;
                    if module.module_type == "stack" {
                        return Err(ModuleError::ValidationError(format!(
                            "module \"{}\" in {} calls the stack {}; a stack cannot be called \
                             from inside a package",
                            call.name, pending.raw, module.module
                        )));
                    }
                    let zip = download_catalog_zip(handler, &module).await?;
                    let digest = module
                        .digest
                        .clone()
                        .unwrap_or_else(|| env_utils::sha256_digest(&zip));
                    let catalog_dir = OciSource::package_dir(&digest);
                    let target = format!("{catalog_dir}/{}-{}", module.module_name, module.version);
                    rewrites.push(Rewrite {
                        file: call.file.clone(),
                        module: call.name.clone(),
                        source: relative_to(&file_dir, &target),
                    });
                    plan.lock.push(LockEntry {
                        path,
                        module: module.module.clone(),
                        version: module.version.clone(),
                        source: None,
                        digest,
                        track: module.track.clone(),
                        s3_key: module.s3_key.clone(),
                    });
                    plan.packages
                        .entry(catalog_dir.clone())
                        .or_insert(VendoredPackage {
                            dir: catalog_dir,
                            zip,
                            catalog: true,
                            rewrites: Vec::new(),
                        });
                }
                ModuleSource::Foreign(raw) => {
                    return Err(ModuleError::ValidationError(format!(
                        "module \"{}\" in {} ({}) calls \"{raw}\", which would be downloaded \
                         at every deploy. Only OCI packages, catalog modules and relative paths \
                         can be vendored.",
                        call.name, pending.raw, call.file
                    )))
                }
            }
        }

        plan.packages.insert(
            dir.clone(),
            VendoredPackage {
                dir,
                zip: pending.zip,
                catalog: false,
                rewrites,
            },
        );
    }

    Ok(plan)
}

/// Every module call in a package, with `file` relative to the package root.
fn package_calls(zip: &[u8], raw: &str) -> Result<Vec<ModuleCall>, ModuleError> {
    let files = env_utils::read_tf_files_from_zip(zip)
        .map_err(|e| ModuleError::ZipError(format!("{raw}: {e}")))?;
    let mut by_dir: BTreeMap<String, Vec<SourceFile>> = BTreeMap::new();
    for (path, contents) in files {
        let dir = Path::new(&path)
            .parent()
            .map(|parent| parent.to_string_lossy().into_owned())
            .unwrap_or_default();
        by_dir
            .entry(dir)
            .or_default()
            .push(SourceFile::new(path, contents));
    }

    let config = compose_config();
    let mut calls = Vec::new();
    for files in by_dir.into_values() {
        let parsed = stack_compose::parse_stack(&files, &config)
            .map_err(|e| ModuleError::HclStackParseError(format!("{raw}: {e}")))?;
        calls.extend(parsed.module_calls);
    }
    Ok(calls)
}

fn relative_to(from_dir: &str, target: &str) -> String {
    let depth = Path::new(from_dir).components().count();
    format!("{}{target}", "../".repeat(depth))
}

/// Unpacks a plan's packages under `build_dir` and points every call in them at
/// the vendored copies, then checks that nothing in an OCI package still points
/// anywhere remote.
pub fn apply(plan: &VendorPlan, build_dir: &Path) -> Result<(), ModuleError> {
    for package in plan.packages.values() {
        let target = build_dir.join(&package.dir);
        if !target.exists() {
            env_utils::unzip_vec_to(&package.zip, &target).map_err(|e| {
                ModuleError::ZipError(format!("Failed to unpack {}: {e}", package.dir))
            })?;
            if package.catalog {
                env_utils::clean_root(&target).map_err(|e| {
                    ModuleError::ZipError(format!("Failed to clean {}: {e}", package.dir))
                })?;
            }
        }
        for rewrite in &package.rewrites {
            let file = target.join(&rewrite.file);
            let text = std::fs::read_to_string(&file)
                .map_err(|e| ModuleError::ZipError(format!("{}: {e}", file.display())))?;
            let rewritten = stack_compose::set_block_attribute(
                &text,
                "module",
                &rewrite.module,
                "source",
                &InputValue::Literal(serde_json::Value::String(rewrite.source.clone())),
            )
            .and_then(|text| {
                stack_compose::remove_block_attribute(&text, "module", &rewrite.module, "version")
            })
            .map_err(|e| ModuleError::ValidationError(format!("{}: {e}", file.display())))?;
            std::fs::write(&file, rewritten)
                .map_err(|e| ModuleError::ZipError(format!("{}: {e}", file.display())))?;
        }
    }

    for package in plan.packages.values().filter(|package| !package.catalog) {
        check_closed(&build_dir.join(&package.dir))?;
    }
    Ok(())
}

/// Fails if any module call under `dir` still points somewhere `tofu init`
/// would have to download from.
fn check_closed(dir: &Path) -> Result<(), ModuleError> {
    let config = compose_config();
    for entry in walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "tf"))
    {
        let path = entry.path();
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        let Ok(body) = hcl::parse(&text) else {
            continue;
        };
        for block in body.blocks().filter(|block| block.identifier() == "module") {
            let Some(hcl::Expression::String(called)) = block
                .body()
                .attributes()
                .find(|attribute| attribute.key() == "source")
                .map(|attribute| attribute.expr())
            else {
                continue;
            };
            if !matches!(
                parse_module_source(called, &config),
                Ok(ModuleSource::Local(_))
            ) {
                return Err(ModuleError::ValidationError(format!(
                    "{} still calls \"{called}\" after vendoring",
                    path.display()
                )));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_relative_source_climbs_out_of_the_calling_directory() {
        assert_eq!(
            relative_to(".modules/aaaa", ".modules/bbbb"),
            "../../.modules/bbbb"
        );
        assert_eq!(
            relative_to(".modules/aaaa/modules/cdn", ".modules/bbbb/sub"),
            "../../../../.modules/bbbb/sub"
        );
    }
}
