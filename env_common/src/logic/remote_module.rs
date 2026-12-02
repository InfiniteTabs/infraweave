//! Fetches modules from git, https archives and module registries with the publisher's own
//! credentials, so a module calling them is published with them inside; the runner never fetches
//! them. Addresses are go-getter's, as OpenTofu reads them.

use std::path::Path;

use log::info;
use reqwest::Url;
use stack_compose::version;

use crate::errors::ModuleError;

/// The registry a bare `<namespace>/<name>/<system>` address means.
const DEFAULT_REGISTRY: &str = "registry.opentofu.org";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteKind {
    Git,
    Archive,
    Registry,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteSource {
    pub kind: RemoteKind,
    /// The git URL, the archive URL, or `<namespace>/<name>/<system>`.
    pub location: String,
    pub host: String,
    /// The repository or module path on that host.
    pub repository: String,
    pub subdir: Option<String>,
    /// For git, `?ref=`.
    pub git_ref: Option<String>,
    /// For an archive, `zip` or `tar.gz`.
    pub archive: Option<String>,
}

impl RemoteSource {
    pub fn name(&self) -> String {
        let base = match self.kind {
            RemoteKind::Registry => self.repository.split('/').nth(1).unwrap_or_default(),
            _ => self
                .repository
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .trim_end_matches(".git")
                .trim_end_matches(".zip")
                .trim_end_matches(".tar.gz")
                .trim_end_matches(".tgz"),
        };
        match &self.subdir {
            Some(subdir) => format!("{base}/{subdir}"),
            None => base.to_string(),
        }
    }
}

/// Reads an address OpenTofu would fetch, or says why it cannot be bundled.
pub fn parse_remote(raw: &str) -> Result<RemoteSource, String> {
    let (getter, rest) = match raw.split_once("::") {
        Some((getter, rest)) if !getter.contains('/') => (Some(getter), rest),
        _ => (None, raw),
    };
    if let Some(getter) = getter {
        if getter != "git" {
            return Err(format!(
                "\"{raw}\": {getter}:: sources cannot be bundled yet; git, https archives, \
                 module registries and OCI registries can"
            ));
        }
    }

    let (address, query) = match rest.split_once('?') {
        Some((address, query)) => (address, Some(query)),
        None => (rest, None),
    };
    let param = |key: &str| {
        query.and_then(|query| {
            query
                .split('&')
                .filter_map(|pair| pair.split_once('='))
                .find(|(k, _)| *k == key)
                .map(|(_, v)| v.to_string())
        })
    };
    let scheme_end = address.find("://").map_or(0, |i| i + 3);
    let (address, subdir) = match address[scheme_end..].find("//") {
        Some(i) => (
            &address[..scheme_end + i],
            Some(address[scheme_end + i + 2..].trim_matches('/').to_string()),
        ),
        None => (address, None),
    };
    let subdir = subdir.filter(|subdir| !subdir.is_empty());

    let git = |url: String, host: &str, repository: &str| RemoteSource {
        kind: RemoteKind::Git,
        location: url,
        host: host.to_string(),
        repository: repository.trim_start_matches('/').to_string(),
        subdir: subdir.clone(),
        git_ref: param("ref"),
        archive: None,
    };

    if getter == Some("git") {
        if let Ok(url) = Url::parse(address) {
            return Ok(git(
                address.to_string(),
                url.host_str().unwrap_or("localhost"),
                url.path(),
            ));
        }
        if let Some((host, repository)) = scp_like(address) {
            return Ok(git(address.to_string(), host, repository));
        }
        return Err(format!("\"{raw}\" is not a git address OpenTofu can read"));
    }
    if let Some(repository) = address.strip_prefix("github.com/") {
        return Ok(git(
            format!("https://github.com/{repository}"),
            "github.com",
            repository,
        ));
    }
    if let Some((host, repository)) = scp_like(address) {
        return Ok(git(address.to_string(), host, repository));
    }
    if address.starts_with("https://") || address.starts_with("http://") {
        let url = Url::parse(address).map_err(|e| format!("\"{raw}\": {e}"))?;
        let path = url.path().to_ascii_lowercase();
        let archive = param("archive").or_else(|| {
            if path.ends_with(".zip") {
                Some("zip".to_string())
            } else if path.ends_with(".tar.gz") || path.ends_with(".tgz") {
                Some("tar.gz".to_string())
            } else {
                None
            }
        });
        let Some(archive) = archive else {
            return Err(format!(
                "\"{raw}\" is neither a .zip nor a .tar.gz, nor says ?archive=, so it cannot \
                 be bundled"
            ));
        };
        // `archive` is go-getter's, not the server's.
        let location = match query {
            Some(query) => {
                let kept: Vec<&str> = query
                    .split('&')
                    .filter(|pair| !pair.starts_with("archive="))
                    .collect();
                if kept.is_empty() {
                    address.to_string()
                } else {
                    format!("{address}?{}", kept.join("&"))
                }
            }
            None => address.to_string(),
        };
        return Ok(RemoteSource {
            kind: RemoteKind::Archive,
            location,
            host: url.host_str().unwrap_or_default().to_string(),
            repository: url.path().trim_start_matches('/').to_string(),
            subdir,
            git_ref: None,
            archive: Some(archive),
        });
    }

    let segments: Vec<&str> = address.split('/').collect();
    let (host, module) = match segments.as_slice() {
        [namespace, name, system] => (DEFAULT_REGISTRY, [*namespace, *name, *system]),
        [host, namespace, name, system] if host.contains('.') || host.contains(':') => {
            (*host, [*namespace, *name, *system])
        }
        _ => {
            return Err(format!(
                "\"{raw}\" is not an address OpenTofu can fetch from (git, an https archive or a \
                 module registry)"
            ))
        }
    };
    Ok(RemoteSource {
        kind: RemoteKind::Registry,
        location: module.join("/"),
        host: host.to_string(),
        repository: module.join("/"),
        subdir,
        git_ref: None,
        archive: None,
    })
}

/// `git@github.com:acme/net.git` as `(github.com, acme/net.git)`.
fn scp_like(address: &str) -> Option<(&str, &str)> {
    if address.contains("://") {
        return None;
    }
    let (user_host, path) = address.split_once(':')?;
    let (_, host) = user_host.split_once('@')?;
    Some((host, path))
}

#[derive(Debug, Clone)]
pub struct RemoteModule {
    pub source: RemoteSource,
    /// Zipped the same way every time, so the digest identifies the tree.
    pub zip: Vec<u8>,
    pub digest: String,
    pub subdir: Option<String>,
    /// A git commit or a registry version; an archive has only its digest.
    pub resolved: Option<String>,
}

/// `constraint` applies to a registry module only.
pub async fn fetch_remote(
    raw: &str,
    constraint: Option<&str>,
) -> Result<RemoteModule, ModuleError> {
    let failed = |e: &dyn std::fmt::Display| ModuleError::ValidationError(format!("{raw}: {e}"));
    let source = parse_remote(raw).map_err(ModuleError::ValidationError)?;

    let (tree, subdir, resolved) = match source.kind {
        RemoteKind::Git => {
            let (tree, commit) = fetch_git(&source.location, source.git_ref.as_deref())
                .await
                .map_err(|e| failed(&e))?;
            (tree, source.subdir.clone(), Some(commit))
        }
        RemoteKind::Archive => {
            let tree = fetch_archive(&source.location, source.archive.as_deref(), None)
                .await
                .map_err(|e| failed(&e))?;
            (tree, source.subdir.clone(), None)
        }
        RemoteKind::Registry => {
            let (location, version) = resolve_registry(&source, constraint)
                .await
                .map_err(|e| failed(&e))?;
            let package = parse_remote(&location).map_err(|e| failed(&e))?;
            let tree = match package.kind {
                RemoteKind::Git => {
                    fetch_git(&package.location, package.git_ref.as_deref())
                        .await
                        .map_err(|e| failed(&e))?
                        .0
                }
                RemoteKind::Archive => fetch_archive(
                    &package.location,
                    package.archive.as_deref(),
                    registry_token(&package.host).filter(|_| package.host == source.host),
                )
                .await
                .map_err(|e| failed(&e))?,
                RemoteKind::Registry => {
                    return Err(failed(&format!(
                        "the registry sent it to another registry, {location}"
                    )))
                }
            };
            // The package's own subdirectory, then the one the address names in it.
            let subdir = [package.subdir.clone(), source.subdir.clone()]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join("/");
            (tree, (!subdir.is_empty()).then_some(subdir), Some(version))
        }
    };

    let zip = env_utils::zip_directory_deterministic(tree.path()).map_err(|e| failed(&e))?;
    let digest = env_utils::sha256_digest(&zip);
    if let Some(subdir) = &subdir {
        if !tree.path().join(subdir).is_dir() {
            return Err(failed(&format!("it has no directory {subdir}")));
        }
    }
    info!(
        "Fetched {raw} ({}{digest})",
        resolved
            .as_deref()
            .map(|r| format!("{r}, "))
            .unwrap_or_default()
    );
    Ok(RemoteModule {
        source,
        zip,
        digest,
        subdir,
        resolved,
    })
}

async fn git(args: &[&str], dir: &Path) -> Result<String, String> {
    let output = tokio::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        // Credentials come from SSH agents and credential helpers; a prompt
        // would hang publishing.
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .await
        .map_err(|e| format!("could not run git: {e}"))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

/// Checks out `git_ref`, else the default branch, without history; returns the tree and commit.
async fn fetch_git(
    url: &str,
    git_ref: Option<&str>,
) -> Result<(tempfile::TempDir, String), String> {
    let tree = tempfile::tempdir().map_err(|e| e.to_string())?;
    let dir = tree.path();
    git(&["init", "--quiet"], dir).await?;
    git(&["remote", "add", "origin", url], dir).await?;

    let wanted = git_ref.unwrap_or("HEAD");
    if git(&["fetch", "--quiet", "--depth", "1", "origin", wanted], dir)
        .await
        .is_err()
    {
        // Not every server hands out a commit by its hash; all of it, then.
        git(&["fetch", "--quiet", "--tags", "origin"], dir).await?;
        git(&["checkout", "--quiet", wanted], dir).await?;
    } else {
        git(&["checkout", "--quiet", "FETCH_HEAD"], dir).await?;
    }
    let head = git(&["rev-parse", "HEAD"], dir).await?;
    std::fs::remove_dir_all(dir.join(".git")).map_err(|e| e.to_string())?;
    Ok((tree, head))
}

async fn fetch_archive(
    url: &str,
    archive: Option<&str>,
    token: Option<String>,
) -> Result<tempfile::TempDir, String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(300))
        .build()
        .map_err(|e| e.to_string())?;
    let mut request = client.get(url);
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    let response = request
        .send()
        .await
        .and_then(|response| response.error_for_status())
        .map_err(|e| e.to_string())?;
    let bytes = response.bytes().await.map_err(|e| e.to_string())?;

    let tree = tempfile::tempdir().map_err(|e| e.to_string())?;
    match archive {
        Some("zip") => env_utils::unzip_vec_to(&bytes, tree.path()).map_err(|e| e.to_string())?,
        Some("tar.gz") | Some("tgz") => {
            env_utils::unpack_targz_to(&bytes, tree.path()).map_err(|e| e.to_string())?
        }
        other => return Err(format!("cannot unpack a {} archive", other.unwrap_or("?"))),
    }
    Ok(tree)
}

