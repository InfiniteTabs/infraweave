//! Fills OpenTofu's module cache from the mirror so `tofu init` installs every called module
//! without downloading. OpenTofu does not check a module it finds there, so the digests checked
//! here are what makes the deployed code the published code.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;

use env_defs::{CachedModule, CachedPackage, CloudProvider, ModuleResp};
use log::info;
use oci_client::manifest::OciImageManifest;
use serde_json::{json, Value};
use stack_compose::{parse_module_source, ModuleSource, SourceFile};

use crate::errors::ModuleError;
use crate::interface::GenericCloudHandler;
use crate::logic::api_module::mirror_key;
use crate::logic::oci_module::module_package_layer;
use crate::logic::stack_hcl::compose_config;
use crate::logic::vendor_plan::within;

pub const MODULES_DIR: &str = ".terraform/modules";
const MANIFEST: &str = "modules.json";

pub fn check_cache_entries(entries: &[CachedModule]) -> Result<(), ModuleError> {
    for entry in entries {
        let digest = &entry.package.digest;
        let sha256 = digest.strip_prefix("sha256:").is_some_and(|hex| {
            hex.len() == 64
                && hex
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        });
        if !sha256 {
            return Err(ModuleError::ValidationError(format!(
                "the cached module {} is named by \"{digest}\", not a sha256 digest",
                entry.key
            )));
        }
        if entry.package.key != mirror_key(digest) {
            return Err(ModuleError::ValidationError(format!(
                "the cached module {} is stored at {}, not under its digest {digest}",
                entry.key, entry.package.key
            )));
        }
        if !matches!(entry.package.kind.as_str(), "oci" | "zip") {
            return Err(ModuleError::ValidationError(format!(
                "the cached module {} is a {} package",
                entry.key, entry.package.kind
            )));
        }
    }
    Ok(())
}

/// Entries of a module called as `site` become `site.<key>`.
pub fn cache_under(call_key: &str, entries: &[CachedModule]) -> Vec<CachedModule> {
    entries
        .iter()
        .map(|entry| CachedModule {
            key: if call_key.is_empty() {
                entry.key.clone()
            } else {
                format!("{call_key}.{}", entry.key)
            },
            ..entry.clone()
        })
        .collect()
}

/// What filling the module cache left for `tofu init` to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CacheFill {
    /// Nothing was recorded: a module published before calls were, or one calling nothing remote.
    NotCached,
    /// Every call is in the cache: `tofu init -get=false`.
    Complete,
    /// Calls, by key, in modules published before calls were recorded; `tofu init` fetches them.
    Partial(Vec<String>),
}

pub async fn fill_module_cache(
    handler: &GenericCloudHandler,
    module: &ModuleResp,
    working_dir: &Path,
) -> Result<CacheFill, ModuleError> {
    if module.module_cache.is_empty() {
        return Ok(CacheFill::NotCached);
    }
    // A stack's calls are keyed from its own root; a module's from its own
    // directory, which the deployment's root calls by the module's name.
    let prefix = if module.stack_data.is_some() {
        ""
    } else {
        module.module.as_str()
    };
    fill(
        handler,
        working_dir,
        prefix,
        &module.module_cache,
        &BTreeMap::new(),
        true,
    )
    .await
}

/// Lets the `tofu init` that locks providers find every module installed instead of fetching it
/// without the publisher's credentials. Packages come from `known`, else from the mirror.
pub async fn seed_module_cache(
    handler: &GenericCloudHandler,
    working_dir: &Path,
    prefix: &str,
    cache: &[CachedModule],
    known: &BTreeMap<String, Vec<u8>>,
) -> Result<(), ModuleError> {
    if cache.is_empty() {
        return Ok(());
    }
    fill(handler, working_dir, prefix, cache, known, false).await?;
    Ok(())
}

