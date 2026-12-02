// The claims half of the bindings, from a JS runtime: a stack written as YAML
// deployment claims is shown as OpenTofu, edited with the ordinary edit
// functions, written back as claims, and converted. Run with `make wasm-smoke`.
const assert = require("node:assert/strict");
const {
  authoringMode,
  isClaimFile,
  claimsView,
  claimsFromOpenTofu,
  convertToOpenTofu,
  parseStack,
  composeStack,
  stackInterface,
  setModuleInput,
  validateManifest,
  scaffoldManifest,
} = require("../pkg-node/stack_compose_wasm.js");

const config = { registryHosts: ["registry.acme.com"] };

const files = [
  {
    name: "stack.yaml",
    contents:
      "apiVersion: infraweave.io/v1\nkind: Stack\nmetadata:\n  name: site\nspec:\n" +
      "  stackName: Site\n  description: d\n  reference: r\n" +
      "  stackVariableDefinitions:\n    - name: environment\n",
  },
  {
    name: "bucket.yaml",
    contents:
      "apiVersion: infraweave.io/v1\nkind: S3Bucket\nmetadata:\n  name: bucket\nspec:\n" +
      '  moduleVersion: 0.1.2-dev\n  region: N/A\n  variables:\n    bucketName: "{{ Stack::variables::environment }}-site"\n',
  },
  {
    name: "role.yaml",
    contents:
      "apiVersion: infraweave.io/v1\nkind: IAMRole\nmetadata:\n  name: role\nspec:\n" +
      '  moduleVersion: 0.1.0-dev\n  region: N/A\n  variables:\n    bucketArn: "{{ S3Bucket::bucket::bucketArn }}"\n',
  },
];

// --- 1. Which way a stack is written ---------------------------------------
assert.equal(authoringMode(files), "claims");
assert.equal(authoringMode([{ name: "main.tf", contents: "" }]), "opentofu");
assert.equal(isClaimFile("bucket.yaml"), true);
assert.equal(isClaimFile("stack.yaml"), false);
assert.equal(isClaimFile("examples/simple.yaml"), false);

// --- 2. The claims, as the canvas reads them --------------------------------
const view = claimsView(files, config);
assert.deepEqual(view.diagnostics, []);
assert.equal(view.locations["module.role"], "role.yaml");
assert.equal(view.locations["var.stack__environment"], "stack.yaml");
assert.ok(view.notApplicable.includes("missing-version"));

const parsed = parseStack(view.files, config);
assert.ok(
  parsed.graph.edges.some((edge) => edge.from === "module.bucket" && edge.to === "module.role"),
  "the wire a placeholder makes is drawn",
);
assert.deepEqual(parsed.requirements.map((r) => r.versionsPath).sort(), [
  "/api/v1/modules/versions/dev/iamrole",
  "/api/v1/modules/versions/dev/s3bucket",
]);
assert.ok(
  !validateManifest(files, config).some((d) => d.code === "manifest-wrong-kind"),
  "claims make it a stack, as publishing reads them",
);

// --- 3. An edit to the OpenTofu is a change to one claim --------------------
const main = view.files.find((file) => file.name === "main.tf");
const edited = setModuleInput(main.contents, "role", "role_name", {
  kind: "literal",
  value: "site-reader",
});
assert.equal(edited.ok, true, edited.error);
const written = claimsFromOpenTofu(
  view.files.map((file) => (file.name === "main.tf" ? { ...file, contents: edited.source } : file)),
  files,
  config,
  {},
);
assert.equal(written.ok, true, JSON.stringify(written.diagnostics));
const byName = Object.fromEntries(written.files.map((file) => [file.name, file.contents]));
assert.match(byName["role.yaml"], /roleName: site-reader/);
assert.match(byName["role.yaml"], /\{\{ S3Bucket::bucket::bucketArn \}\}/);
assert.equal(byName["bucket.yaml"], files[1].contents, "the other claim is untouched");
assert.equal(byName["stack.yaml"], files[0].contents, "and so is stack.yaml");
assert.deepEqual(
  written.files.map((file) => file.name),
  files.map((file) => file.name),
  "files keep their order",
);

// --- 4. What claims cannot hold is refused, and nothing is written ----------
const refused = claimsFromOpenTofu(
  view.files.map((file) =>
    file.name === "main.tf"
      ? { ...file, contents: `${file.contents}\noutput "arn" {\n  value = module.bucket.bucket_arn\n}\n` }
      : file,
  ),
  files,
  config,
  {},
);
assert.equal(refused.ok, false);
assert.equal(refused.files, null);
assert.match(refused.diagnostics[0].message, /Outputs cannot be declared/);

