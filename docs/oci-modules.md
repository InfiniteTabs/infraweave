# Modules from OCI registries

A stack written in OpenTofu can call module packages from any OCI registry, the
way OpenTofu 1.10 and later can. Publishing pulls each package once, checks it,
and vendors it into the stack, so deployments never contact the registry.

## Calling a package

```hcl
module "site" {
  source = "oci://registry.acme.example/modules/static-site?tag=1.2.0"
  name   = var.name
}
```

The address is OpenTofu's: `oci://<registry>/<repository>`, an optional
`//<subdirectory>`, then `?tag=<tag>` or `?digest=sha256:<hex>`. With neither,
the tag `latest` is used. A `version` argument is not allowed: an OCI source is
pinned in its address.

The package must be an OpenTofu module package: an OCI image manifest with
`artifactType` set to `application/vnd.opentofu.modulepkg` and one `archive/zip`
layer holding the module. Push one with:

```sh
oras push --artifact-type application/vnd.opentofu.modulepkg \
  registry.acme.example/modules/static-site:1.2.0 module.zip:archive/zip
```

Publishing logs in with whatever `docker login` or `podman login` stored, and
pulls anonymously otherwise.

## Providers

A plain OpenTofu module does not say which published InfraWeave provider
configures it, so the stack does, in `stack.yaml`:

```yaml
spec:
  stackName: WebHost
  providers:
    - name: aws-6
```

A package that includes its own `module.yaml` uses the providers listed there.
A package that needs providers when neither names any is refused, rather than
deployed with unconfigured providers.

## What publishing does

- A tag is resolved to the manifest it points at now; a pinned digest must match
  exactly. The module zip is checked against the digest the manifest records.
- The package is unpacked under `.modules/<digest>` in the stack and the call is
  rewritten to it, so the published stack is plain OpenTofu with only local
  sources.
- Modules the package itself calls are followed: other OCI packages are pulled,
  checked and followed in turn; catalog modules are resolved and vendored; paths
  inside the package travel with it. git, https and public-registry calls are
  refused, since they would be downloaded at every deploy. A package reached
  twice is vendored once, and packages that call each other are refused.
- The stack record lists every module in the tree with where it sits
  (`site`, `site.cdn`) and its digest.
- Each package is also kept exactly as the registry served it, in every
  region's storage: its manifest, its blobs, and the signatures and
  attestations that refer to it, each under `mirror/sha256/<hex>` by its own
  digest, with a `MIRROR#<digest>` record listing them. The copy can be
  checked again, or pushed to a registry again, after the original is changed
  or deleted. A package a region already holds is not pulled again.
- Your stack directory is only read, and the registry is only pulled from.
  The rewritten sources are in the published copy, not in your files.

## In the module builder

"Add module" has an **OCI registry** tab that adds a call by its address. The
browser cannot reach a registry, so the InfraWeave API pulls the package and
describes it. It only pulls from registries an administrator has listed, comma
separated, in `INFRAWEAVE_OCI_REGISTRIES` on the API:

```sh
INFRAWEAVE_OCI_REGISTRIES=registry.acme.example,ghcr.io
```
