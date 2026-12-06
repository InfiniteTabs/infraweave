//! Follows what a module calls, as `tofu init` would, so it is published whole. Calls from
//! elsewhere are kept as written and recorded ([`Mode::Cache`]) or unpacked and rewritten
//! ([`Mode::Bundle`]); the `infraweave::` shorthand, which OpenTofu cannot read, is always bundled.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::Path;

use stack_compose::{
    parse_module_source, InputValue, ModuleCall, ModuleSource, OciReference, OciSource, SourceFile,
};

use env_defs::{CachedModule, CachedPackage, MirrorRecord, StackModule};

use crate::logic::api_module::mirror_key;
use crate::logic::module_cache::cache_under;
use crate::logic::module_package;
use crate::logic::oci_mirror::MirrorCopy;
use crate::logic::oci_module::{pull_module_package, OciModulePackage};
use crate::logic::remote_module::{fetch_remote, RemoteKind, RemoteModule};
use crate::logic::stack_hcl::{compose_config, download_catalog_zip, resolve_catalog_call};
use crate::{errors::ModuleError, interface::GenericCloudHandler};

/// How deep calls may nest before publishing gives up.
const MAX_DEPTH: usize = 16;

const MAX_CALLS: usize = 5000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Left as written and recorded, for the runner to take from the mirror.
    Cache,
    /// Unpacked inside, and the call rewritten to the copy.
    Bundle,
}

#[derive(Debug, Clone, Default)]
pub struct VendorPlan {
    /// By unpacked directory: `.modules/<hex>`, or empty for the module's own directory.
    pub packages: BTreeMap<String, VendoredPackage>,
    pub calls: Vec<CallRecord>,
    /// What the runner puts where `tofu init` looks, for calls kept as written.
    pub cache: Vec<CachedModule>,
    /// Why calls may resolve differently when published again.
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct VendoredPackage {
    pub dir: String,
    pub zip: Vec<u8>,
    /// A catalog module's zip carries a generated root next to the module,
    /// which is removed once unpacked. Catalog modules are not walked.
    pub catalog: bool,
    /// Unpacked into what is published, rather than taken from the mirror when deployed.
    pub bundled: bool,
    /// How the runner fetches it from the mirror and checks it.
    pub cached: Option<CachedPackage>,
    pub rewrites: Vec<Rewrite>,
    /// The called modules' directories and the local directories they reach.
    pub walked: BTreeSet<String>,
    pub files: Vec<(String, String)>,
    /// Only for a module fetched from git, an archive or a registry.
    pub record: Option<MirrorRecord>,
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

#[derive(Debug, Clone)]
pub struct CallRecord {
    /// OpenTofu's key for the call: `site`, `edge.cdn`, `site.inner`.
    pub path: String,
    pub module: String,
    /// The catalog version, the OCI tag, or what a remote module is pinned by:
    /// a git commit or a registry version (empty for an archive).
    pub version: String,
    /// The `source` as written, for anything but a catalog module.
    pub source: Option<String>,
    pub digest: String,
    pub track: String,
    pub s3_key: String,
}

impl CallRecord {
    pub fn recorded(&self) -> StackModule {
        StackModule {
            module: self.module.clone(),
            version: self.version.clone(),
            track: self.track.clone(),
            s3_key: self.s3_key.clone(),
            source: self.source.clone(),
            digest: Some(self.digest.clone()),
            path: Some(self.path.clone()),
        }
    }
}

impl VendorPlan {
    /// Modules from git, archives and registries; OCI packages are mirrored with their signatures.
    pub fn mirror_copies(&self) -> Vec<MirrorCopy> {
        self.packages
            .values()
            .filter(|package| !package.bundled && !package.catalog)
            .filter_map(|package| {
                let record = package.record.clone()?;
                Some(MirrorCopy {
                    objects: BTreeMap::from([(record.digest.clone(), package.zip.clone())]),
                    record,
                })
            })
            .collect()
    }

    /// Zips kept for the runner, by digest, to fill a build directory's module cache.
    pub fn cached_zips(&self) -> BTreeMap<String, Vec<u8>> {
        self.packages
            .values()
            .filter(|package| !package.bundled)
            .filter_map(|package| {
                let cached = package.cached.as_ref()?;
                Some((cached.digest.clone(), package.zip.clone()))
            })
            .collect()
    }
}

struct Visit {
    /// OpenTofu's key for the module: empty for the root.
    key: String,
    /// The package it is in, by its key in [`VendorPlan::packages`].
    package: String,
    dir: String,
    /// The address of the package, for messages.
    raw: String,
    /// The packages above it, outermost first: `(key, source, digest, directory)`.
    ancestors: Vec<(String, String, String, String)>,
}

pub async fn plan_package(
    handler: &GenericCloudHandler,
    call_path: &str,
    source: &OciSource,
    digest: &str,
    zip: &[u8],
) -> Result<VendorPlan, ModuleError> {
    let dir = OciSource::package_dir(digest);
    let root = VendoredPackage {
        dir: dir.clone(),
        zip: zip.to_vec(),
        catalog: false,
        bundled: true,
        cached: None,
        rewrites: Vec::new(),
        walked: BTreeSet::new(),
        files: env_utils::read_tf_files_from_zip(zip)
            .map_err(|e| ModuleError::ZipError(format!("{}: {e}", source.raw)))?,
        record: None,
    };
    let visit = Visit {
        key: call_path.to_string(),
        package: dir,
        dir: source.subdir.clone().unwrap_or_default(),
        raw: source.raw.clone(),
        ancestors: vec![(
            call_path.to_string(),
            source.raw.clone(),
            digest.to_string(),
            source.subdir.clone().unwrap_or_default(),
        )],
    };
    walk(handler, Mode::Bundle, root, visit).await
}

/// `name` names the module in messages.
pub async fn plan_directory(
    handler: &GenericCloudHandler,
    directory: &Path,
    name: &str,
) -> Result<VendorPlan, ModuleError> {
    let root = VendoredPackage {
        dir: String::new(),
        zip: Vec::new(),
        catalog: false,
        bundled: true,
        cached: None,
        rewrites: Vec::new(),
        walked: BTreeSet::new(),
        files: directory_tf_files(directory)?,
        record: None,
    };
    let visit = Visit {
        key: String::new(),
        package: String::new(),
        dir: String::new(),
        raw: name.to_string(),
        ancestors: Vec::new(),
    };
    walk(handler, Mode::Cache, root, visit).await
}

fn directory_tf_files(directory: &Path) -> Result<Vec<(String, String)>, ModuleError> {
    let mut files = Vec::new();
    for entry in walkdir::WalkDir::new(directory)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|entry| !is_fetched(entry.path()))
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file())
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "tf"))
    {
        let path = entry
            .path()
            .strip_prefix(directory)
            .unwrap_or(entry.path())
            .to_string_lossy()
            .replace('\\', "/");
        let contents = std::fs::read_to_string(entry.path())
            .map_err(|e| ModuleError::ZipError(format!("{}: {e}", entry.path().display())))?;
        files.push((path, contents));
    }
    Ok(files)
}