// --- 5. Converting writes the claims as OpenTofu, keeping their interface ---
const catalog = [
  {
    module: "s3bucket",
    module_name: "S3Bucket",
    track: "dev",
    version: "0.1.2-dev",
    tf_variables: [
      { name: "bucket_name", type: "string" },
      { name: "tags", type: "map(string)", default: {} },
    ],
    tf_outputs: [{ name: "bucket_arn" }],
    manifest: { spec: { providers: [{ name: "aws-5" }] } },
  },
  {
    module: "iamrole",
    module_name: "IAMRole",
    track: "dev",
    version: "0.1.0-dev",
    tf_variables: [
      { name: "bucket_arn", type: "string" },
      { name: "role_name", type: "string", sensitive: true, description: "The role" },
    ],
    tf_outputs: [{ name: "role_arn" }],
    manifest: { spec: { providers: [{ name: "aws-5" }] } },
  },
];

// No catalog needed: every claim becomes a module block with the values it had.
const offline = convertToOpenTofu(files, config, []);
assert.equal(offline.ok, true, JSON.stringify(offline.diagnostics));

const converted = convertToOpenTofu(files, config, catalog);
assert.equal(converted.ok, true, JSON.stringify(converted.diagnostics));
assert.ok(!converted.files.some((file) => isClaimFile(file.name)), "the claims are replaced");
const tfFiles = converted.files.filter((file) => file.name.endsWith(".tf"));
const tf = tfFiles.map((file) => file.contents).join("\n");
assert.match(tf, /module "role"/);
assert.match(tf, /registry\.acme\.com\/module\/iamrole\/aws/, "the catalog names the target system");
assert.match(tf, /bucket_arn\s*=\s*module\.bucket\.bucket_arn/);
assert.match(tf, /variable "stack__environment"/);
assert.doesNotMatch(tf, /role__role_name/, "nothing generated into the files");
const manifest = converted.files.find((file) => file.name === "stack.yaml").contents;
assert.match(manifest, /interface: modules/);
assert.equal(stackInterface(converted.files), "modules");
assert.equal(stackInterface(tfFiles), "declared");

// Composed with that interface, the stack exposes what its claims did.
const composed = composeStack(tfFiles, config, catalog, stackInterface(converted.files));
assert.deepEqual(
  composed.diagnostics.filter((d) => d.severity === "error"),
  [],
  "a required input left open is the stack's input, not a missing argument",
);
assert.deepEqual(
  composed.exposedInputs.map((input) => [input.variable, input.setByStack, input.claimPath]),
  [
    ["bucket__tags", false, "bucket.tags"],
    ["role__role_name", false, "role.roleName"],
  ],
);
assert.equal(composed.exposedInputs[1].sensitive, true);
assert.deepEqual(
  composed.returnedOutputs.map((output) => output.name),
  ["bucket__bucket_arn", "role__role_arn"],
);
assert.match(composed.tofu, /role_name\s*=\s*var\.role__role_name/);

// Without it, the same OpenTofu is missing an argument, which is right.
const declared = composeStack(tfFiles, config, catalog, "declared");
assert.ok(declared.diagnostics.some((d) => d.code === "missing-required-input"));

// --- 6. A new stack started as claims, before its first claim ---------------
const startedAsClaims = [
  {
    name: "stack.yaml",
    contents:
      "apiVersion: infraweave.io/v1\nkind: Stack\nmetadata:\n  name: site\nspec:\n" +
      "  stackName: Site\n  description: d\n  reference: r\n" +
      "  stackVariableDefinitions:\n    - name: environment\n",
  },
];
assert.ok(
  validateManifest(startedAsClaims, config).some((d) => d.code === "manifest-claims-only"),
  "read as OpenTofu, what only claims read is refused",
);
const asClaims = validateManifest(startedAsClaims, config, "claims");
assert.deepEqual(asClaims.filter((d) => d.severity === "error"), [], "started as claims, it belongs");
assert.ok(!asClaims.some((d) => d.code === "manifest-wrong-kind"), "nothing to judge the kind by yet");
assert.equal(
  scaffoldManifest([], "site", "claims").name,
  "stack.yaml",
  "a stack started as claims gets a stack manifest",
);
assert.equal(scaffoldManifest([], "site").name, "module.yaml", "new OpenTofu is a module");

console.log("claims bindings: ok");
