# Modules that call other modules

A module can call other modules, the way any OpenTofu module can: modules in an
OCI registry, the way OpenTofu 1.10 and later address them, modules in the
InfraWeave catalog, modules in git repositories, https archives and module
registries, and its own submodules by relative path, nested as deep as they go.
Publishing fetches all of it with your credentials, checks it, and keeps a copy
in InfraWeave's storage. The module is published as you wrote it, sources and
all, and when it is deployed the runner hands OpenTofu those copies instead of
letting it download anything. Credentials for any of those sources are needed
only when publishing.

This is how new compositions are written: a module, with a `module.yaml`,
calling what it needs. Stacks stay for those written as YAML claims and for the
OpenTofu stacks converting them gives; see
[Stacks written as claims](agent-authoring.md#stacks-written-as-claims).

```hcl
module "site" {
  source = "oci://registry.acme.example/modules/static-site?tag=1.2.0"
  name   = var.name
}

module "bucket" {
  source  = "infraweave::stable/s3bucket"
  version = "~> 0.0.56"
  name    = var.name
}

module "vpc" {
  source = "git::https://github.com/acme/network.git//modules/vpc?ref=v3.1.0"
}

module "labels" {
  source  = "cloudposse/label/null"
  version = "~> 0.25"
}
```

## Git, archives and module registries

These are written as OpenTofu writes them, and fetched with your own
credentials when you publish:

| Source | Fetched with | Pinned by |
|---|---|---|
| `git::<url>`, `github.com/<org>/<repo>`, `git@<host>:<repo>`, with `//<dir>` and `?ref=` | `git`, so your SSH keys and credential helpers | the commit `ref` resolved to |
| an https `.zip` or `.tar.gz`, or any URL with `?archive=zip` | a plain download | its digest |
| `[<host>/]<namespace>/<name>/<system>` with a `version` constraint | the registry protocol, with `TF_TOKEN_<host>` or the token `tofu login` stored | the version chosen |

A bare `<namespace>/<name>/<system>` is the public OpenTofu registry. `s3::`,
`gcs::` and `hg::` sources cannot be resolved yet. Only what the called module
reaches is followed: its directory and the relative paths it calls, so a
repository's examples and tests are not.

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

A module's `module.yaml` names the providers that configure it, and the modules
it calls use the same ones. A stack converted to OpenTofu that calls an OCI
package directly names them in `stack.yaml`, since a plain OpenTofu module does
not say which published InfraWeave provider configures it:

```yaml
spec:
  stackName: WebHost
  providers:
    - name: aws-6
```

A package that includes its own `module.yaml` uses the providers listed there.
A package that needs providers when neither names any is refused, rather than
deployed with unconfigured providers.

### Provider versions

Publishing locks the providers with `tofu init`, and every deployment of the
version uses that lock. Without a lock file, each provider gets the newest
version its constraints allow on the day you publish. To publish the versions
you tested, check in the `.terraform.lock.hcl` that `tofu init` wrote beside
your `module.yaml` or `stack.yaml`. Publishing keeps every version it names
that the constraints allow, adds the providers it lacks, and drops the ones no
longer used. A locked version the published providers do not allow, such as
aws 5.x with `aws-6`, stops the publish.

Providers are installed from the OpenTofu registry, so publishing refuses one
locked from `registry.terraform.io`. Write its source without the host:
`hashicorp/random`, not `registry.terraform.io/hashicorp/random`.

## What publishing does

- Every call is followed the way `tofu init` would follow it: through your
  submodules, into every module called from elsewhere, and into what those
  call, at any depth. A tag is resolved to the manifest it points at now; a
  pinned digest must match exactly; a git ref is resolved to its commit; a
  registry constraint to a version. A package reached by several calls is
  fetched once, and packages that call each other are refused.
- Everything fetched is checked against its digest.
- The module is published as you wrote it. Its record lists every call by
  OpenTofu's key for it (`site`, `edge.cdn`, `site.inner`), with the source as
  written and the digest it resolved to.
- Each package is kept in every region's storage under `mirror/sha256/<hex>`,
  by its own sha256. An OCI package is kept exactly as the registry served it,
  with the signatures and attestations that refer to it, so it can be checked
  again, or pushed to a registry again, after the original is changed or
  deleted. A module from git, an archive or a registry is kept as the tree that
  was fetched. Either way a `MIRROR#<digest>` record says what it is, where it
  came from, what the address resolved to (a tag, a commit, a version), its
  size and when it was mirrored:

  ```sh
  infraweave mirror show sha256:4e1a…
  ```

  A region that already holds a package is not sent it again, and keeps the
  record of when it first got it. Publishing, and the API, refuse a recorded
  call whose package is not named by a sha256 or not stored under it.
- Only the machine that publishes reaches the sources, with its own access.
  Publishing through the API, it uploads everything it fetched straight to
  storage; the API checks each object against its digest and stores it without
  reaching a registry, git host or URL itself.
- A call that does not name exactly one thing gets a warning saying why, and
  what the version being published freezes it as: a version range such as
  `~> 5.0`, an OCI tag, a git branch or tag rather than a commit, an archive URL,
  or no version at all. See [Being specific](#being-specific).
- The one exception is the `infraweave::` shorthand, which OpenTofu cannot
  read: a catalog module called that way is unpacked inside the published
  module and the call pointed at it. Calling it by its registry address,
  `<host>/module/<name>/<system>`, keeps the call as written.
- A stack bundles instead: what it calls is unpacked inside it and the calls
  rewritten. A catalog module it uses keeps its own sources, and the stack
  carries that module's record of them.
- Your directory is only read, and the registries are only pulled from.

## What deploying does

Before `tofu init`, the runner takes every module the record lists from its own
region's storage, checks each against its digest, and puts it in
`.terraform/modules/` with the `modules.json` OpenTofu reads, listing every call
in the tree by its key. It then runs `tofu init -get=false`, so OpenTofu uses
those copies and downloads nothing. If the code no longer matches what was
recorded, `init` stops rather than fetching, and a copy that is not what was
published stops the deployment before `tofu` runs. OpenTofu does not check the
modules it finds there itself, so these checks are what makes the deployed
code the code that was published.

Only modules published this way use `-get=false`. A module or stack published
before calls were recorded deploys with a plain `tofu init`, as it always did.
So does a tree that mixes the two, such as a stack using an older module that
still calls a registry module itself: `tofu init` uses the checked copies for
everything recorded and downloads only what was not, and the runner logs which
calls those were.

`oci://` sources are OpenTofu's: a module that calls one needs the OpenTofu
runner, not the Terraform one.

## Being specific

A published version never changes: whatever its calls resolved to when it was
published is frozen in it, by digest, and deployed exactly so. A version that
is already published cannot be published again (`0.0.0` versions, kept for
testing in pipelines, are the exception).

To move a tested version to another track, promote it rather than publishing
again:

```sh
infraweave module promote s3bucket --from-track dev --from-version 0.4.7-dev --to-track stable   # becomes 0.4.7
infraweave stack promote webhost --from-track dev --from-version 0.4.7-dev --to-track stable
```

Nothing is built or resolved again: the promoted version has the same zip, the
same providers and the same modules its calls resolved to, so stable deploys
exactly what was tested on dev. The version it becomes must not be published
yet, and the track's latest only moves to it when it is the newest there.

What a call resolves to when you publish is up to how specific it is. A range,
a tag or a branch resolves to whatever is newest at that moment, so the next
version you publish from the same code may freeze something else. Publishing
warns about each such call, says what this version freezes it as, and how to
name exactly that:

```
Warning: vpc calls "terraform-aws-modules/vpc/aws": the version "~> 5.0" is a
range. This version freezes it as 5.8.1; be specific to choose for yourself:
version = "5.8.1"
```

| Source | Specific |
|---|---|
| OCI | `?digest=sha256:…`, or the tag of a version InfraWeave pushed |
| git | `?ref=<commit>` |
| registry or catalog | an exact `version` |
| archive | a URL that only ever serves one archive |

Tools such as Renovate keep specific versions up to date.

## Publishing to an OCI registry

So that a module calling catalog modules also works outside InfraWeave,
publishing can push every module to an OCI registry of your choice as an
OpenTofu module package. Name the repository it goes under:

```sh
INFRAWEAVE_MODULE_OCI_REPOSITORY=ghcr.io/acme/modules
```

Publishing `s3bucket` 1.2.0 then also pushes
`ghcr.io/acme/modules/s3bucket:1.2.0`: the module as written, without the root
InfraWeave deploys it with (a `+build` suffix becomes `_build` in the tag). The push runs where you
publish, with what `docker login` or `podman login` stored; the InfraWeave API
never needs the registry's credentials. A tag that already holds this module is
left as it is, and one holding anything else is refused, since a version is
never replaced.

The module's record keeps the address, and "Add module" in the builder and the
coding agent's tools call the module by it:

```hcl
module "bucket" {
  source = "oci://ghcr.io/acme/modules/s3bucket?tag=1.2.0"
  name   = var.name
}
```

That installs with plain `tofu init` (OpenTofu 1.10 or later) and the
registry's own login, without InfraWeave. An OCI source takes no `version`, so
a call names one version. Publishing never moves a tag it pushed, so such a tag
counts as specific: publishing checks that it still points at what was
published, and refuses the call if it was moved by hand. The API describes
these packages from the catalog, so the builder needs no
`INFRAWEAVE_OCI_REGISTRIES` entry for them.

Without `INFRAWEAVE_MODULE_OCI_REPOSITORY` nothing is pushed, and catalog
modules are called by their catalog address as before.

## In the module builder

"Add module" has an **OCI registry** tab that adds a call by its address. The
browser cannot reach a registry, so the InfraWeave API pulls the package and
describes it. It only pulls from registries an administrator has listed, comma
separated, in `INFRAWEAVE_OCI_REGISTRIES` on the API:

```sh
INFRAWEAVE_OCI_REGISTRIES=registry.acme.example,ghcr.io
```