/// `strict` refuses a package that cannot be had and a call missing inside a cached package.
async fn fill(
    handler: &GenericCloudHandler,
    working_dir: &Path,
    prefix: &str,
    cache: &[CachedModule],
    known: &BTreeMap<String, Vec<u8>>,
    strict: bool,
) -> Result<CacheFill, ModuleError> {
    check_cache_entries(cache)?;
    let packages: BTreeSet<&CachedPackage> = cache.iter().map(|entry| &entry.package).collect();
    let mut dirs = BTreeMap::new();
    for package in packages {
        let dir = format!("{MODULES_DIR}/{}", package.digest.replacen(':', "-", 1));
        let target = working_dir.join(&dir);
        if !target.exists() {
            let zip = match known.get(&package.digest) {
                Some(zip) => zip.clone(),
                None => match fetch_package(handler, package).await {
                    Ok(zip) => zip,
                    Err(e) if !strict => {
                        log::warn!("{e}; tofu init will fetch it instead");
                        continue;
                    }
                    Err(e) => return Err(e),
                },
            };
            env_utils::unzip_vec_to(&zip, &target).map_err(|e| {
                ModuleError::ValidationError(format!("Could not unpack {}: {e}", package.key))
            })?;
        }
        info!("Took {} ({})", package.key, package.digest);
        dirs.insert(package.digest.clone(), dir);
    }
    let cache: Vec<CachedModule> = cache
        .iter()
        .filter(|entry| dirs.contains_key(&entry.package.digest))
        .cloned()
        .collect();

    let (records, uncovered) = manifest_records(working_dir, prefix, &cache, &dirs, strict)?;
    std::fs::create_dir_all(working_dir.join(MODULES_DIR))
        .and_then(|()| {
            std::fs::write(
                working_dir.join(MODULES_DIR).join(MANIFEST),
                serde_json::to_vec_pretty(&json!({ "Modules": records })).unwrap_or_default(),
            )
        })
        .map_err(|e| ModuleError::ValidationError(format!("Could not write {MANIFEST}: {e}")))?;
    Ok(if uncovered.is_empty() {
        CacheFill::Complete
    } else {
        CacheFill::Partial(uncovered)
    })
}

async fn fetch_package(
    handler: &GenericCloudHandler,
    package: &CachedPackage,
) -> Result<Vec<u8>, ModuleError> {
    let fetch = |key: String| async move {
        let url = handler
            .generate_presigned_url(&key, "modules")
            .await
            .map_err(|e| ModuleError::ValidationError(format!("{key}: {e}")))?;
        let response = reqwest::get(&url)
            .await
            .and_then(|response| response.error_for_status())
            .map_err(|e| ModuleError::ValidationError(format!("Could not fetch {key}: {e}")))?;
        response
            .bytes()
            .await
            .map(|bytes| bytes.to_vec())
            .map_err(|e| ModuleError::ValidationError(format!("Could not fetch {key}: {e}")))
    };
    let check = |bytes: &[u8], digest: &str, key: &str| {
        env_utils::verify_digest(bytes, digest).map_err(|e| {
            ModuleError::ValidationError(format!(
                "{key} in the mirror is not what was published: {e}"
            ))
        })
    };

    let bytes = fetch(package.key.clone()).await?;
    check(&bytes, &package.digest, &package.key)?;
    match package.kind.as_str() {
        "zip" => Ok(bytes),
        "oci" => {
            let manifest: OciImageManifest = serde_json::from_slice(&bytes).map_err(|e| {
                ModuleError::ValidationError(format!("{} is not an OCI manifest: {e}", package.key))
            })?;
            let layer = module_package_layer(&manifest).map_err(|reason| {
                ModuleError::ValidationError(format!("{}: {reason}", package.key))
            })?;
            let key = mirror_key(&layer.digest);
            let zip = fetch(key.clone()).await?;
            check(&zip, &layer.digest, &key)?;
            Ok(zip)
        }
        other => Err(ModuleError::ValidationError(format!(
            "{} is a {other} package, which this runner cannot unpack",
            package.key
        ))),
    }
}

