use crate::utils::{get_image_name, test_scaffold, REGISTRY_IMAGE};

/// Each kind of source, an OCI registry, a git repository, a module registry and an https
/// archive, holds a module calling a module from each kind. A module calling those four is
/// published with access to all of them, then deployed by the runner from the mirror alone, with
/// every source gone.
#[cfg(test)]
mod module_calls_tests {
    use super::*;
    use axum::{
        http::{header::HeaderName, HeaderMap, StatusCode},
        routing::get,
        Json, Router,
    };
    use env_common::{interface::GenericCloudHandler, logic::run_claim};
    use env_defs::{CloudProvider, DeploymentStatus, ExtraData};
    use serde_json::json;
    use std::path::{Path, PathBuf};
    use std::{env, fs};
    use terraform_runner::run_terraform_runner;
    use testcontainers::core::{IntoContainerPort, WaitFor};
    use testcontainers::{runners::AsyncRunner, GenericImage};

    const PROVIDERS: &str = "terraform {\n  required_providers {\n    aws = {\n      source  = \"hashicorp/aws\"\n      version = \"~> 5.0\"\n    }\n  }\n}\n";
    /// What every called module does: says where it is.
    const LEAF: &str = "variable \"name\" {\n  type = string\n}\noutput \"url\" {\n  value = \"https://${var.name}.example.com\"\n}\n";

    struct RestoreDir;

    impl RestoreDir {
        fn new(path: &Path) -> Self {
            env::set_current_dir(path).expect("Failed to set current directory");
            Self
        }
    }

    impl Drop for RestoreDir {
        fn drop(&mut self) {
            let _ = env::set_current_dir(env!("CARGO_MANIFEST_DIR"));
        }
    }

