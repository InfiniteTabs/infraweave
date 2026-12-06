---
toc_depth: 2
---

# Building modules with a coding agent

`infraweave mcp --dir .` gives Claude Code, Codex or any other MCP client the
same tools the builder uses: they read the catalog, add published
modules, wire values between them, and write the `.tf` files in the directory
you point them at.

```sh
claude mcp add infraweave -- infraweave mcp --dir .
codex  mcp add infraweave -- infraweave mcp --dir .
```

Add `--scope user` (Claude Code) to have the server available in every project
rather than only the one you are in.

## The problem worth designing around

An agent has its own file tools. Asked to "add an S3 bucket to `main.tf`", it
will reach for the one it always uses and edit the text directly — and that
quietly loses everything the module tools do for you: the version resolved
against the catalog, the source written in registry form, the required inputs
exposed as variables, the diagnostics, and the review that tells it what the
module still needs.

Nothing warns you when this happens. The file changes and the answer reads the
same. So the goal is not to remember to prompt well — it is to make the module
tools the only sensible path.

## How to ask

Describe the **outcome**, not the edit:

| Ask for this                                             | Not this                                |
| -------------------------------------------------------- | --------------------------------------- |
| "Build me a static web host with a DNS record"           | "Add an s3bucket module to main.tf"     |
| "Expose the bucket's website endpoint as an output"       | "Edit outputs.tf and add an output"     |
| "Let the deployer choose the bucket name"                 | "Add a variable called bucket_name"     |
| "Make this module take one name instead of four"          | "Rewrite the variables to use a prefix" |

The first column names something the module tools do in one call; the second
describes a text edit, which is an invitation to make one.

Two phrases worth keeping:

* **"using the infraweave tools"** — settles the question for a whole session if
  the agent has started hand-editing.
* **"what is this module still missing?"** — every tool result ends with the
  review (what is unwired, how many names it asks for, what is worth handing
  back). This asks the agent to act on it rather than report it.

And one to avoid: *"write the terraform for…"*. It asks for text, and text is
what you will get.

## How to stop the mixing

Prompting is the weakest of the three levers. Put the other two in the module's
own repository, once.

### Say it in `CLAUDE.md`

```markdown
# Working in this repository

The `.tf` files here are InfraWeave modules. Edit them through the `infraweave`
MCP tools — `add_module_for`, `set_module_input`, `expose_module_input`,
`consolidate_inputs`, `declare_output` — and not with the file-editing tools.

Those tools go through the same engine as the visual builder: they resolve
versions against the catalog, address module sources through the registry, and
report what the module still needs after every change. A hand-written edit
skips all of it, and nothing here will tell you it did.

Read the module with `read_module_draft` rather than by opening the files, so
what you are looking at and what you are editing are the same thing.
```

### Make it the only path, with `.claude/settings.json`

```json
{
  "permissions": {
    "deny": ["Edit(**/*.tf)"]
  }
}
```

Now the file tools decline on `.tf` and the module tools do not, which turns a
matter of discipline into a matter of fact. The agent can still read the files,
and `write_module_file` remains available for the expressions the structured
tools cannot express — validated on the way in like every other edit.

Two details worth knowing, because both are easy to get wrong:

* **`Edit(...)` is the rule that works.** It covers every file-editing tool,
  including a shell redirect — an agent told to write the file with a bash
  heredoc is refused as well. A `Write(...)` rule looks like it should help and
  is ignored by the file permission checks entirely.
* **The module tools are approved once, not in this file.** In an interactive
  session the first `add_module_for` raises a permission prompt where you can
  choose to always allow it. Headless runs need them named on the command line
  instead: `claude -p '…' --allowedTools mcp__infraweave__add_module_for,…`.

Keep both files in the repository. They are as much a part of how the module is
maintained as the module is.

### Keep the server where the modules are

If you would rather the tools not exist elsewhere at all, register the server
per project instead of with `--scope user`, or check a `.mcp.json` into the
module repository:

```json
{
  "mcpServers": {
    "infraweave": {
      "command": "infraweave",
      "args": ["mcp", "--dir", "."]
    }
  }
}
```

Then anyone who clones the repository gets the tools, and only there.

## Watching it work

Open the same folder in the VS Code panel — right-click the folder and choose
**InfraWeave: Open Builder** — and leave it beside the agent. The files
are the only shared state, so every change the agent makes appears on the canvas
as it lands, and anything you change by hand is what the agent reads next.

The panel deliberately has no editor of its own: double-click a block and the
real file opens in a real tab, at that block. So the diagram, your tabs and the
agent are three views of one set of files rather than three copies of them.

## Making it publishable

A directory becomes something InfraWeave can publish when it has a manifest. What
the agent builds is a **module**, with a `module.yaml` (`kind: Module`), whatever
it calls: published modules, `oci://` packages, git, archives or registry
modules. Publishing resolves every call with your credentials, records what each
resolved to and keeps a copy, so deploying it needs no access to any of those
sources; see [Modules that call other modules](oci-modules.md).

Ask for it in the same breath as the rest — *"and make it publishable"* — and the
agent calls `write_module_manifest`, which names it after the folder, lists the
providers of the published modules it calls, and checks it with **the same rules
publishing uses**: they are one implementation, so the editor, the agent and
publishing cannot disagree.