/// The `modules.json` records for the tree and the calls left uncovered. Publishing walked cached
/// packages whole, so a call missing inside one is refused when `strict`.
fn manifest_records(
    working_dir: &Path,
    prefix: &str,
    cache: &[CachedModule],
    dirs: &BTreeMap<String, String>,
    strict: bool,
) -> Result<(Vec<Value>, Vec<String>), ModuleError> {
    let cached: BTreeMap<&str, &CachedModule> = cache
        .iter()
        .map(|entry| (entry.key.as_str(), entry))
        .collect();
    let mut records = vec![json!({ "Key": "", "Source": "", "Dir": "." })];
    let mut uncovered = Vec::new();
    // (key, directory, whether it is inside a package from the cache)
    let mut queue = VecDeque::from([(String::new(), String::new(), false)]);

    while let Some((key, dir, in_cache)) = queue.pop_front() {
        if key.split('.').count() > 64 {
            return Err(ModuleError::ValidationError(format!(
                "module calls nest too deep at {key}"
            )));
        }
        for call in calls_on_disk(&working_dir.join(&dir))? {
            let call_key = if key.is_empty() {
                call.name.clone()
            } else {
                format!("{key}.{}", call.name)
            };
            let local = matches!(
                parse_module_source(&call.source_raw, &compose_config()),
                Ok(ModuleSource::Local(_))
            );
            let (record, reached, reached_in_cache) = if local {
                let reached = within(&dir, &call.source_raw).ok_or_else(|| {
                    ModuleError::ValidationError(format!(
                        "module {call_key} calls \"{}\", outside the deployment",
                        call.source_raw
                    ))
                })?;
                let record = json!({
                    "Key": call_key,
                    "Source": call.source_raw,
                    "Dir": if reached.is_empty() { "." } else { reached.as_str() },
                });
                (record, reached, in_cache)
            } else {
                let relative = if prefix.is_empty() {
                    Some(call_key.as_str())
                } else {
                    call_key.strip_prefix(&format!("{prefix}."))
                };
                let Some(entry) = relative.and_then(|key| cached.get(key)) else {
                    if in_cache && strict {
                        return Err(ModuleError::ValidationError(format!(
                            "module {call_key} calls \"{}\", which was not resolved when the \
                             module holding it was published; publish it again",
                            call.source_raw
                        )));
                    }
                    uncovered.push(format!("{call_key} ({})", call.source_raw));
                    continue;
                };
                if entry.source != call.source_raw {
                    return Err(ModuleError::ValidationError(format!(
                        "module {call_key} calls \"{}\", but was published calling \"{}\"",
                        call.source_raw, entry.source
                    )));
                }
                let package_dir = dirs.get(&entry.package.digest).ok_or_else(|| {
                    ModuleError::ValidationError(format!(
                        "module {call_key}: {} was not taken from the mirror",
                        entry.package.key
                    ))
                })?;
                let reached = if entry.dir.is_empty() {
                    package_dir.clone()
                } else {
                    format!("{package_dir}/{}", entry.dir)
                };
                let mut record = json!({
                    "Key": call_key,
                    "Source": call.source_raw,
                    "Dir": reached,
                });
                if let Some(version) = &entry.version {
                    record["Version"] = json!(version);
                }
                (record, reached, true)
            };
            records.push(record);
            queue.push_back((call_key, reached, reached_in_cache));
        }
    }
    Ok((records, uncovered))
}