/// `.terraform/` and `.modules/`: downloaded or bundled code, not the author's.
fn is_fetched(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name == ".terraform" || name == ".modules")
}

/// Another directory of the same tree is another module: a repository's modules call each other.
fn refuse_cycle(
    chain: &[(String, String, String, String)],
    key: &str,
    raw: &str,
    digest: &str,
    dir: &str,
) -> Result<(), ModuleError> {
    let Some(start) = chain
        .iter()
        .position(|(_, _, d, at)| d == digest && at == dir)
    else {
        return Ok(());
    };
    let mut loop_ = chain[start..]
        .iter()
        .map(|(key, raw, _, _)| format!("{key} ({raw})"))
        .collect::<Vec<_>>();
    loop_.push(format!("{key} ({raw})"));
    Err(ModuleError::ValidationError(format!(
        "Module cycle: {}",
        loop_.join(" -> ")
    )))
}

enum Fetched {
    Oci(OciModulePackage),
    Remote(RemoteModule),
}

async fn walk(
    handler: &GenericCloudHandler,
    mode: Mode,
    root: VendoredPackage,
    visit: Visit,
) -> Result<VendorPlan, ModuleError> {
    let mut plan = VendorPlan::default();
    plan.packages.insert(root.dir.clone(), root);
    let mut fetched: HashMap<String, Fetched> = HashMap::new();
    let mut queue = VecDeque::from([visit]);
    let mut calls = 0;

    while let Some(visit) = queue.pop_front() {
        let package = plan
            .packages
            .get_mut(&visit.package)
            .expect("registered before it is visited");
        package.walked.insert(visit.dir.clone());
        let files = package.files.clone();

        let mut rewrites = Vec::new();
        for call in calls_in(&files, &visit.dir, &visit.raw)? {
            calls += 1;
            if calls > MAX_CALLS {
                return Err(ModuleError::ValidationError(format!(
                    "{} calls more than {MAX_CALLS} modules, counting every call",
                    visit.raw
                )));
            }
            let key = join_key(&visit.key, &call.name);
            if key.split('.').count() > 4 * MAX_DEPTH {
                return Err(ModuleError::ValidationError(format!(
                    "module calls in {} nest too deep at {key}; does a module call itself?",
                    visit.raw
                )));
            }
            let file_dir = join_dirs(&visit.package, &parent_of(&call.file));
            let rewrite = |target: &str| Rewrite {
                file: call.file.clone(),
                module: call.name.clone(),
                source: relative_to(&file_dir, target),
            };

            match &call.source {
                ModuleSource::Local(relative) => {
                    let reached = within(&visit.dir, relative).ok_or_else(|| {
                        ModuleError::ValidationError(format!(
                            "module \"{}\" in {} ({}) calls \"{relative}\", outside what is \
                             published with it",
                            call.name, visit.raw, call.file
                        ))
                    })?;
                    queue.push_back(Visit {
                        key,
                        package: visit.package.clone(),
                        dir: reached,
                        raw: visit.raw.clone(),
                        ancestors: visit.ancestors.clone(),
                    });
                }
                ModuleSource::Oci(nested) => {
                    let identity = format!(
                        "oci {}/{} {:?}",
                        nested.registry, nested.repository, nested.reference
                    );
                    if !fetched.contains_key(&identity) {
                        let package = pull_module_package(nested).await?;
                        fetched.insert(identity.clone(), Fetched::Oci(package));
                    }
                    let Some(Fetched::Oci(package)) = fetched.get(&identity) else {
                        unreachable!("an OCI identity holds an OCI package")
                    };
                    let module_dir = nested.subdir.clone().unwrap_or_default();
                    refuse_cycle(
                        &visit.ancestors,
                        &key,
                        &nested.raw,
                        &package.digest,
                        &module_dir,
                    )?;
                    let pinned =
                        module_package::published_tag(handler, nested, &package.digest).await?;
                    if let (OciReference::Tag(tag), false) = (&nested.reference, pinned) {
                        plan.warnings.push(unpinned_warning(
                            &key,
                            &call.source_raw,
                            &format!("the tag {tag} can be moved"),
                            &package.digest,
                            &format!("source = \"{}\"", oci_by_digest(nested, &package.digest)),
                        ));
                    }
                    let dir = OciSource::package_dir(&package.digest);
                    let cached = CachedPackage {
                        kind: "oci".to_string(),
                        digest: package.digest.clone(),
                        key: mirror_key(&package.digest),
                    };
                    if !plan.packages.contains_key(&dir) {
                        let files = env_utils::read_tf_files_from_zip(&package.zip)
                            .map_err(|e| ModuleError::ZipError(format!("{}: {e}", nested.raw)))?;
                        plan.packages.insert(
                            dir.clone(),
                            VendoredPackage {
                                dir: dir.clone(),
                                zip: package.zip.clone(),
                                catalog: false,
                                bundled: mode == Mode::Bundle,
                                cached: Some(cached.clone()),
                                rewrites: Vec::new(),
                                walked: BTreeSet::new(),
                                files,
                                record: None,
                            },
                        );
                    }
                    match mode {
                        Mode::Bundle => rewrites.push(rewrite(&join_dirs(&dir, &module_dir))),
                        Mode::Cache => plan.cache.push(CachedModule {
                            key: key.clone(),
                            source: call.source_raw.clone(),
                            version: None,
                            package: cached,
                            dir: module_dir.clone(),
                        }),
                    }
                    plan.calls.push(CallRecord {
                        path: key.clone(),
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
                    let mut ancestors = visit.ancestors.clone();
                    ancestors.push((
                        key.clone(),
                        nested.raw.clone(),
                        package.digest.clone(),
                        module_dir.clone(),
                    ));
                    if ancestors.len() > MAX_DEPTH {
                        return Err(ModuleError::ValidationError(format!(
                            "{} is nested more than {MAX_DEPTH} packages deep",
                            nested.raw
                        )));
                    }
                    queue.push_back(Visit {
                        key,
                        package: dir,
                        dir: module_dir,
                        raw: nested.raw.clone(),
                        ancestors,
                    });
                }
                ModuleSource::Foreign(raw) => {
                    let identity = format!("remote {raw} {:?}", call.version);
                    if !fetched.contains_key(&identity) {
                        let module = fetch_remote(raw, call.version.as_deref()).await?;
                        fetched.insert(identity.clone(), Fetched::Remote(module));
                    }
                    let Some(Fetched::Remote(module)) = fetched.get(&identity) else {
                        unreachable!("a remote identity holds a remote module")
                    };
                    let module_dir = module.subdir.clone().unwrap_or_default();
                    refuse_cycle(&visit.ancestors, &key, raw, &module.digest, &module_dir)?;
                    if let Some((reason, specific)) =
                        remote_unpinned(module, raw, call.version.as_deref())
                    {
                        plan.warnings.push(unpinned_warning(
                            &key,
                            &call.source_raw,
                            &reason,
                            module.resolved.as_deref().unwrap_or(&module.digest),
                            &specific,
                        ));
                    }
                    let dir = OciSource::package_dir(&module.digest);
                    let cached = CachedPackage {
                        kind: "zip".to_string(),
                        digest: module.digest.clone(),
                        key: mirror_key(&module.digest),
                    };
                    if !plan.packages.contains_key(&dir) {
                        let files = env_utils::read_tf_files_from_zip(&module.zip)
                            .map_err(|e| ModuleError::ZipError(format!("{raw}: {e}")))?;
                        plan.packages.insert(
                            dir.clone(),
                            VendoredPackage {
                                dir: dir.clone(),
                                zip: module.zip.clone(),
                                catalog: false,
                                bundled: mode == Mode::Bundle,
                                cached: Some(cached.clone()),
                                rewrites: Vec::new(),
                                walked: BTreeSet::new(),
                                files,
                                record: Some(MirrorRecord {
                                    digest: module.digest.clone(),
                                    kind: match module.source.kind {
                                        RemoteKind::Git => "git",
                                        RemoteKind::Archive => "archive",
                                        RemoteKind::Registry => "registry",
                                    }
                                    .to_string(),
                                    source: raw.clone(),
                                    registry: module.source.host.clone(),
                                    repository: module.source.repository.clone(),
                                    resolved: module.resolved.clone(),
                                    layer_digest: module.digest.clone(),
                                    size: module.zip.len() as u64,
                                    referrers: Vec::new(),
                                    mirrored_at: env_utils::get_timestamp(),
                                }),
                            },
                        );
                    }
                    match mode {
                        Mode::Bundle => rewrites.push(rewrite(&join_dirs(&dir, &module_dir))),
                        Mode::Cache => plan.cache.push(CachedModule {
                            key: key.clone(),
                            source: call.source_raw.clone(),
                            // OpenTofu records the version of a registry module.
                            version: (module.source.kind == RemoteKind::Registry)
                                .then(|| module.resolved.clone())
                                .flatten(),
                            package: cached,
                            dir: module_dir.clone(),
                        }),
                    }
                    plan.calls.push(CallRecord {
                        path: key.clone(),
                        module: module.source.name(),
                        version: module.resolved.clone().unwrap_or_default(),
                        source: Some(raw.clone()),
                        digest: module.digest.clone(),
                        track: String::new(),
                        s3_key: String::new(),
                    });
                    let mut ancestors = visit.ancestors.clone();
                    ancestors.push((
                        key.clone(),
                        raw.clone(),
                        module.digest.clone(),
                        module_dir.clone(),
                    ));
                    if ancestors.len() > MAX_DEPTH {
                        return Err(ModuleError::ValidationError(format!(
                            "{raw} is nested more than {MAX_DEPTH} packages deep"
                        )));
                    }
                    queue.push_back(Visit {
                        key,
                        package: dir,
                        dir: module_dir,
                        raw: raw.clone(),
                        ancestors,
                    });
                }
                ModuleSource::InfraWeave(catalog) => {
                    let constraint = call.version_constraint().ok_or_else(|| {
                        ModuleError::ValidationError(format!(
                            "module \"{}\" in {} has no version to resolve",
                            call.name, visit.raw
                        ))
                    })?;
                    let module =
                        resolve_catalog_call(handler, &call, &catalog.module, constraint).await?;
                    if module.module_type == "stack" {
                        return Err(ModuleError::ValidationError(format!(
                            "module \"{}\" in {} calls the stack {}; a stack cannot be called \
                             from inside a module",
                            call.name, visit.raw, module.module
                        )));
                    }
                    if let Some(reason) = range_unpinned(constraint, &call.track()) {
                        plan.warnings.push(unpinned_warning(
                            &key,
                            &call.source_raw,
                            &reason,
                            &module.version,
                            &format!("version = \"{}\"", module.version),
                        ));
                    }
                    let zip = download_catalog_zip(handler, &module).await?;
                    let digest = module
                        .digest
                        .clone()
                        .unwrap_or_else(|| env_utils::sha256_digest(&zip));
                    let dir = OciSource::package_dir(&digest);
                    let module_dir = module.module_path();
                    // OpenTofu reads a registry address, so it can stay as
                    // written; the shorthand it cannot read is bundled.
                    let kept = mode == Mode::Cache
                        && catalog.registry_host.is_some()
                        && module
                            .digest
                            .as_ref()
                            .is_some_and(|digest| module.s3_key == mirror_key(digest));
                    let cached = CachedPackage {
                        kind: "zip".to_string(),
                        digest: digest.clone(),
                        key: module.s3_key.clone(),
                    };
                    let package = plan.packages.entry(dir.clone()).or_insert(VendoredPackage {
                        dir: dir.clone(),
                        zip,
                        catalog: true,
                        bundled: false,
                        cached: Some(cached.clone()),
                        rewrites: Vec::new(),
                        walked: BTreeSet::new(),
                        files: Vec::new(),
                        record: None,
                    });
                    if kept {
                        plan.cache.push(CachedModule {
                            key: key.clone(),
                            source: call.source_raw.clone(),
                            version: Some(module.version.clone()),
                            package: cached,
                            dir: module_dir.clone(),
                        });
                    } else {
                        package.bundled = true;
                        rewrites.push(rewrite(&join_dirs(&dir, &module_dir)));
                    }
                    // What it keeps as written comes along, under this call.
                    plan.cache.extend(cache_under(&key, &module.module_cache));
                    plan.calls.push(CallRecord {
                        path: key,
                        module: module.module.clone(),
                        version: module.version.clone(),
                        source: None,
                        digest,
                        track: module.track.clone(),
                        s3_key: module.s3_key.clone(),
                    });
                }
            }
        }
        let package = plan
            .packages
            .get_mut(&visit.package)
            .expect("registered before it is visited");
        for rewrite in rewrites {
            if !package.rewrites.contains(&rewrite) {
                package.rewrites.push(rewrite);
            }
        }
    }

    Ok(plan)
}

pub(crate) fn unpinned_warning(
    key: &str,
    source: &str,
    reason: &str,
    frozen: &str,
    specific: &str,
) -> String {
    format!(
        "{key} calls \"{source}\": {reason}. This version freezes it as {frozen}; be specific \
         to choose for yourself: {specific}"
    )
}

pub(crate) fn oci_by_digest(source: &OciSource, digest: &str) -> String {
    let subdir = source
        .subdir
        .as_ref()
        .map(|subdir| format!("//{subdir}"))
        .unwrap_or_default();
    format!(
        "oci://{}/{}{subdir}?digest={digest}",
        source.registry, source.repository
    )
}

fn with_param(raw: &str, name: &str, value: &str) -> String {
    let (address, query) = raw.split_once('?').unwrap_or((raw, ""));
    let mut params: Vec<String> = query
        .split('&')
        .filter(|pair| !pair.is_empty() && !pair.starts_with(&format!("{name}=")))
        .map(str::to_string)
        .collect();
    params.push(format!("{name}={value}"));
    format!("{address}?{}", params.join("&"))
}

pub(crate) fn range_unpinned(constraint: &str, track: &str) -> Option<String> {
    stack_compose::version::exact_pin_for_track(constraint, track)
        .is_none()
        .then(|| format!("the version \"{constraint}\" is a range"))
}

/// Why a remote call names no one thing, and how to name it; `None` when it is pinned.
fn remote_unpinned(
    module: &RemoteModule,
    raw: &str,
    constraint: Option<&str>,
) -> Option<(String, String)> {
    let resolved = module.resolved.clone().unwrap_or_default();
    let reason = match module.source.kind {
        RemoteKind::Git => match module.source.git_ref.as_deref() {
            None => "it follows the default branch".to_string(),
            Some(git_ref)
                if git_ref.len() == 40 && git_ref.bytes().all(|b| b.is_ascii_hexdigit()) =>
            {
                return None
            }
            Some(git_ref) => format!("the ref {git_ref} can move"),
        },
        RemoteKind::Archive => {
            return Some((
                "what its URL serves can change".to_string(),
                "a URL that only ever serves this archive".to_string(),
            ))
        }
        RemoteKind::Registry => match constraint {
            None => "no version is given".to_string(),
            Some(constraint) => range_unpinned(
                constraint,
                &stack_compose::version::track_of_constraint(constraint),
            )?,
        },
    };
    let specific = match module.source.kind {
        RemoteKind::Git => format!("source = \"{}\"", with_param(raw, "ref", &resolved)),
        _ => format!("version = \"{resolved}\""),
    };
    Some((reason, specific))
}

fn join_key(parent: &str, label: &str) -> String {
    if parent.is_empty() {
        label.to_string()
    } else {
        format!("{parent}.{label}")
    }
}

fn parent_of(file: &str) -> String {
    Path::new(file)
        .parent()
        .map(|parent| parent.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default()
}

fn join_dirs(a: &str, b: &str) -> String {
    match (a.is_empty(), b.is_empty()) {
        (true, _) => b.to_string(),
        (_, true) => a.to_string(),
        _ => format!("{a}/{b}"),
    }
}

/// `None` when `relative` climbs out of the package.
pub(crate) fn within(directory: &str, relative: &str) -> Option<String> {
    let mut parts: Vec<&str> = directory.split('/').filter(|p| !p.is_empty()).collect();
    for part in relative.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

pub(crate) fn calls_in(
    files: &[(String, String)],
    directory: &str,
    raw: &str,
) -> Result<Vec<ModuleCall>, ModuleError> {
    let files: Vec<SourceFile> = files
        .iter()
        .filter(|(path, _)| parent_of(path) == directory)
        .map(|(path, contents)| SourceFile::new(path.clone(), contents.clone()))
        .collect();
    if files.is_empty() {
        return Ok(Vec::new());
    }
    stack_compose::parse_stack(&files, &compose_config())
        .map(|parsed| parsed.module_calls)
        .map_err(|e| ModuleError::HclStackParseError(format!("{raw}: {e}")))
}

fn relative_to(from_dir: &str, target: &str) -> String {
    match Path::new(from_dir).components().count() {
        // A local source has to start with `./` or `../`.
        0 => format!("./{target}"),
        depth => format!("{}{target}", "../".repeat(depth)),
    }
}

/// Unpacks the bundled packages and points their calls at the copies; a module's own directory
/// is `build_dir` itself. Fails if a walked call is neither local nor kept for the runner.
pub fn apply(plan: &VendorPlan, build_dir: &Path) -> Result<(), ModuleError> {
    for package in plan.packages.values().filter(|package| package.bundled) {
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

    let kept: BTreeSet<&str> = plan
        .cache
        .iter()
        .map(|entry| entry.source.as_str())
        .collect();
    for package in plan
        .packages
        .values()
        .filter(|package| package.bundled && !package.catalog)
    {
        for directory in &package.walked {
            check_closed(&build_dir.join(&package.dir).join(directory), &kept)?;
        }
    }
    Ok(())
}

fn check_closed(dir: &Path, kept: &BTreeSet<&str>) -> Result<(), ModuleError> {
    let config = compose_config();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Ok(());
    };
    let mut files: Vec<_> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_file() && path.extension().is_some_and(|ext| ext == "tf"))
        .collect();
    files.sort();
    for path in files {
        let Ok(text) = std::fs::read_to_string(&path) else {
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
            let local = matches!(
                parse_module_source(called, &config),
                Ok(ModuleSource::Local(_))
            );
            if !local && !kept.contains(called.as_str()) {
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
    use std::sync::Arc;

    use super::*;
    use crate::interface::TestCloudProvider;

    /// A catalog without the packages these tests push.
    fn handler() -> GenericCloudHandler {
        let mut provider = TestCloudProvider::new();
        provider
            .expect_get_module_version()
            .returning(|_, _, _| Ok(None));
        GenericCloudHandler::with_provider(Arc::new(provider), None)
    }

    fn write(root: &Path, files: &[(&str, &str)]) {
        for (path, contents) in files {
            let file = root.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, contents).unwrap();
        }
    }

    #[test]
    fn a_query_parameter_is_set_once() {
        assert_eq!(
            with_param("git::https://x/net.git//vpc?ref=v1&depth=1", "ref", "abc"),
            "git::https://x/net.git//vpc?depth=1&ref=abc"
        );
        assert_eq!(
            with_param("git::https://x/net.git", "ref", "abc"),
            "git::https://x/net.git?ref=abc"
        );
    }

    #[test]
    fn ranges_are_not_pins() {
        assert_eq!(range_unpinned("5.0.0", "stable"), None);
        assert_eq!(range_unpinned("= 5.0.0", "stable"), None);
        assert_eq!(
            range_unpinned("~> 5.0", "stable").as_deref(),
            Some("the version \"~> 5.0\" is a range")
        );
        assert!(range_unpinned(">= 1.0, < 2.0", "stable").is_some());
    }

    #[test]
    fn paths_stay_inside_their_package() {
        assert_eq!(within("modules/a", "../b").as_deref(), Some("modules/b"));
        assert_eq!(within("", "./modules/a").as_deref(), Some("modules/a"));
        assert_eq!(
            within("modules/a", "../../shared").as_deref(),
            Some("shared")
        );
        assert_eq!(within("modules", "../../outside"), None);
        assert_eq!(join_key("", "site"), "site");
        assert_eq!(join_key("site.edge", "cdn"), "site.edge.cdn");
    }

    #[tokio::test]
    async fn only_what_the_module_reaches_is_followed() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            &[
                (
                    "main.tf",
                    "module \"net\" {\n  source = \"./modules/net\"\n}\n",
                ),
                ("modules/net/main.tf", "# nothing called\n"),
                // Never reached, and not bundleable: not followed, so no error.
                (
                    "examples/complete/main.tf",
                    "module \"x\" {\n  source = \"s3::https://bucket.example.com/x.zip\"\n}\n",
                ),
            ],
        );
        let plan = plan_directory(&handler(), dir.path(), "web").await.unwrap();
        assert!(plan.calls.is_empty());
        assert_eq!(
            plan.packages[""].walked,
            BTreeSet::from(["".to_string(), "modules/net".to_string()])
        );
    }

    #[tokio::test]
    async fn a_submodule_called_twice_is_walked_under_both_keys() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            &[
                (
                    "main.tf",
                    "module \"a\" {\n  source = \"./modules/net\"\n}\nmodule \"b\" {\n  source = \"./modules/net\"\n}\n",
                ),
                ("modules/net/main.tf", "module \"tags\" {\n  source = \"../tags\"\n}\n"),
                ("modules/tags/main.tf", "# tags\n"),
            ],
        );
        let plan = plan_directory(&handler(), dir.path(), "web").await.unwrap();
        assert_eq!(
            plan.packages[""].walked,
            BTreeSet::from([
                "".to_string(),
                "modules/net".to_string(),
                "modules/tags".to_string()
            ])
        );
    }

    #[tokio::test]
    async fn a_local_path_out_of_the_module_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            &[("main.tf", "module \"x\" {\n  source = \"../shared\"\n}\n")],
        );
        let error = plan_directory(&handler(), dir.path(), "web")
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("outside what is published"), "{error}");
    }

    /// A repository holding `files`, tagged `v1`; `None` without git.
    fn tagged_repository(files: &[(&str, &str)]) -> Option<tempfile::TempDir> {
        let repo = tempfile::tempdir().unwrap();
        tagged_repository_at(&repo, files)?;
        Some(repo)
    }

    fn tagged_repository_at(repo: &tempfile::TempDir, files: &[(&str, &str)]) -> Option<()> {
        std::process::Command::new("git")
            .arg("--version")
            .output()
            .ok()?;
        write(repo.path(), files);
        for args in [
            vec!["init", "--quiet"],
            vec!["add", "-A"],
            vec![
                "-c",
                "user.email=t@example.com",
                "-c",
                "user.name=t",
                "commit",
                "--quiet",
                "-m",
                "x",
            ],
            vec!["tag", "v1"],
        ] {
            assert!(std::process::Command::new("git")
                .args(&args)
                .current_dir(repo.path())
                .status()
                .unwrap()
                .success());
        }
        Some(())
    }

    #[tokio::test]
    async fn a_git_module_is_kept_or_bundled_with_what_it_reaches_in_its_repository() {
        let Some(repo) = tagged_repository(&[
            (
                "modules/vpc/main.tf",
                "module \"tags\" {\n  source = \"../../shared/tags\"\n}\n",
            ),
            ("shared/tags/main.tf", "# tags\n"),
            (
                "examples/main.tf",
                "module \"vpc\" {\n  source = \"terraform-aws-modules/vpc/aws\"\n}\n",
            ),
        ]) else {
            return;
        };
        let source = format!("git::file://{}//modules/vpc?ref=v1", repo.path().display());

        let module = tempfile::tempdir().unwrap();
        write(
            module.path(),
            &[(
                "main.tf",
                &format!("module \"vpc\" {{\n  source = \"{source}\"\n}}\n"),
            )],
        );
        // Kept as written, as a module does.
        let kept = plan_directory(&handler(), module.path(), "web")
            .await
            .unwrap();
        assert_eq!(kept.cache.len(), 1);
        let cached = &kept.cache[0];
        assert_eq!(cached.key, "vpc");
        assert_eq!(cached.source, source);
        assert_eq!(cached.dir, "modules/vpc");
        assert_eq!(
            cached.version, None,
            "only registry modules record a version"
        );
        assert_eq!(cached.package.kind, "zip");
        assert_eq!(cached.package.key, mirror_key(&cached.package.digest));
        let commit = kept.calls[0].version.clone();
        assert_eq!(kept.warnings.len(), 1, "{:?}", kept.warnings);
        let warning = &kept.warnings[0];
        assert!(
            warning.starts_with(&format!(
                "vpc calls \"{source}\": the ref v1 can move. This version freezes it as {commit}"
            )),
            "{warning}"
        );
        let specific = source.replace("ref=v1", &format!("ref={commit}"));
        assert!(
            warning.ends_with(&format!("source = \"{specific}\"")),
            "{warning}"
        );

        std::fs::write(
            module.path().join("main.tf"),
            format!("module \"vpc\" {{\n  source = \"{specific}\"\n}}\n"),
        )
        .unwrap();
        let pinned = plan_directory(&handler(), module.path(), "web")
            .await
            .unwrap();
        assert!(pinned.warnings.is_empty(), "{:?}", pinned.warnings);
        std::fs::write(
            module.path().join("main.tf"),
            format!("module \"vpc\" {{\n  source = \"{source}\"\n}}\n"),
        )
        .unwrap();

        let mirror = kept.mirror_copies();
        assert_eq!(mirror.len(), 1);
        let record = &mirror[0].record;
        assert_eq!(record.digest, cached.package.digest);
        assert_eq!(record.kind, "git");
        assert_eq!(record.source, source);
        assert_eq!(
            record.resolved.as_deref().map(str::len),
            Some(40),
            "the commit"
        );
        assert!(!record.mirrored_at.is_empty());
        assert_eq!(
            env_utils::sha256_digest(&mirror[0].objects[&record.digest]),
            record.digest
        );
        let before = std::fs::read_to_string(module.path().join("main.tf")).unwrap();
        apply(&kept, module.path()).unwrap();
        assert_eq!(
            std::fs::read_to_string(module.path().join("main.tf")).unwrap(),
            before
        );
        assert!(!module.path().join(".modules").exists());

        // Bundled, as a stack does with what its packages call.
        let root = VendoredPackage {
            dir: String::new(),
            zip: Vec::new(),
            catalog: false,
            bundled: true,
            cached: None,
            rewrites: Vec::new(),
            walked: BTreeSet::new(),
            files: directory_tf_files(module.path()).unwrap(),
            record: None,
        };
        let visit = Visit {
            key: String::new(),
            package: String::new(),
            dir: String::new(),
            raw: "web".to_string(),
            ancestors: Vec::new(),
        };
        let plan = walk(&handler(), Mode::Bundle, root, visit).await.unwrap();
        assert!(plan.cache.is_empty());
        assert_eq!(plan.calls.len(), 1);
        let entry = &plan.calls[0];
        assert_eq!(entry.path, "vpc");
        assert_eq!(
            entry.version.len(),
            40,
            "pinned by commit: {}",
            entry.version
        );

        let package = &plan.packages[&OciSource::package_dir(&entry.digest)];
        assert_eq!(
            package.walked,
            BTreeSet::from(["modules/vpc".to_string(), "shared/tags".to_string()])
        );

        vendor_plan_apply_and_check(&plan, module.path(), &entry.digest);
    }

    /// `m1` calls `m2` ... calls `m17`, each by its address in one repository.
    async fn chain_in_one_repository() -> Option<(tempfile::TempDir, String)> {
        let repo = tempfile::tempdir().unwrap();
        let address = format!("git::file://{}", repo.path().display());
        let files: Vec<(String, String)> = (1..=17)
            .map(|i| {
                let body = if i == 17 {
                    "# the end\n".to_string()
                } else {
                    format!(
                        "module \"next\" {{\n  source = \"{address}//m{}?ref=v1\"\n}}\n",
                        i + 1
                    )
                };
                (format!("m{i}/main.tf"), body)
            })
            .collect();
        let files: Vec<(&str, &str)> = files
            .iter()
            .map(|(path, body)| (path.as_str(), body.as_str()))
            .collect();
        tagged_repository_at(&repo, &files)?;
        Some((repo, address))
    }

    #[tokio::test]
    async fn modules_of_one_repository_call_each_other_up_to_the_depth_limit() {
        let Some((_repo, address)) = chain_in_one_repository().await else {
            return;
        };
        let module = tempfile::tempdir().unwrap();
        let calling = |first: usize| {
            write(
                module.path(),
                &[(
                    "main.tf",
                    &format!("module \"next\" {{\n  source = \"{address}//m{first}?ref=v1\"\n}}\n"),
                )],
            )
        };

        calling(2);
        let plan = plan_directory(&handler(), module.path(), "web")
            .await
            .unwrap();
        assert_eq!(plan.cache.len(), MAX_DEPTH);
        assert_eq!(
            plan.cache.last().unwrap().key,
            vec!["next"; MAX_DEPTH].join(".")
        );
        assert_eq!(plan.mirror_copies().len(), 1, "one tree, fetched once");

        calling(1);
        let error = plan_directory(&handler(), module.path(), "web")
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(&format!("nested more than {MAX_DEPTH} packages deep")),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_module_that_reaches_itself_is_refused() {
        let repo = tempfile::tempdir().unwrap();
        let address = format!("git::file://{}", repo.path().display());
        let call = |name: &str, dir: &str| {
            format!("module \"{name}\" {{\n  source = \"{address}//{dir}?ref=v1\"\n}}\n")
        };
        if tagged_repository_at(
            &repo,
            &[
                ("a/main.tf", &call("b", "b")),
                ("b/main.tf", &call("a", "a")),
            ],
        )
        .is_none()
        {
            return;
        }
        let module = tempfile::tempdir().unwrap();
        write(module.path(), &[("main.tf", &call("a", "a"))]);

        let error = plan_directory(&handler(), module.path(), "web")
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("Module cycle: a ("), "{error}");
        assert!(error.contains("-> a.b.a ("), "{error}");
    }

    fn vendor_plan_apply_and_check(plan: &VendorPlan, root: &Path, digest: &str) {
        apply(plan, root).unwrap();
        let main = std::fs::read_to_string(root.join("main.tf")).unwrap();
        assert!(
            main.contains(&format!(
                "\"./{}/modules/vpc\"",
                OciSource::package_dir(digest)
            )),
            "{main}"
        );
        assert!(root
            .join(OciSource::package_dir(digest))
            .join("shared/tags/main.tf")
            .exists());
    }

    #[test]
    fn a_directory_is_read_without_what_was_downloaded_or_bundled_into_it() {
        let dir = tempfile::tempdir().unwrap();
        for path in [
            "main.tf",
            "modules/edge/main.tf",
            ".terraform/modules/x/main.tf",
            ".modules/abc/main.tf",
            "README.md",
        ] {
            let file = dir.path().join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "# x\n").unwrap();
        }
        let files: Vec<String> = directory_tf_files(dir.path())
            .unwrap()
            .into_iter()
            .map(|(path, _)| path)
            .collect();
        assert_eq!(files, vec!["main.tf", "modules/edge/main.tf"]);
    }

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
        assert_eq!(relative_to("", ".modules/bbbb"), "./.modules/bbbb");
    }
}