Then publish it:

```sh
infraweave module publish dev . --version 0.1.0-dev
```

To have modules work outside InfraWeave too, publishing can push each one to an
OCI registry, and the agent then calls published modules by that address; see
[Publishing to an OCI registry](oci-modules.md#publishing-to-an-oci-registry).

`stack.yaml` (`kind: Stack`) is for stacks: those written as claims, below, and
the OpenTofu stacks converting them gives. A directory that has one keeps it —
`write_module_manifest` fills it in rather than making it a module — and is
published with `infraweave stack publish`. Having both files is an error: stack
publishing reads every other YAML file in the directory as a deployment claim.

## Stacks written as claims

A stack can also be written as YAML: one deployment claim per module beside
`stack.yaml`, wired together with placeholders such as
`{{ S3Bucket::bucket::bucketArn }}`. Both ways are supported and nothing has to
move. The builder opens a directory the way it is written — any claim file makes
it a claims stack, which is how publishing decides — and the toolbar says which.

Something new is asked what it will be: **a module, in OpenTofu**, recommended
and what closing the question means, or **a stack, in YAML claims**. A stack
started as claims begins with only `stack.yaml`, and the first module added
becomes its first claim. A new stack is not written in OpenTofu: an OpenTofu
stack is what converting a claims stack gives.

The canvas works the same on both. A change to a claims stack is made to the
claims read as OpenTofu and written back as claims, touching only the files whose
meaning changed: a claim you did not edit keeps its formatting and its comments.
What claims cannot say — resources and data sources, outputs of your own, `count`
and `for_each`, values other than plain data and the two kinds of placeholder —
is refused with the reason, and with the offer to convert.

Examples in `stack.yaml` are written the way a deployment claim is — camelCase,
with a module's inputs under its name — whichever way the stack is written, so an
example copied from the catalog deploys as it is.

`locals`, `stackVariableDefinitions` and `dependencies` in `stack.yaml` are for
stacks written as claims. In a stack converted to OpenTofu they are an error —
publishing would otherwise ignore them without a word — and the message gives the
OpenTofu to write instead: a `locals` block, `variable "stack__<name>"`, or
`depends_on` on the module.

### Converting, when a stack outgrows claims

**Convert to OpenTofu** writes each claim as a module block holding the values it
sets today, moves stack variables, locals and dependencies into the OpenTofu, and
adds one line to `stack.yaml`:

```yaml
spec:
  interface: modules
```

That line keeps the stack's interface exactly as its claims gave it, generated
when publishing by the same rules the claims have always had:

- every module input can still be set per deployment, the way a claim sets it
  (`bucket: { bucketName: … }`), with the value the stack writes as its default;
- a value that reads another module or a stack variable stays wired in, and is
  not exposed;
- every module output is still returned as `<claim>__<output>`.

So existing deployment claims and examples keep working unchanged. Publish the
converted stack as a new version and deployments move to it when they bump
`stackVersion`; the previous, claims-published version stays deployable. In the
builder, a value a deployment can override says so on its field.

Converting gives the same stack, not a module: the same name, the same module
labels, so the same resource addresses, and the same interface. A module could
not be that: it cannot share the stack's name, it wraps everything one level
deeper, and it takes flat inputs.

Publishing a stack compares it with the newest version on its track, in what its
deployments see: inputs, outputs, the modules it calls under each label, the
providers it locks, cpu and memory. It says either

```text
site 1.2.4 is identical to 1.2.3, the newest on stable: the same inputs, outputs, modules and providers.
```

or lists each difference as a warning. A converted stack should be identical
apart from what you changed on purpose. Nothing is refused: a new version is
allowed to change.

The root module keeps doing what it did with those inputs, too, so upgrading a
deployment to the converted version should plan no changes to its resources:

- stack locals still replace a provider's own values — a `tags` local still
  replaces the provider's tags, and the provider's `tags` input is still not
  settable — though the converted stack declares them as ordinary `locals`;
- each module call still receives the provider configurations its module needs,
  aliased ones such as `aws.us-east-1` included;
- platform values (`INFRAWEAVE_…`) reach modules exactly as they did.

What any republish changes, converted or not: provider versions are locked afresh
when publishing, and the comparison lists a provider that moved. Plan one
deployment on the new version before upgrading the rest.

A test runs the claims publisher's own code and the OpenTofu path over the same
stack and fails if the interfaces they publish differ.

OpenTofu written beside the claims comes along: a module it already declares is
kept rather than generated again, as publishing the claims does. Claims
publishing is more lenient about that OpenTofu than an OpenTofu stack is — it
merges a provider configured in the stack, or a local only a provider defines —
so when converting would give a stack that does not publish, Convert says what to
fix and changes nothing.

Later, a team can remove `interface: modules` and declare only the inputs and
outputs it wants. That changes what deployments can set, so publish it as a major
version.

The agent tools write OpenTofu; to have an agent work on a claims stack, convert
it first.

## Without a module directory

`infraweave mcp` with no `--dir` serves the read tools alone: the catalog,
deployments, and failure diagnosis. That is the right setup for asking questions
about an installation, and it means an agent working in a repository that has
nothing to do with modules is never offered a tool that writes one.