fn calls_on_disk(dir: &Path) -> Result<Vec<stack_compose::ModuleCall>, ModuleError> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Ok(Vec::new());
    };
    let mut files: Vec<SourceFile> = Vec::new();
    let mut paths: Vec<_> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_file() && path.extension().is_some_and(|ext| ext == "tf"))
        .collect();
    paths.sort();
    for path in paths {
        let contents = std::fs::read_to_string(&path)
            .map_err(|e| ModuleError::ValidationError(format!("{}: {e}", path.display())))?;
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        files.push(SourceFile::new(name, contents));
    }
    if files.is_empty() {
        return Ok(Vec::new());
    }
    stack_compose::parse_stack(&files, &compose_config())
        .map(|parsed| parsed.module_calls)
        .map_err(|e| ModuleError::ValidationError(format!("{}: {e}", dir.display())))
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::Arc;

    use super::*;
    use crate::interface::TestCloudProvider;
    use crate::logic::oci_module::{MODULE_PACKAGE_ARTIFACT_TYPE, MODULE_PACKAGE_LAYER_TYPE};
    use crate::logic::test_http::serve;

    fn zip_of(files: &[(&str, &str)]) -> Vec<u8> {
        let mut buffer = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(std::io::Cursor::new(&mut buffer));
            for (name, contents) in files {
                zip.start_file(*name, zip::write::SimpleFileOptions::default())
                    .unwrap();
                zip.write_all(contents.as_bytes()).unwrap();
            }
            zip.finish().unwrap();
        }
        buffer
    }

    const SITE: &str = "variable \"name\" { type = string }\nmodule \"inner\" {\n  source = \"oci://registry.acme.invalid/modules/cdn?tag=2\"\n  name   = var.name\n}\noutput \"url\" { value = module.inner.url }\n";
    const CDN: &str = "variable \"name\" { type = string }\noutput \"url\" { value = \"https://${var.name}.example.com\" }\n";
    const GIT_SOURCE: &str = "git::https://git.acme.invalid/net.git?ref=v1";
    const REGISTRY_SOURCE: &str = "registry.acme.invalid/acme/net/null";
    const ARCHIVE_SOURCE: &str = "https://files.acme.invalid/net.zip//site";

    struct Fixture {
        working_dir: tempfile::TempDir,
        module: ModuleResp,
        handler: GenericCloudHandler,
    }

    /// Module `web` calls an OCI package that calls another, a submodule calling git, a module
    /// registry and an https archive; the mirror serves `tampered` instead of the git zip if given.
    async fn fixture(tampered: Option<Vec<u8>>) -> Fixture {
        let site_zip = zip_of(&[("main.tf", SITE)]);
        let cdn_zip = zip_of(&[("main.tf", CDN)]);
        let net_zip = zip_of(&[("modules/net/main.tf", CDN), ("README.md", "x")]);
        let reg_zip = zip_of(&[("main.tf", CDN), ("VERSION", "1.0.3")]);
        let arc_zip = zip_of(&[("site/main.tf", CDN)]);
        let manifest = serde_json::to_vec(&json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "artifactType": MODULE_PACKAGE_ARTIFACT_TYPE,
            "config": {
                "mediaType": "application/vnd.oci.empty.v1+json",
                "digest": env_utils::sha256_digest(b"{}"),
                "size": 2
            },
            "layers": [{
                "mediaType": MODULE_PACKAGE_LAYER_TYPE,
                "digest": env_utils::sha256_digest(&site_zip),
                "size": site_zip.len()
            }]
        }))
        .unwrap();
        let site = CachedPackage {
            kind: "oci".to_string(),
            digest: env_utils::sha256_digest(&manifest),
            key: mirror_key(&env_utils::sha256_digest(&manifest)),
        };
        let cdn = CachedPackage {
            kind: "zip".to_string(),
            digest: env_utils::sha256_digest(&cdn_zip),
            key: mirror_key(&env_utils::sha256_digest(&cdn_zip)),
        };
        let net = CachedPackage {
            kind: "zip".to_string(),
            digest: env_utils::sha256_digest(&net_zip),
            key: mirror_key(&env_utils::sha256_digest(&net_zip)),
        };
        let zip_package = |zip: &[u8]| CachedPackage {
            kind: "zip".to_string(),
            digest: env_utils::sha256_digest(zip),
            key: mirror_key(&env_utils::sha256_digest(zip)),
        };
        let reg = zip_package(&reg_zip);
        let arc = zip_package(&arc_zip);

        let mut objects: BTreeMap<String, Vec<u8>> = BTreeMap::from([
            (format!("/{}", site.key), manifest),
            (
                format!("/{}", mirror_key(&env_utils::sha256_digest(&site_zip))),
                site_zip,
            ),
            (format!("/{}", cdn.key), cdn_zip),
            (format!("/{}", net.key), net_zip),
            (format!("/{}", reg.key), reg_zip),
            (format!("/{}", arc.key), arc_zip),
        ]);
        if let Some(tampered) = tampered {
            objects.insert(format!("/{}", net.key), tampered);
        }
        let server =
            serve(move |path| objects.get(path).map(|body| (200, vec![], body.clone()))).await;
        let address = server.address.clone();
        let mut mock = TestCloudProvider::new();
        mock.expect_generate_presigned_url()
            .returning(move |key, _| Ok(format!("http://{address}/{key}")));
        let handler = GenericCloudHandler::with_provider(Arc::new(mock), None);

        let working_dir = tempfile::tempdir().unwrap();
        let write = |path: &str, contents: &str| {
            let file = working_dir.path().join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, contents).unwrap();
        };
        write(
            "main.tf",
            "module \"web\" {\n  source = \"./Web-0.1.0\"\n}\noutput \"url\" { value = module.web.url }\noutput \"edge\" { value = module.web.edge }\noutput \"reg\" { value = module.web.reg }\noutput \"arc\" { value = module.web.arc }\n",
        );
        write(
            "Web-0.1.0/main.tf",
            &format!(
                "module \"site\" {{\n  source = \"oci://registry.acme.invalid/modules/site?tag=1.2.0\"\n  name   = \"docs\"\n}}\nmodule \"edge\" {{\n  source = \"./modules/edge\"\n}}\nmodule \"reg\" {{\n  source  = \"{REGISTRY_SOURCE}\"\n  version = \"~> 1.0\"\n  name    = \"reg\"\n}}\nmodule \"arc\" {{\n  source = \"{ARCHIVE_SOURCE}\"\n  name   = \"arc\"\n}}\noutput \"url\" {{ value = module.site.url }}\noutput \"edge\" {{ value = module.edge.url }}\noutput \"reg\" {{ value = module.reg.url }}\noutput \"arc\" {{ value = module.arc.url }}\n"
            ),
        );
        write(
            "Web-0.1.0/modules/edge/main.tf",
            &format!("module \"cdn\" {{\n  source = \"{GIT_SOURCE}//modules/net\"\n  name   = \"edge\"\n}}\noutput \"url\" {{ value = module.cdn.url }}\n"),
        );

        let entry = |key: &str, source: &str, package: &CachedPackage, dir: &str| CachedModule {
            key: key.to_string(),
            source: source.to_string(),
            version: None,
            package: package.clone(),
            dir: dir.to_string(),
        };
        let module = ModuleResp {
            module: "web".to_string(),
            module_name: "Web".to_string(),
            version: "0.1.0".to_string(),
            zip_dir: None,
            module_cache: vec![
                entry(
                    "site",
                    "oci://registry.acme.invalid/modules/site?tag=1.2.0",
                    &site,
                    "",
                ),
                entry(
                    "site.inner",
                    "oci://registry.acme.invalid/modules/cdn?tag=2",
                    &cdn,
                    "",
                ),
                entry(
                    "edge.cdn",
                    &format!("{GIT_SOURCE}//modules/net"),
                    &net,
                    "modules/net",
                ),
                CachedModule {
                    version: Some("1.0.3".to_string()),
                    ..entry("reg", REGISTRY_SOURCE, &reg, "")
                },
                entry("arc", ARCHIVE_SOURCE, &arc, "site"),
            ],
            ..Default::default()
        };
        Fixture {
            working_dir,
            module,
            handler,
        }
    }

    #[tokio::test]
    async fn the_cache_holds_every_call_from_the_mirror() {
        let Fixture {
            working_dir,
            module,
            handler,
        } = fixture(None).await;

        assert_eq!(
            fill_module_cache(&handler, &module, working_dir.path())
                .await
                .unwrap(),
            CacheFill::Complete
        );

        let manifest: Value = serde_json::from_slice(
            &std::fs::read(working_dir.path().join(MODULES_DIR).join(MANIFEST)).unwrap(),
        )
        .unwrap();
        let mut keys: Vec<(String, String)> = manifest["Modules"]
            .as_array()
            .unwrap()
            .iter()
            .map(|record| {
                (
                    record["Key"].as_str().unwrap().to_string(),
                    record["Dir"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        keys.sort();
        let dir_of = |package: &CachedPackage| {
            format!("{MODULES_DIR}/{}", package.digest.replacen(':', "-", 1))
        };
        assert_eq!(
            keys,
            vec![
                ("".to_string(), ".".to_string()),
                ("web".to_string(), "Web-0.1.0".to_string()),
                (
                    "web.arc".to_string(),
                    format!("{}/site", dir_of(&module.module_cache[4].package))
                ),
                ("web.edge".to_string(), "Web-0.1.0/modules/edge".to_string()),
                (
                    "web.edge.cdn".to_string(),
                    format!("{}/modules/net", dir_of(&module.module_cache[2].package))
                ),
                (
                    "web.reg".to_string(),
                    dir_of(&module.module_cache[3].package)
                ),
                (
                    "web.site".to_string(),
                    dir_of(&module.module_cache[0].package)
                ),
                (
                    "web.site.inner".to_string(),
                    dir_of(&module.module_cache[1].package)
                ),
            ]
        );

        // And OpenTofu, if it is here, installs and plans from it offline.
        let tofu = |args: &[&str]| {
            std::process::Command::new("tofu")
                .args(args)
                .current_dir(working_dir.path())
                .env("TF_CLI_CONFIG_FILE", "/dev/null")
                .output()
        };
        let Ok(init) = tofu(&["init", "-get=false", "-no-color"]) else {
            return;
        };
        assert!(
            init.status.success(),
            "{}",
            String::from_utf8_lossy(&init.stderr)
        );
        let plan = tofu(&["plan", "-no-color"]).unwrap();
        let plan = String::from_utf8_lossy(&plan.stdout);
        assert!(plan.contains("https://docs.example.com"), "{plan}");
        assert!(plan.contains("https://edge.example.com"), "{plan}");
        assert!(plan.contains("https://reg.example.com"), "{plan}");
        assert!(plan.contains("https://arc.example.com"), "{plan}");
    }

    #[tokio::test]
    async fn a_package_that_is_not_what_was_published_is_refused() {
        let Fixture {
            working_dir,
            module,
            handler,
        } = fixture(Some(zip_of(&[("modules/net/main.tf", "# changed\n")]))).await;

        let error = fill_module_cache(&handler, &module, working_dir.path())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("is not what was published"), "{error}");
    }

    #[tokio::test]
    async fn a_call_whose_source_changed_is_refused() {
        let Fixture {
            working_dir,
            module,
            handler,
        } = fixture(None).await;
        let edge = working_dir.path().join("Web-0.1.0/modules/edge/main.tf");
        let text = std::fs::read_to_string(&edge)
            .unwrap()
            .replace("ref=v1", "ref=v2");
        std::fs::write(&edge, text).unwrap();

        let error = fill_module_cache(&handler, &module, working_dir.path())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("but was published calling"), "{error}");
        assert!(error.contains("ref=v2"), "{error}");
    }

    #[test]
    fn every_cached_module_is_named_and_stored_by_its_sha256() {
        let good = |digest: &str| CachedModule {
            key: "site".to_string(),
            source: "oci://registry.acme.invalid/modules/site?tag=1".to_string(),
            version: None,
            package: CachedPackage {
                kind: "oci".to_string(),
                digest: digest.to_string(),
                key: mirror_key(digest),
            },
            dir: String::new(),
        };
        let digest = format!("sha256:{}", "a".repeat(64));
        assert!(check_cache_entries(&[good(&digest)]).is_ok());

        for bad in [
            "sha256:abc",
            "md5:0123",
            &format!("sha256:{}", "A".repeat(64)),
        ] {
            let error = check_cache_entries(&[good(bad)]).unwrap_err().to_string();
            assert!(error.contains("not a sha256 digest"), "{bad}: {error}");
        }

        let mut elsewhere = good(&digest);
        elsewhere.package.key = "web/web-0.1.0.zip".to_string();
        let error = check_cache_entries(&[elsewhere]).unwrap_err().to_string();
        assert!(error.contains("not under its digest"), "{error}");
    }

    #[test]
    fn a_called_modules_cache_is_keyed_under_the_call() {
        let entry = CachedModule {
            key: "site.inner".to_string(),
            source: "oci://registry.acme.invalid/modules/cdn?tag=2".to_string(),
            version: None,
            package: CachedPackage {
                kind: "zip".to_string(),
                digest: format!("sha256:{}", "a".repeat(64)),
                key: format!("mirror/sha256/{}", "a".repeat(64)),
            },
            dir: String::new(),
        };
        let keys: Vec<String> = cache_under("web", std::slice::from_ref(&entry))
            .into_iter()
            .chain(cache_under("", std::slice::from_ref(&entry)))
            .map(|entry| entry.key)
            .collect();
        assert_eq!(keys, vec!["web.site.inner", "site.inner"]);
    }

    #[tokio::test]
    async fn a_module_without_a_cache_is_left_to_tofu_init() {
        let Fixture {
            working_dir,
            handler,
            ..
        } = fixture(None).await;
        let module = ModuleResp::default();
        assert_eq!(
            fill_module_cache(&handler, &module, working_dir.path())
                .await
                .unwrap(),
            CacheFill::NotCached
        );
        assert!(!working_dir.path().join(MODULES_DIR).exists());
    }

    #[tokio::test]
    async fn a_module_published_before_calls_were_recorded_is_left_to_tofu_init() {
        let Fixture {
            working_dir,
            module,
            handler,
        } = fixture(None).await;
        // An older module beside it, still calling a registry module itself.
        let old = working_dir.path().join("Old-1.0.0/main.tf");
        std::fs::create_dir_all(old.parent().unwrap()).unwrap();
        std::fs::write(
            &old,
            "module \"vpc\" {\n  source  = \"terraform-aws-modules/vpc/aws\"\n  version = \"5.0.0\"\n}\n",
        )
        .unwrap();
        let root = working_dir.path().join("main.tf");
        let mut text = std::fs::read_to_string(&root).unwrap();
        text.push_str("module \"old\" {\n  source = \"./Old-1.0.0\"\n}\n");
        std::fs::write(&root, text).unwrap();

        assert_eq!(
            fill_module_cache(&handler, &module, working_dir.path())
                .await
                .unwrap(),
            CacheFill::Partial(vec!["old.vpc (terraform-aws-modules/vpc/aws)".to_string()])
        );
        let manifest =
            std::fs::read_to_string(working_dir.path().join(MODULES_DIR).join(MANIFEST)).unwrap();
        assert!(manifest.contains("\"web.site.inner\""), "{manifest}");
        assert!(!manifest.contains("old.vpc"), "{manifest}");
    }

    #[tokio::test]
    async fn a_call_missing_inside_a_cached_package_is_refused() {
        let Fixture {
            working_dir,
            mut module,
            handler,
        } = fixture(None).await;
        // The package `site` calls `inner`, but the record lost it.
        module
            .module_cache
            .retain(|entry| entry.key != "site.inner");

        let error = fill_module_cache(&handler, &module, working_dir.path())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("web.site.inner"), "{error}");
        assert!(error.contains("publish it again"), "{error}");
    }

    #[tokio::test]
    #[ignore = "needs tofu, and the network to fetch a provider"]
    async fn a_seeded_build_locks_the_providers_its_called_modules_need() {
        // The registry does not exist; the package needs the random provider.
        let package = zip_of(&[(
            "main.tf",
            "terraform {\n  required_providers {\n    random = { source = \"hashicorp/random\" }\n  }\n}\nresource \"random_id\" \"this\" {\n  byte_length = 4\n}\n",
        )]);
        let digest = env_utils::sha256_digest(&package);
        let source = "oci://registry.acme.invalid/modules/rand?tag=1";
        let build = tempfile::tempdir().unwrap();
        let write = |path: &str, contents: &str| {
            let file = build.path().join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, contents).unwrap();
        };
        write(
            "main.tf",
            "module \"web\" {\n  source = \"./Web-0.1.0\"\n}\n",
        );
        write(
            "Web-0.1.0/main.tf",
            &format!("module \"rand\" {{\n  source = \"{source}\"\n}}\n"),
        );
        let cache = vec![CachedModule {
            key: "rand".to_string(),
            source: source.to_string(),
            version: None,
            package: CachedPackage {
                kind: "zip".to_string(),
                digest: digest.clone(),
                key: mirror_key(&digest),
            },
            dir: String::new(),
        }];
        let handler = GenericCloudHandler::with_provider(Arc::new(TestCloudProvider::new()), None);

        seed_module_cache(
            &handler,
            build.path(),
            "web",
            &cache,
            &BTreeMap::from([(digest, package)]),
        )
        .await
        .unwrap();

        // What the container that locks providers runs.
        let init = std::process::Command::new("tofu")
            .args(["init", "-no-color"])
            .current_dir(build.path())
            .env("TF_CLI_CONFIG_FILE", "/dev/null")
            .output()
            .expect("tofu");
        assert!(
            init.status.success(),
            "{}",
            String::from_utf8_lossy(&init.stderr)
        );
        let lock = std::fs::read_to_string(build.path().join(".terraform.lock.hcl")).unwrap();
        assert!(lock.contains("hashicorp/random"), "{lock}");
    }
}