/// The token OpenTofu would send to `host`: `TF_TOKEN_<host>`, or the
/// credentials file `tofu login` writes.
fn registry_token(host: &str) -> Option<String> {
    let variable = format!(
        "TF_TOKEN_{}",
        host.replace('-', "__").replace(['.', ':'], "_")
    );
    if let Ok(token) = std::env::var(variable) {
        return Some(token);
    }
    let file = Path::new(&std::env::var_os("HOME")?).join(".terraform.d/credentials.tfrc.json");
    let credentials: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(file).ok()?).ok()?;
    credentials["credentials"][host]["token"]
        .as_str()
        .map(str::to_string)
}

fn is_local(host: &str) -> bool {
    let name = host.split(':').next().unwrap_or(host);
    name == "localhost" || name == "127.0.0.1"
}

/// Returns the package's download location and the newest version `constraint` admits.
async fn resolve_registry(
    source: &RemoteSource,
    constraint: Option<&str>,
) -> Result<(String, String), String> {
    let scheme = if is_local(&source.host) {
        "http"
    } else {
        "https"
    };
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(60))
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()
        .map_err(|e| e.to_string())?;
    let token = registry_token(&source.host);
    let get = |url: Url| {
        let mut request = client.get(url);
        if let Some(token) = &token {
            request = request.bearer_auth(token);
        }
        request
    };

    let root = Url::parse(&format!("{scheme}://{}/", source.host)).map_err(|e| e.to_string())?;
    let discovery: serde_json::Value = get(root.join(".well-known/terraform.json").unwrap())
        .send()
        .await
        .and_then(|response| response.error_for_status())
        .map_err(|e| format!("service discovery on {}: {e}", source.host))?
        .json()
        .await
        .map_err(|e| e.to_string())?;
    let modules = discovery["modules.v1"]
        .as_str()
        .ok_or_else(|| format!("{} is not a module registry", source.host))?;
    let mut base = root.join(modules).map_err(|e| e.to_string())?;
    if !base.path().ends_with('/') {
        base.set_path(&format!("{}/", base.path()));
    }

    let versions: serde_json::Value = get(base
        .join(&format!("{}/versions", source.location))
        .map_err(|e| e.to_string())?)
    .send()
    .await
    .and_then(|response| response.error_for_status())
    .map_err(|e| e.to_string())?
    .json()
    .await
    .map_err(|e| e.to_string())?;
    let available: Vec<String> = versions["modules"][0]["versions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|version| version["version"].as_str().map(str::to_string))
        .collect();
    let chosen =
        version::select(constraint.unwrap_or(">= 0.0.0"), &available).map_err(|e| e.to_string())?;

    let download = base
        .join(&format!("{}/{chosen}/download", source.location))
        .map_err(|e| e.to_string())?;
    let response = get(download.clone())
        .send()
        .await
        .and_then(|response| response.error_for_status())
        .map_err(|e| e.to_string())?;
    let location = match response.headers().get("x-terraform-get") {
        Some(location) => location.to_str().map_err(|e| e.to_string())?.to_string(),
        None => {
            let body: serde_json::Value = response.json().await.map_err(|e| e.to_string())?;
            body["location"]
                .as_str()
                .ok_or("the registry gave no download location")?
                .to_string()
        }
    };
    // A relative location is relative to the download URL.
    let location =
        if location.starts_with("./") || location.starts_with("../") || location.starts_with('/') {
            download
                .join(&location)
                .map_err(|e| e.to_string())?
                .to_string()
        } else {
            location
        };
    Ok((location, chosen))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(raw: &str) -> RemoteSource {
        parse_remote(raw).unwrap()
    }

    #[test]
    fn git_addresses_are_read_as_opentofu_reads_them() {
        let source = parsed("git::https://example.com/acme/net.git//modules/vpc?ref=v1.2.0");
        assert_eq!(source.kind, RemoteKind::Git);
        assert_eq!(source.location, "https://example.com/acme/net.git");
        assert_eq!(source.subdir.as_deref(), Some("modules/vpc"));
        assert_eq!(source.git_ref.as_deref(), Some("v1.2.0"));
        assert_eq!(source.host, "example.com");
        assert_eq!(source.name(), "net/modules/vpc");

        let github = parsed("github.com/acme/net//vpc?ref=main");
        assert_eq!(github.location, "https://github.com/acme/net");
        assert_eq!(github.subdir.as_deref(), Some("vpc"));

        let ssh = parsed("git@github.com:acme/net.git?ref=v1");
        assert_eq!(ssh.kind, RemoteKind::Git);
        assert_eq!(ssh.location, "git@github.com:acme/net.git");
        assert_eq!(ssh.host, "github.com");

        let forced_ssh = parsed("git::ssh://git@example.com/acme/net.git");
        assert_eq!(forced_ssh.location, "ssh://git@example.com/acme/net.git");
    }

    #[test]
    fn archives_need_to_say_what_they_are() {
        let zip = parsed("https://example.com/modules/net-1.0.zip//vpc");
        assert_eq!(zip.kind, RemoteKind::Archive);
        assert_eq!(zip.archive.as_deref(), Some("zip"));
        assert_eq!(zip.subdir.as_deref(), Some("vpc"));

        let forced = parsed("https://example.com/download?id=7&archive=tar.gz");
        assert_eq!(forced.archive.as_deref(), Some("tar.gz"));
        assert_eq!(forced.location, "https://example.com/download?id=7");

        assert!(parse_remote("https://example.com/modules/net").is_err());
    }

    #[test]
    fn registry_addresses_default_to_the_opentofu_registry() {
        let public = parsed("terraform-aws-modules/vpc/aws");
        assert_eq!(public.kind, RemoteKind::Registry);
        assert_eq!(public.host, DEFAULT_REGISTRY);
        assert_eq!(public.location, "terraform-aws-modules/vpc/aws");
        assert_eq!(public.name(), "vpc");

        let private = parsed("registry.acme.example/net/vpc/aws//modules/x");
        assert_eq!(private.host, "registry.acme.example");
        assert_eq!(private.subdir.as_deref(), Some("modules/x"));
    }

    #[test]
    fn what_cannot_be_bundled_says_so() {
        assert!(parse_remote("s3::https://bucket.s3.amazonaws.com/net.zip")
            .unwrap_err()
            .contains("s3::"));
        assert!(parse_remote("not/an/address/at/all").is_err());
    }

    fn git_available() -> bool {
        std::process::Command::new("git")
            .arg("--version")
            .output()
            .is_ok()
    }

    /// `modules/net` tagged `v1`, with a later commit on top; returns the repo and v1's commit.
    fn repository() -> (tempfile::TempDir, String) {
        let repo = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(repo.path())
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.com")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.com")
                .output()
                .unwrap();
            assert!(status.status.success(), "{status:?}");
            String::from_utf8_lossy(&status.stdout).trim().to_string()
        };
        run(&["init", "--quiet", "--initial-branch=main"]);
        std::fs::create_dir_all(repo.path().join("modules/net")).unwrap();
        std::fs::write(repo.path().join("modules/net/main.tf"), "# v1\n").unwrap();
        run(&["add", "-A"]);
        run(&["commit", "--quiet", "-m", "v1"]);
        run(&["tag", "v1"]);
        let v1 = run(&["rev-parse", "HEAD"]);
        std::fs::write(repo.path().join("modules/net/main.tf"), "# v2\n").unwrap();
        run(&["commit", "--quiet", "-am", "v2"]);
        (repo, v1)
    }

    #[tokio::test]
    async fn a_git_module_is_fetched_at_its_ref_and_records_the_commit() {
        if !git_available() {
            return;
        }
        let (repo, v1) = repository();
        let raw = format!("git::file://{}//modules/net?ref=v1", repo.path().display());

        let fetched = fetch_remote(&raw, None).await.unwrap();
        assert_eq!(fetched.resolved.as_deref(), Some(v1.as_str()));
        assert_eq!(fetched.subdir.as_deref(), Some("modules/net"));
        let files = env_utils::read_tf_files_from_zip(&fetched.zip).unwrap();
        assert_eq!(
            files,
            vec![("modules/net/main.tf".to_string(), "# v1\n".to_string())]
        );

        // Without a ref it is whatever the default branch is now.
        let unpinned = format!("git::file://{}//modules/net", repo.path().display());
        let latest = fetch_remote(&unpinned, None).await.unwrap();
        assert_ne!(latest.digest, fetched.digest);
        assert_ne!(latest.resolved, fetched.resolved);
    }

    use crate::logic::test_http::serve;

    fn zip_of(files: &[(&str, &str)]) -> Vec<u8> {
        use std::io::Write;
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

    #[tokio::test]
    async fn an_archive_is_unpacked_and_its_subdirectory_found() {
        let archive = zip_of(&[("vpc/main.tf", "# vpc\n"), ("README.md", "x")]);
        let server =
            serve(move |path| (path == "/net-1.0.zip").then(|| (200, vec![], archive.clone())))
                .await;

        let raw = format!("http://{}/net-1.0.zip//vpc", server.address);
        let fetched = fetch_remote(&raw, None).await.unwrap();
        assert_eq!(fetched.source.kind, RemoteKind::Archive);
        assert_eq!(fetched.subdir.as_deref(), Some("vpc"));
        assert_eq!(fetched.resolved, None);
        assert_eq!(
            env_utils::read_tf_files_from_zip(&fetched.zip).unwrap(),
            vec![("vpc/main.tf".to_string(), "# vpc\n".to_string())]
        );

        let missing = format!("http://{}/net-1.0.zip//nothing", server.address);
        assert!(fetch_remote(&missing, None).await.is_err());
    }

    #[tokio::test]
    async fn a_registry_module_resolves_its_constraint_and_downloads_with_a_token() {
        let archive = zip_of(&[("main.tf", "# net 1.1.0\n")]);
        let server = serve(move |path| match path {
            "/.well-known/terraform.json" => Some((
                200,
                vec![],
                br#"{"modules.v1": "/v1/modules/"}"#.to_vec(),
            )),
            "/v1/modules/acme/net/aws/versions" => Some((
                200,
                vec![],
                br#"{"modules": [{"versions": [{"version": "1.0.0"}, {"version": "1.1.0"}, {"version": "2.0.0-beta"}]}]}"#.to_vec(),
            )),
            "/v1/modules/acme/net/aws/1.1.0/download" => Some((
                204,
                vec![("x-terraform-get".to_string(), "/archives/net-1.1.0.zip".to_string())],
                vec![],
            )),
            "/archives/net-1.1.0.zip" => Some((200, vec![], archive.clone())),
            _ => None,
        })
        .await;

        let host = server.address.clone();
        let variable = format!(
            "TF_TOKEN_{}",
            host.replace('-', "__").replace(['.', ':'], "_")
        );
        // A name no other test uses, so setting it cannot leak into them.
        std::env::set_var(&variable, "publisher-token");

        let raw = format!("{host}/acme/net/aws");
        let fetched = fetch_remote(&raw, Some("~> 1.0")).await.unwrap();
        assert_eq!(fetched.resolved.as_deref(), Some("1.1.0"));
        assert_eq!(
            env_utils::read_tf_files_from_zip(&fetched.zip).unwrap(),
            vec![("main.tf".to_string(), "# net 1.1.0\n".to_string())]
        );

        let requests = server.requests.lock().unwrap().clone();
        assert!(
            requests
                .iter()
                .any(|r| r
                    == "/v1/modules/acme/net/aws/versions authorization: Bearer publisher-token"),
            "{requests:?}"
        );
    }
}