    fn write(root: &Path, files: &[(&str, &str)]) {
        for (path, contents) in files {
            let file = root.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, contents).unwrap();
        }
    }

    fn module_yaml(name: &str, display: &str) -> String {
        format!(
            "apiVersion: infraweave.io/v1\nkind: Module\nmetadata:\n  name: {name}\nspec:\n  \
             moduleName: {display}\n  reference: https://example.com/{name}\n  description: \
             Calls other modules.\n  providers:\n    - name: aws-5\n"
        )
    }

    fn zip_of(files: &[(&str, &str)]) -> Vec<u8> {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), files);
        env_utils::zip_directory_deterministic(dir.path()).unwrap()
    }

    fn git(dir: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .status()
            .expect("git is installed");
        assert!(status.success(), "git {args:?}");
    }

    /// A module registry answering for `acme/<name>/null` at each `(name, version, zip)`, and each
    /// `(name, zip)` as the archive `/files/<name>.zip`.
    fn serve_registry_and_archives(
        listener: tokio::net::TcpListener,
        modules: &[(&str, &str, Vec<u8>)],
        archives: &[(&str, Vec<u8>)],
    ) -> tokio::task::JoinHandle<()> {
        let host = listener.local_addr().unwrap();
        let mut app = Router::new().route(
            "/.well-known/terraform.json",
            get(|| async { Json(json!({ "modules.v1": "/registry/modules/v1/" })) }),
        );
        for (name, version, zip) in modules {
            let versions = json!({ "modules": [{ "versions": [{ "version": version }] }] });
            let download = format!("http://{host}/archives/{name}-{version}.zip");
            let zip = zip.clone();
            app = app
                .route(
                    &format!("/registry/modules/v1/acme/{name}/null/versions"),
                    get(move || {
                        let versions = versions.clone();
                        async move { Json(versions) }
                    }),
                )
                .route(
                    &format!("/registry/modules/v1/acme/{name}/null/{version}/download"),
                    get(move || {
                        let download = download.clone();
                        async move {
                            let mut headers = HeaderMap::new();
                            headers.insert(
                                HeaderName::from_static("x-terraform-get"),
                                download.parse().unwrap(),
                            );
                            (StatusCode::NO_CONTENT, headers)
                        }
                    }),
                )
                .route(
                    &format!("/archives/{name}-{version}.zip"),
                    get(move || {
                        let zip = zip.clone();
                        async move { zip }
                    }),
                );
        }
        for (name, zip) in archives {
            let zip = zip.clone();
            app = app.route(
                &format!("/files/{name}.zip"),
                get(move || {
                    let zip = zip.clone();
                    async move { zip }
                }),
            );
        }
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        })
    }

    /// A `module` block per `(name, source, name input)`.
    fn module_blocks(calls: &[(&str, String, String)]) -> String {
        calls
            .iter()
            .map(|(name, source, input)| {
                format!("module \"{name}\" {{\n  {source}\n  name = {input}\n}}\n")
            })
            .collect()
    }

    /// Sets variables until dropped, then puts back what was there.
    struct EnvGuard(Vec<(&'static str, Option<String>)>);

    impl EnvGuard {
        fn set(vars: &[(&'static str, String)]) -> Self {
            let saved = vars
                .iter()
                .map(|(name, _)| (*name, env::var(name).ok()))
                .collect();
            for (name, value) in vars {
                env::set_var(name, value);
            }
            Self(saved)
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (name, value) in &self.0 {
                match value {
                    Some(value) => env::set_var(name, value),
                    None => env::remove_var(name),
                }
            }
        }
    }

    /// Bytes that do not compress, so a zip holding them is as large as they are.
    fn incompressible(len: usize) -> Vec<u8> {
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state >> 24) as u8
            })
            .collect()
    }

    async fn publish(handler: &GenericCloudHandler, dir: &Path, version: &str) {
        crate::utils::build_and_publish_module(
            handler,
            dir.to_str().unwrap(),
            "dev",
            Some(version),
        )
        .await
        .unwrap_or_else(|e| panic!("publishing {}: {e:?}", dir.display()));
    }

    /// Whether `digest` was uploaded for a publish rather than sent in its request.
    async fn uploaded(handler: &GenericCloudHandler, digest: &str) -> bool {
        let key = format!("uploads/{}", digest.replacen(':', "/", 1));
        let url = handler
            .generate_presigned_url(&key, "modules")
            .await
            .unwrap();
        reqwest::get(&url)
            .await
            .is_ok_and(|response| response.status().is_success())
    }

    /// Deploys `claim` with the runner and returns the deployment's outputs.
    async fn deploy(handler: &GenericCloudHandler, claim: &str) -> String {
        let claim: serde_yaml::Value = serde_yaml::from_str(claim).unwrap();
        let environment = "default/playground".to_string();
        let (_job_id, deployment_id, payload_with_variables) = run_claim(
            handler,
            &claim,
            &environment,
            "apply",
            vec![],
            ExtraData::None,
            "",
        )
        .await
        .expect("the claim is accepted");

        env::set_var(
            "PAYLOAD",
            serde_json::to_string(&payload_with_variables.payload).unwrap(),
        );
        env::set_var("TF_BUCKET", "tf-state");
        env::set_var("REGION", "us-west-2");
        if handler.get_cloud_provider() == "azure" {
            env::set_var("CONTAINER_GROUP_NAME", "running-test-job-id");
            env::set_var("ACCOUNT_ID", "dummy-account-id");
            env::set_var("STORAGE_ACCOUNT", "devstoreaccount1");
            env::set_var("RESOURCE_GROUP_NAME", "dummy-resource-group");
        }
        let working = tempfile::tempdir().unwrap();
        let _guard = RestoreDir::new(working.path());
        run_terraform_runner(handler)
            .await
            .expect("the runner deploys from the mirror alone");

        let deployment = handler
            .get_deployment(&deployment_id, &environment, false)
            .await
            .unwrap()
            .expect("the deployment exists");
        assert_eq!(deployment.status, DeploymentStatus::Successful);
        deployment.output.to_string()
    }

    #[tokio::test]
    async fn nested_calls_deploy_from_the_mirror() {
        test_scaffold(|ctx| async move {
            let handler = ctx.api_handler.clone();
            let current_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
            env_common::publish_provider(
                &handler,
                current_dir.join("providers/aws-5/").to_str().unwrap(),
                None,
                None,
                Some("0.1.2"),
            )
            .await
            .unwrap();

            // The sources, each reachable only while publishing.
            let (image, tag) = get_image_name(REGISTRY_IMAGE, "2");
            let registry = GenericImage::new(&image, &tag)
                .with_exposed_port(5000.tcp())
                .with_wait_for(WaitFor::message_on_stderr("listening on"))
                .start()
                .await
                .expect("an OCI registry");
            let oci_host = format!(
                "localhost:{}",
                registry.get_host_port_ipv4(5000).await.unwrap()
            );
            env::set_var(
                "INFRAWEAVE_MODULE_OCI_REPOSITORY",
                format!("{oci_host}/modules"),
            );

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            // OpenTofu takes a registry host only with a dot in it.
            let http_host = listener.local_addr().unwrap().to_string();
            let repository = tempfile::tempdir().unwrap();
            let git_address = format!("git::file://{}", repository.path().display());

            // `inner` is published, and so pushed.
            let inner = tempfile::tempdir().unwrap();
            write(
                inner.path(),
                &[
                    ("module.yaml", &module_yaml("inner", "Inner")),
                    ("main.tf", &format!("{PROVIDERS}{LEAF}")),
                ],
            );
            publish(&handler, inner.path(), "0.1.0-dev").await;
            let inner_package = handler
                .get_module_version("inner", "dev", "0.1.0-dev")
                .await
                .unwrap()
                .expect("inner is published")
                .package
                .expect("inner was pushed");
            assert_eq!(
                inner_package.source,
                format!("oci://{oci_host}/modules/inner?tag=0.1.0-dev")
            );

            let kinds = ["oci", "git", "reg", "arc"];
            let middle = format!(
                "variable \"name\" {{\n  type = string\n}}\n{}output \"urls\" {{\n  value = [module.oci.url, module.git.url, module.reg.url, module.arc.url]\n}}\n",
                module_blocks(
                    &[
                        format!("source = \"{}\"", inner_package.source),
                        format!("source = \"{git_address}//modules/net?ref=v1\""),
                        format!("source  = \"{http_host}/acme/net/null\"\n  version = \"1.0.3\""),
                        format!("source = \"http://{http_host}/files/net.zip//site\""),
                    ]
                    .into_iter()
                    .zip(kinds)
                    .map(|(source, kind)| (kind, source, format!("\"${{var.name}}-{kind}\"")))
                    .collect::<Vec<_>>()
                )
            );

            write(
                repository.path(),
                &[("modules/net/main.tf", LEAF), ("modules/mid/main.tf", &middle)],
            );
            git(repository.path(), &["init", "-q"]);
            git(repository.path(), &["add", "."]);
            git(repository.path(), &["commit", "-q", "-m", "net and mid"]);
            git(repository.path(), &["tag", "v1"]);

            let http_server = serve_registry_and_archives(
                listener,
                &[
                    ("net", "1.0.3", zip_of(&[("main.tf", LEAF)])),
                    ("mid", "1.0.0", zip_of(&[("main.tf", &middle)])),
                ],
                &[
                    ("net", zip_of(&[("site/main.tf", LEAF)])),
                    ("mid", zip_of(&[("main.tf", &middle)])),
                ],
            );

            let outer = tempfile::tempdir().unwrap();
            write(
                outer.path(),
                &[
                    ("module.yaml", &module_yaml("outer", "Outer")),
                    ("main.tf", &format!("{PROVIDERS}{middle}")),
                ],
            );
            publish(&handler, outer.path(), "0.1.0-dev").await;

            let web = tempfile::tempdir().unwrap();
            write(
                web.path(),
                &[
                    ("module.yaml", &module_yaml("web", "Web")),
                    (
                        "main.tf",
                        &format!(
                            "{PROVIDERS}{}output \"urls\" {{\n  value = concat(module.oci.urls, module.git.urls, module.reg.urls, module.arc.urls)\n}}\n",
                            module_blocks(
                                &[
                                    format!("source = \"oci://{oci_host}/modules/outer?tag=0.1.0-dev\""),
                                    format!("source = \"{git_address}//modules/mid?ref=v1\""),
                                    format!("source  = \"{http_host}/acme/mid/null\"\n  version = \"1.0.0\""),
                                    format!("source = \"http://{http_host}/files/mid.zip\""),
                                ]
                                .into_iter()
                                .zip(kinds)
                                .map(|(source, kind)| (kind, source, format!("\"{kind}\"")))
                                .collect::<Vec<_>>()
                            )
                        ),
                    ),
                ],
            );
            publish(&handler, web.path(), "0.1.0-dev").await;

            let published = handler
                .get_module_version("web", "dev", "0.1.0-dev")
                .await
                .unwrap()
                .expect("web is published");
            let mut keys: Vec<(String, String)> = published
                .module_cache
                .iter()
                .map(|entry| (entry.key.clone(), entry.package.kind.clone()))
                .collect();
            keys.sort();
            let kind_of = |key: &str| {
                if key.ends_with("oci") { "oci" } else { "zip" }.to_string()
            };
            let mut expected: Vec<(String, String)> = kinds
                .iter()
                .flat_map(|outer| {
                    std::iter::once(outer.to_string())
                        .chain(kinds.iter().map(move |inner| format!("{outer}.{inner}")))
                })
                .map(|key| (key.clone(), kind_of(&key)))
                .collect();
            expected.sort();
            assert_eq!(
                keys, expected,
                "every call, nested ones included, is recorded"
            );
            for entry in &published.module_cache {
                assert!(entry.package.digest.starts_with("sha256:"), "{entry:?}");
            }

            // Every source goes away before the deployment.
            registry.rm().await.expect("the registry is removed");
            http_server.abort();
            drop(repository);
            env::remove_var("INFRAWEAVE_MODULE_OCI_REPOSITORY");

            let output = deploy(
                &handler,
                "apiVersion: infraweave.io/v1\nkind: Web\nmetadata:\n  name: web-calls\nspec:\n  \
                 region: us-west-2\n  moduleVersion: 0.1.0-dev\n  variables: {}\n",
            )
            .await;
            for outer in kinds {
                for inner in kinds {
                    let url = format!("https://{outer}-{inner}.example.com");
                    assert!(output.contains(&url), "{url} in {output}");
                }
            }
        })
        .await;
    }

    #[tokio::test]
    async fn published_through_the_api_deploys_from_the_mirror() {
        test_scaffold(|ctx| async move {
            let handler = ctx.api_handler.clone();
            let current_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
            env_common::publish_provider(
                &handler,
                current_dir.join("providers/aws-5/").to_str().unwrap(),
                None,
                None,
                Some("0.1.2"),
            )
            .await
            .unwrap();

            // `inner` is pushed to an OCI registry, which only this machine needs to reach.
            let (image, tag) = get_image_name(REGISTRY_IMAGE, "2");
            let registry = GenericImage::new(&image, &tag)
                .with_exposed_port(5000.tcp())
                .with_wait_for(WaitFor::message_on_stderr("listening on"))
                .start()
                .await
                .expect("an OCI registry");
            let oci_host = format!(
                "localhost:{}",
                registry.get_host_port_ipv4(5000).await.unwrap()
            );
            let inner = tempfile::tempdir().unwrap();
            write(
                inner.path(),
                &[
                    ("module.yaml", &module_yaml("inner", "Inner")),
                    ("main.tf", &format!("{PROVIDERS}{LEAF}")),
                ],
            );
            let pushed = EnvGuard::set(&[(
                "INFRAWEAVE_MODULE_OCI_REPOSITORY",
                format!("{oci_host}/modules"),
            )]);
            publish(&handler, inner.path(), "0.1.0-dev").await;
            drop(pushed);
            let inner_package = handler
                .get_module_version("inner", "dev", "0.1.0-dev")
                .await
                .unwrap()
                .expect("inner is published")
                .package
                .expect("inner was pushed");

            // Its copy in the mirror is more than the API takes in one request.
            let repository = tempfile::tempdir().unwrap();
            write(repository.path(), &[("modules/net/main.tf", LEAF)]);
            fs::write(repository.path().join("blob.bin"), incompressible(3 << 20)).unwrap();
            git(repository.path(), &["init", "-q"]);
            git(repository.path(), &["add", "."]);
            git(repository.path(), &["commit", "-q", "-m", "net"]);
            git(repository.path(), &["tag", "v1"]);

            let web = tempfile::tempdir().unwrap();
            write(
                web.path(),
                &[
                    ("module.yaml", &module_yaml("web", "Web")),
                    (
                        "main.tf",
                        &format!(
                            "{PROVIDERS}module \"git\" {{\n  source = \"git::file://{}//modules/net?ref=v1\"\n  name   = \"api\"\n}}\nmodule \"oci\" {{\n  source = \"{}\"\n  name   = \"oci\"\n}}\noutput \"url\" {{\n  value = module.git.url\n}}\noutput \"oci\" {{\n  value = module.oci.url\n}}\n",
                            repository.path().display(),
                            inner_package.source
                        ),
                    ),
                ],
            );

            let port = internal_api_local::local_setup::start_test_server();
            let config = tempfile::tempdir().unwrap();
            let api = EnvGuard::set(&[
                ("INFRAWEAVE_API_ENDPOINT", format!("http://127.0.0.1:{port}")),
                ("INFRAWEAVE_CONFIG_DIR", config.path().display().to_string()),
            ]);
            write(
                config.path(),
                &[(
                    "tokens.json",
                    &json!({
                        "access_token": http_client::LOCAL_TOKEN,
                        "id_token": http_client::LOCAL_TOKEN,
                        "api_endpoint": format!("http://127.0.0.1:{port}"),
                    })
                    .to_string(),
                )],
            );
            publish(&handler, web.path(), "0.1.0-dev").await;
            let site = tempfile::tempdir().unwrap();
            write(
                site.path(),
                &[
                    (
                        "stack.yaml",
                        "apiVersion: infraweave.io/v1\nkind: Stack\nmetadata:\n  name: site\nspec:\n  \
                         stackName: Site\n  description: Calls web.\n  reference: \
                         https://example.com/site\n",
                    ),
                    (
                        "main.tf",
                        &format!(
                            "module \"web\" {{\n  source  = \"infraweave::dev/web\"\n  version = \"0.1.0-dev\"\n}}\nmodule \"inner\" {{\n  source = \"{}\"\n  name   = \"site\"\n}}\noutput \"url\" {{\n  value = module.web.url\n}}\noutput \"inner\" {{\n  value = module.inner.url\n}}\n",
                            inner_package.source
                        ),
                    ),
                ],
            );
            let (stack, zip) =
                env_common::build_stack(&handler, site.path().to_str().unwrap(), false, None)
                    .await
                    .expect("the stack builds");
            env_common::publish_stack(&handler, Some("0.1.0-dev"), "dev", stack, zip)
                .await
                .expect("the stack is published through the API");
            drop(api);

            let published = handler
                .get_module_version("web", "dev", "0.1.0-dev")
                .await
                .unwrap()
                .expect("web is published");
            let cached = |key: &str| {
                published
                    .module_cache
                    .iter()
                    .find(|entry| entry.key == key)
                    .unwrap_or_else(|| panic!("{key} is cached"))
                    .package
                    .digest
                    .clone()
            };
            let (git_digest, oci_digest) = (cached("git"), cached("oci"));
            assert_eq!(oci_digest, inner_package.digest);
            // The API stored what was sent; it never reached the registry itself.
            let mut layers = Vec::new();
            for (digest, kind) in [(&git_digest, "git"), (&oci_digest, "oci")] {
                let mirrored = handler
                    .get_mirror_record(digest)
                    .await
                    .unwrap()
                    .unwrap_or_else(|| panic!("the {kind} package is in the mirror"));
                assert_eq!(mirrored.kind, kind);
                layers.push(mirrored.layer_digest);
            }
            let stack = handler
                .get_stack_version("site", "dev", "0.1.0-dev")
                .await
                .unwrap()
                .expect("site is published");
            let mut keys: Vec<&str> = stack
                .module_cache
                .iter()
                .map(|entry| entry.key.as_str())
                .collect();
            keys.sort();
            assert_eq!(keys, vec!["web.git", "web.oci"]);
            for digest in [
                published.digest.as_deref().unwrap(),
                &git_digest,
                &oci_digest,
                &layers[1],
                stack.digest.as_deref().unwrap(),
            ] {
                assert!(uploaded(&handler, digest).await, "{digest} was uploaded");
            }
            assert!(!uploaded(&handler, &env_utils::sha256_digest(b"never sent")).await);
            registry.rm().await.expect("the registry is removed");
            drop(repository);

            let output = deploy(
                &handler,
                "apiVersion: infraweave.io/v1\nkind: Web\nmetadata:\n  name: web-api\nspec:\n  \
                 region: us-west-2\n  moduleVersion: 0.1.0-dev\n  variables: {}\n",
            )
            .await;
            for url in ["https://api.example.com", "https://oci.example.com"] {
                assert!(output.contains(url), "{url} in {output}");
            }

            let output = deploy(
                &handler,
                "apiVersion: infraweave.io/v1\nkind: Site\nmetadata:\n  name: site-api\nspec:\n  \
                 region: us-west-2\n  stackVersion: 0.1.0-dev\n  variables: {}\n",
            )
            .await;
            for url in ["https://api.example.com", "https://site.example.com"] {
                assert!(output.contains(url), "{url} in {output}");
            }
        })
        .await;
    }
}
