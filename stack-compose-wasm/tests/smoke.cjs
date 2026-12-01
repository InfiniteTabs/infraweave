// End-to-end check that the browser bindings work from a JS runtime: parse a
// stack, learn what to fetch, feed in an API-shaped response, and get OpenTofu
// back. Run with `make wasm-smoke`.
const assert = require("node:assert/strict");
const {
  parseStack,
  composeStack,
  checkRepeat,
  repeatSuggestions,
  organizeFiles,
  conventionalFile,
  moduleSource,
  connectionTargets,
} = require("../pkg-node/stack_compose_wasm.js");

const config = { registryHosts: ["registry.acme.com"] };

const files = [
  {
    name: "main.tf",
    contents: `
variable "name" {
  type = string
}

locals {
  prefix = "\${var.name}-app"
}

module "bucket" {
  source  = "registry.acme.com/module/s3bucket/aws"
  version = "~> 0.1-dev"

  bucket_name = "\${local.prefix}-assets"
}

resource "aws_s3_bucket_lifecycle_configuration" "expire" {
  bucket = module.bucket.bucket_id
}

output "arn" {
  value = module.bucket.bucket_arn
}
`,
  },
];

// --- 1. Parse: pure, no network -------------------------------------------
const parsed = parseStack(files, config);

assert.equal(parsed.requirements.length, 1, "one module needs resolving");
const [need] = parsed.requirements;
assert.equal(need.call, "bucket");
assert.equal(need.module, "s3bucket");
assert.equal(need.track, "dev");
assert.equal(need.versionConstraint, "~> 0.1-dev");
// The address names no track, so the version is where it came from.
assert.equal(need.track, "dev");
assert.equal(need.versionsPath, "/api/v1/modules/versions/dev/s3bucket");

assert.deepEqual(
  parsed.variables.map((v) => v.name),
  ["name"],
);
assert.deepEqual(
  parsed.outputs.map((o) => o.name),
  ["arn"],
);

// The graph is renderable before anything is fetched.
const ids = parsed.graph.nodes.map((n) => n.id).sort();
assert.deepEqual(ids, [
  "aws_s3_bucket_lifecycle_configuration.expire",
  "local.prefix",
  "module.bucket",
  "output.arn",
  "var.name",
]);
for (const edge of parsed.graph.edges) {
  assert.ok(ids.includes(edge.from), `dangling edge from ${edge.from}`);
  assert.ok(ids.includes(edge.to), `dangling edge to ${edge.to}`);
}

// --- 2. Catalog: shaped exactly like an API response ----------------------
const apiResponse = [
  {
    module: "s3bucket",
    module_name: "S3Bucket",
    module_type: "module",
    track: "dev",
    version: "0.1.2-dev",
    timestamp: "2026-01-01T00:00:00Z",
    s3_key: "s3bucket/s3bucket-0.1.2-dev.zip",
    tf_variables: [{ name: "bucket_name", type: "string", nullable: true }],
    tf_outputs: [
      { name: "bucket_arn", value: "", description: "" },
      { name: "bucket_id", value: "", description: "" },
    ],
    manifest: { spec: { providers: [{ name: "aws-6" }] } },
  },
  {
    module: "s3bucket",
    module_name: "S3Bucket",
    module_type: "module",
    track: "dev",
    version: "0.1.9-dev",
    timestamp: "2026-02-01T00:00:00Z",
    s3_key: "s3bucket/s3bucket-0.1.9-dev.zip",
    tf_variables: [{ name: "bucket_name", type: "string", nullable: true }],
    tf_outputs: [
      { name: "bucket_arn", value: "", description: "" },
      { name: "bucket_id", value: "", description: "" },
    ],
    manifest: { spec: { providers: [{ name: "aws-6" }] } },
  },
];

// --- 3. Compose -----------------------------------------------------------
const built = composeStack(files, config, apiResponse);

assert.equal(built.ok, true, `expected a clean build, got ${JSON.stringify(built.diagnostics)}`);
assert.equal(built.resolved.length, 1);
assert.deepEqual(built.resolved[0], {
  call: "bucket",
  module: "s3bucket",
  track: "dev",
  version: "0.1.9-dev", // ~> 0.1 picks the highest match
  kind: "module",
  vendorDir: "./S3Bucket-0.1.9-dev",
});
assert.deepEqual(built.providers, ["aws-6"]);

assert.ok(built.tofu.includes('source = "./S3Bucket-0.1.9-dev"'), built.tofu);
assert.ok(!built.tofu.includes("version ="), built.tofu);
assert.ok(built.tofu.includes("bucket = module.bucket.bucket_id"), built.tofu);

// --- 4. Mistakes come back as diagnostics, never as exceptions ------------
const broken = parseStack([{ name: "main.tf", contents: "module {{{" }], config);
assert.equal(broken.ok, false);
assert.equal(broken.diagnostics[0].code, "parse-error");
assert.ok(broken.diagnostics[0].message.includes("main.tf"));

const typo = composeStack(
  [
    {
      name: "main.tf",
      contents: `
module "bucket" {
  source      = "registry.acme.com/module/s3bucket/aws"
  version     = "~> 0.1-dev"
  bucket_nmae = "typo"
}
`,
    },
  ],
  config,
  apiResponse,
);
assert.equal(typo.ok, false);
const codes = typo.diagnostics.map((d) => d.code);
assert.ok(codes.includes("unknown-module-input"), JSON.stringify(typo.diagnostics));
assert.ok(
  typo.diagnostics.some((d) => d.message.includes("did you mean `bucket_name`?")),
  JSON.stringify(typo.diagnostics),
);

// Nothing was fetched at all — say so, rather than failing obscurely.
const unfetched = composeStack(files, config, []);
assert.equal(unfetched.ok, false);
assert.ok(unfetched.diagnostics.some((d) => d.code === "module-not-in-catalog"));

console.log("stack-compose-wasm smoke test: all assertions passed");

// --- 6. Format-preserving edits: the basis of two-way sync ----------------
const {
  setModuleInput,
  addModule,
  removeModule,
  setModuleVersion,
  addOutput,
} = require("../pkg-node/stack_compose_wasm.js");

const authored = `# Written by hand.
variable "name" {
  type = string
}

module "bucket" {
  source  = "registry.acme.com/module/s3bucket/aws"
  version = "~> 0.1-dev"

  # Assets live here.
  bucket_name = "\${var.name}-assets"
}
`;

// A property-panel edit must not disturb anything else in the file.
const renamed = setModuleInput(authored, "bucket", "bucket_name", {
  kind: "literal",
  value: "explicit-name",
});
assert.equal(renamed.ok, true, renamed.error ?? "");
assert.equal(renamed.source, authored.replace('"${var.name}-assets"', '"explicit-name"'));
assert.ok(renamed.source.includes("# Written by hand."));
assert.ok(renamed.source.includes("# Assets live here."));

// Wiring two blocks together in the canvas writes a reference, not a string.
const wired = setModuleInput(authored, "bucket", "kms_key_id", {
  kind: "expression",
  value: "aws_kms_key.k.arn",
});
assert.ok(wired.source.includes("kms_key_id = aws_kms_key.k.arn"), wired.source);
assert.ok(!wired.source.includes('"aws_kms_key.k.arn"'), wired.source);

// Dropping a node on the canvas.
const added = addModule(authored, {
  name: "queue",
  source: "registry.acme.com/module/sqsqueue/aws",
  version: "~> 2.0",
  inputs: [
    ["queue_name", { kind: "literal", value: "events" }],
    ["notification_arn", { kind: "expression", value: "module.bucket.bucket_arn" }],
  ],
});
assert.equal(added.ok, true, added.error ?? "");
assert.ok(added.source.includes('module "queue"'), added.source);
assert.ok(added.source.includes("notification_arn = module.bucket.bucket_arn"), added.source);
assert.ok(added.source.includes("# Written by hand."), added.source);

// A failed edit returns the source untouched with a reason, never throws.
const missing = setModuleInput(authored, "nope", "x", { kind: "literal", value: 1 });
assert.equal(missing.ok, false);
assert.equal(missing.source, authored);
assert.match(missing.error, /no module "nope"/);

// The round trip: edit -> parse -> the change is visible in the model.
const chained = addOutput(added.source, "arn", {
  kind: "expression",
  value: "module.bucket.bucket_arn",
}, "The bucket ARN");
const reparsed = parseStack([{ name: "main.tf", contents: chained.source }], config);
assert.deepEqual(
  reparsed.outputs.map((o) => o.name),
  ["arn"],
);
assert.equal(reparsed.requirements.length, 2);
assert.ok(reparsed.graph.nodes.some((n) => n.id === "module.queue"));

// Removing puts it back.
const removed = removeModule(chained.source, "queue");
assert.equal(removed.ok, true);
assert.ok(!removed.source.includes('module "queue"'), removed.source);
assert.ok(removed.source.includes("# Assets live here."), removed.source);

const bumped = setModuleVersion(authored, "bucket", "0.2.0");
assert.ok(bumped.source.includes('version = "0.2.0"'), bumped.source);

console.log("stack-compose-wasm edit round-trip: all assertions passed");

// --- 7. The panel needs to read values back, not just write them ---------
const assigned = parseStack(
  [
    {
      name: "main.tf",
      contents: `
variable "name" {
  type = string
}

module "eks" {
  source       = "infraweave::dev/eks"
  version      = "0.1.6-dev"
  cluster_name = var.name
  node_count   = 3
  labels       = { team = "platform" }
}
`,
    },
  ],
  config,
);

const eks = assigned.requirements.find((r) => r.call === "eks");
const input = (name) => eks.inputs.find((i) => i.name === name);

// A reference keeps its HCL form and is explicitly not plain data, which is how
// the panel knows to show a reference picker rather than a text field.
assert.equal(input("cluster_name").expression, "var.name");
assert.equal(input("cluster_name").literal, null);

assert.equal(input("node_count").literal, 3);
assert.deepEqual(input("labels").literal, { team: "platform" });

console.log("stack-compose-wasm assignments: all assertions passed");

// --- 8. A module not yet fetched must not erase the others ---------------
// This is the shape of the moment just after adding a module: the source names
// it, but its versions have not been fetched yet.
const midAdd = composeStack(
  [
    {
      name: "main.tf",
      contents: `
module "bucket" {
  source      = "registry.acme.com/module/s3bucket/aws"
  version     = "~> 0.1-dev"
  bucket_name = "b"
}

module "justadded" {
  source  = "registry.acme.com/module/eks/aws"
  version = "~> 1.0"
}
`,
    },
  ],
  config,
  apiResponse, // only knows about s3bucket
);

assert.equal(midAdd.ok, false, "the unfetched module is still a problem");
// ...but everything already known stays known, so an editor does not blank out
// every module's interface the moment a new one is added.
assert.equal(midAdd.resolved.length, 1);
assert.equal(midAdd.resolved[0].call, "bucket");
assert.equal(midAdd.resolved[0].version, "0.1.9-dev");
assert.deepEqual(midAdd.providers, ["aws-6"]);

const codes8 = midAdd.diagnostics.map((d) => d.code);
assert.ok(codes8.includes("module-not-in-catalog"), JSON.stringify(midAdd.diagnostics));
// One explanation, not two for the same cause.
assert.ok(!codes8.includes("unresolved-module"), JSON.stringify(midAdd.diagnostics));

console.log("stack-compose-wasm partial resolution: all assertions passed");

// --- 9. Locals: a variable goes in, a wrapped value comes out -------------
const { setLocal, removeLocal, renameLocal } = require("../pkg-node/stack_compose_wasm.js");

const withLocal = setLocal(
  `variable "name" {
  type = string
}
`,
  "prefixed",
  { kind: "expression", value: '"${var.name}-prod"' },
);
assert.equal(withLocal.ok, true, withLocal.error ?? "");
assert.ok(withLocal.source.includes("locals {"), withLocal.source);
assert.ok(withLocal.source.includes('prefixed = "${var.name}-prod"'), withLocal.source);

// A second local joins the block rather than starting another one.
const twoLocals = setLocal(withLocal.source, "suffixed", {
  kind: "expression",
  value: '"${var.name}-dev"',
});
assert.equal(twoLocals.source.match(/locals \{/g).length, 1, twoLocals.source);

// The parse reports locals, and the graph wires them to what they read.
const localParse = parseStack([{ name: "main.tf", contents: twoLocals.source }], config);
assert.deepEqual(
  localParse.locals.map((l) => l.name),
  ["prefixed", "suffixed"],
);
assert.ok(localParse.locals[0].expression.includes("var.name"));
assert.ok(localParse.graph.nodes.some((n) => n.id === "local.prefixed" && n.kind === "local"));
assert.ok(
  localParse.graph.edges.some((e) => e.from === "var.name" && e.to === "local.prefixed"),
  JSON.stringify(localParse.graph.edges),
);

// A module can then consume the local.
const consuming = setLocal(
  `variable "name" {
  type = string
}

module "bucket" {
  source      = "registry.acme.com/module/s3bucket/aws"
  version     = "~> 0.1-dev"
  bucket_name = local.prefixed
}
`,
  "prefixed",
  { kind: "expression", value: '"${var.name}-assets"' },
);
const consumed = composeStack(
  [{ name: "main.tf", contents: consuming.source }],
  config,
  apiResponse,
);
assert.equal(consumed.ok, true, JSON.stringify(consumed.diagnostics));
assert.ok(
  consumed.graph.edges.some((e) => e.from === "local.prefixed" && e.to === "module.bucket"),
  JSON.stringify(consumed.graph.edges),
);

// Renaming keeps the value; removing the last one takes the block with it.
const renamedLocal = renameLocal(withLocal.source, "prefixed", "leader");
assert.ok(renamedLocal.source.includes('leader = "${var.name}-prod"'), renamedLocal.source);
const removedLocal = removeLocal(withLocal.source, "prefixed");
assert.ok(!removedLocal.source.includes("locals"), removedLocal.source);

console.log("stack-compose-wasm locals: all assertions passed");

// --- 10. Wiring into a local and an output -------------------------------
const { setOutputValue } = require("../pkg-node/stack_compose_wasm.js");

const wireTarget = `variable "name" {
  type = string
}

locals {
  prefixed = ""
}

output "arn" {
  value = ""
}
`;

// Dropping a wire on a local replaces its value.
const wiredLocal = setLocal(wireTarget, "prefixed", {
  kind: "expression",
  value: "var.name",
});
assert.equal(wiredLocal.ok, true, wiredLocal.error ?? "");
assert.ok(wiredLocal.source.includes("prefixed = var.name"), wiredLocal.source);

// And on an output.
const wiredOutput = setOutputValue(wiredLocal.source, "arn", {
  kind: "expression",
  value: "local.prefixed",
});
assert.equal(wiredOutput.ok, true, wiredOutput.error ?? "");
assert.ok(wiredOutput.source.includes("value = local.prefixed"), wiredOutput.source);

// Both show up as edges, so the diagram matches the source.
const wiredParse = parseStack([{ name: "main.tf", contents: wiredOutput.source }], config);
assert.ok(
  wiredParse.graph.edges.some((e) => e.from === "var.name" && e.to === "local.prefixed"),
  JSON.stringify(wiredParse.graph.edges),
);
assert.ok(
  wiredParse.graph.edges.some((e) => e.from === "local.prefixed" && e.to === "output.arn"),
  JSON.stringify(wiredParse.graph.edges),
);

console.log("stack-compose-wasm wiring: all assertions passed");

// --- 11. Declaring and shaping a variable --------------------------------
const {
  addVariable,
  setBlockAttribute,
  removeBlockAttribute,
  renameBlock,
} = require("../pkg-node/stack_compose_wasm.js");

const declared = addVariable("", "input", "string", undefined, undefined);
assert.equal(declared.ok, true, declared.error ?? "");
assert.ok(declared.source.includes('variable "input"'), declared.source);
assert.ok(declared.source.includes("type = string"), declared.source);

// The parse reports enough to prefill an editor.
const varParse = parseStack([{ name: "main.tf", contents: declared.source }], config);
assert.deepEqual(varParse.variables, [
  { name: "input", type: "string", description: null, default: null },
]);

// Retype, describe, and give it a default.
let shaped = setBlockAttribute(declared.source, "variable", "input", "type", {
  kind: "expression",
  value: "number",
}).source;
shaped = setBlockAttribute(shaped, "variable", "input", "description", {
  kind: "literal",
  value: "How many",
}).source;
shaped = setBlockAttribute(shaped, "variable", "input", "default", {
  kind: "expression",
  value: "3",
}).source;

const shapedParse = parseStack([{ name: "main.tf", contents: shaped }], config);
assert.deepEqual(shapedParse.variables, [
  { name: "input", type: "number", description: "How many", default: "3" },
]);

// Clearing the default makes it required again.
const required = removeBlockAttribute(shaped, "variable", "input", "default");
const requiredParse = parseStack([{ name: "main.tf", contents: required.source }], config);
assert.equal(requiredParse.variables[0].default, null);

// Renaming changes the declaration; references are left for validation.
const renamedVar = renameBlock(shaped, "variable", "input", "count");
assert.ok(renamedVar.source.includes('variable "count"'), renamedVar.source);

console.log("stack-compose-wasm variables: all assertions passed");

// --- 12. Outputs and repeated modules ------------------------------------
const exposed = addOutput(
  `module "bucket" {
  source      = "registry.acme.com/module/s3bucket/aws"
  version     = "~> 0.1-dev"
  bucket_name = "b"
}
`,
  "arn",
  { kind: "expression", value: "module.bucket.bucket_arn" },
  "The bucket ARN",
);
assert.equal(exposed.ok, true, exposed.error ?? "");

const exposedParse = parseStack([{ name: "main.tf", contents: exposed.source }], config);
assert.deepEqual(exposedParse.outputs, [
  { name: "arn", value: "module.bucket.bucket_arn", description: "The bucket ARN" },
]);

// A repeated module is allowed, and indexed references still resolve against
// what the module publishes.
const repeatedSource = `
variable "names" {
  type = set(string)
}

module "bucket" {
  source      = "registry.acme.com/module/s3bucket/aws"
  version     = "~> 0.1-dev"
  for_each    = var.names
  bucket_name = each.value
}

output "arns" {
  value = [for b in module.bucket : b.bucket_arn]
}
`;

const repeated = composeStack(
  [{ name: "main.tf", contents: repeatedSource }],
  config,
  apiResponse,
);
assert.equal(repeated.ok, true, JSON.stringify(repeated.diagnostics));
// Composing rewrites sources to the vendored paths, so the authored source is
// what still carries the catalog reference.
assert.ok(repeated.tofu.includes('source = "./S3Bucket-0.1.9-dev"'), repeated.tofu);
// The composed artifact is re-rendered by the formatter, so alignment is
// normalised — unlike edits, which preserve the author's own formatting.
assert.ok(repeated.tofu.includes("for_each = var.names"), repeated.tofu);

const repeatedParse = parseStack([{ name: "main.tf", contents: repeatedSource }], config);
const bucketCall = repeatedParse.requirements.find((r) => r.call === "bucket");
assert.deepEqual(bucketCall.repeat, { kind: "for_each", expression: "var.names" });
// `each.value` is OpenTofu's own namespace, not a dangling reference.
assert.ok(!repeated.diagnostics.some((d) => d.code === "unknown-module-reference"));

// A typo in an indexed reference is still caught.
const indexedTypo = composeStack(
  [
    {
      name: "main.tf",
      contents: `
module "bucket" {
  source      = "registry.acme.com/module/s3bucket/aws"
  version     = "~> 0.1-dev"
  count       = 2
  bucket_name = "b"
}

output "arn" {
  value = module.bucket[0].bukcet_arn
}
`,
    },
  ],
  config,
  apiResponse,
);
assert.equal(indexedTypo.ok, false);
assert.ok(
  indexedTypo.diagnostics.some((d) => d.message.includes("did you mean `bucket_arn`?")),
  JSON.stringify(indexedTypo.diagnostics),
);

console.log("stack-compose-wasm outputs and loops: all assertions passed");

// --- 13. count and for_each are mutually exclusive -----------------------
const { setModuleRepeat } = require("../pkg-node/stack_compose_wasm.js");

const looped = `module "s3bucket" {
  source   = "registry.acme.com/module/s3bucket/aws"
  version  = "~> 0.1-dev"
  for_each = toset(var.buckets)
}
`;

// Switching kind is one edit, so the block is never left with both.
const switched = setModuleRepeat(looped, "s3bucket", "count", "1");
assert.equal(switched.ok, true, switched.error ?? "");
assert.ok(switched.source.includes("count = 1"), switched.source);
assert.ok(!switched.source.includes("for_each"), switched.source);

// Clearing removes whichever was set.
const unlooped = setModuleRepeat(switched.source, "s3bucket", undefined, undefined);
assert.ok(!unlooped.source.includes("count"), unlooped.source);
assert.ok(!unlooped.source.includes("for_each"), unlooped.source);

// Written by hand, both at once is reported rather than silently produced.
const bothSet = parseStack(
  [
    {
      name: "main.tf",
      contents: `module "s3bucket" {
  source   = "registry.acme.com/module/s3bucket/aws"
  version  = "~> 0.1-dev"
  count    = 1
  for_each = toset(var.buckets)
}
`,
    },
  ],
  config,
);
assert.equal(bothSet.ok, false);
assert.ok(
  bothSet.diagnostics.some((d) => d.code === "count-and-for-each"),
  JSON.stringify(bothSet.diagnostics),
);

console.log("stack-compose-wasm repeat exclusivity: all assertions passed");

// --- 14. What a module iterates over is a dependency ---------------------
const iterating = parseStack(
  [
    {
      name: "main.tf",
      contents: `
variable "clusters" {
  type = set(string)
}

module "eks" {
  source   = "registry.acme.com/module/eks/aws"
  version  = "~> 0.1-dev"
  for_each = toset(var.clusters)
}
`,
    },
  ],
  config,
);
assert.equal(iterating.ok, true, JSON.stringify(iterating.diagnostics));
// The loop input shows as an edge, so the diagram does not hide the dependency.
assert.ok(
  iterating.graph.edges.some(
    (e) => e.from === "var.clusters" && e.to === "module.eks" && e.input === "for_each",
  ),
  JSON.stringify(iterating.graph.edges),
);

// A typo there fails exactly like a typo in an argument.
const iteratingTypo = parseStack(
  [
    {
      name: "main.tf",
      contents: `
variable "clusters" {
  type = set(string)
}

module "eks" {
  source   = "registry.acme.com/module/eks/aws"
  version  = "~> 0.1-dev"
  for_each = toset(var.clusters2)
}
`,
    },
  ],
  config,
);
assert.equal(iteratingTypo.ok, false);
const typoDiagnostic = iteratingTypo.diagnostics.find(
  (d) => d.code === "unknown-variable-reference",
);
assert.ok(typoDiagnostic, JSON.stringify(iteratingTypo.diagnostics));
assert.ok(typoDiagnostic.message.startsWith("`for_each`"), typoDiagnostic.message);
assert.equal(typoDiagnostic.block, 'module "eks"');

console.log("stack-compose-wasm loop dependencies: all assertions passed");

// --- 15. Choosing what to loop over --------------------------------------
const loopable = [
  {
    name: "main.tf",
    contents: `
variable "name"     { type = string }
variable "clusters" { type = list(string) }
variable "tags"     { type = map(string) }
variable "replicas" { type = number }
variable "enabled"  { type = bool }

module "eks" {
  source  = "registry.acme.com/module/eks/aws"
  version = "~> 0.1-dev"
}
`,
  },
];

// A string is not something you can loop over, and saying so is the whole point.
const overAString = checkRepeat(loopable, config, "for_each", "var.name");
assert.equal(overAString.ok, false);
assert.equal(overAString.typeName, "string");
assert.equal(overAString.diagnostics[0].code, "for-each-not-a-collection");

// A list is, but only once it is keyed — and the fix comes with the complaint.
const overAList = checkRepeat(loopable, config, "for_each", "var.clusters");
assert.equal(overAList.ok, false);
assert.equal(overAList.diagnostics[0].code, "for-each-needs-a-set");
assert.equal(overAList.fix.expression, "toset(var.clusters)");
assert.equal(overAList.fix.kind, "for_each");

// Applying that fix passes, and names what the block can then read.
const fixed = checkRepeat(loopable, config, "for_each", overAList.fix.expression);
assert.equal(fixed.ok, true);
assert.equal(fixed.typeName, "set(string)");
assert.deepEqual(
  fixed.bindings.map((b) => b.expression),
  ["each.key", "each.value"],
);

// A literal says exactly which instances it would create.
const literal = checkRepeat(loopable, config, "for_each", 'toset(["eu", "us"])');
assert.equal(literal.ok, true);
assert.deepEqual(literal.instances, ["eu", "us"]);

// Nothing known means nothing reported, ever.
const unknown = checkRepeat(loopable, config, "for_each", "cidrsubnets(var.cidr, 4)");
assert.equal(unknown.ok, true);
assert.equal(unknown.typeName, null);

// Mid-keystroke is an ordinary state, not an exception.
assert.equal(checkRepeat(loopable, config, "for_each", "toset(var.").ok, false);

// And what the stack already declares is offered, shaped to fit.
const offered = repeatSuggestions(loopable, config, "eks");
const expressions = offered.map((s) => s.expression);
assert.ok(expressions.includes("toset(var.clusters)"), JSON.stringify(expressions));
assert.ok(expressions.includes("var.tags"), JSON.stringify(expressions));
assert.ok(expressions.includes("var.replicas"), JSON.stringify(expressions));
assert.ok(expressions.includes("var.enabled ? 1 : 0"), JSON.stringify(expressions));
assert.ok(
  !expressions.some((e) => e.includes("var.name")),
  "a string must not be offered as something to loop over",
);
// Everything offered survives the check that guards the field.
for (const suggestion of offered) {
  const checked = checkRepeat(loopable, config, suggestion.kind, suggestion.expression);
  assert.equal(checked.ok, true, `${suggestion.expression}: ${JSON.stringify(checked.diagnostics)}`);
}

console.log("stack-compose-wasm repeat guidance: all assertions passed");

// --- 16. Blocks say what they hold ---------------------------------------
const typed = parseStack(
  [
    {
      name: "main.tf",
      contents: `
variable "clusters" { type = list(string) }
variable "loose"    { }

locals {
  cluster_set = toset(var.clusters)
}
`,
    },
  ],
  config,
);
const nodeType = (id) => typed.graph.nodes.find((n) => n.id === id)?.valueType;
assert.equal(nodeType("var.clusters"), "list(string)");
assert.equal(nodeType("local.cluster_set"), "set(string)");
assert.equal(nodeType("var.loose"), undefined, "nothing known, nothing claimed");

console.log("stack-compose-wasm block types: all assertions passed");

// --- 17. The conventional file layout ------------------------------------
assert.equal(conventionalFile("variable"), "variables.tf");
assert.equal(conventionalFile("locals"), "locals.tf");
assert.equal(conventionalFile("module"), "main.tf");
assert.equal(conventionalFile("resource"), "main.tf");
// What the module looks up lives apart from what it creates.
assert.equal(conventionalFile("data"), "data.tf");

const mixed = [
  {
    name: "main.tf",
    contents: `# What this module is for.

variable "name" {
  type = string
}

# The cluster everything runs on.
module "eks" {
  source = "registry.acme.com/module/eks/aws"
  version = "~> 0.1-dev"
}

output "endpoint" {
  value = module.eks.kubernetes_endpoint
}
`,
  },
  { name: "README.md", contents: "# Not OpenTofu\n" },
];

const organized = organizeFiles(mixed);
assert.deepEqual(
  organized.map((f) => f.name),
  ["main.tf", "variables.tf", "outputs.tf", "README.md"],
);

const byName = Object.fromEntries(organized.map((f) => [f.name, f.contents]));
// A comment written above a block goes where the block goes.
assert.ok(byName["main.tf"].includes("# The cluster everything runs on."));
// A header set off by a blank line is about the file, and stays in it.
assert.ok(byName["main.tf"].startsWith("# What this module is for."));
assert.ok(!byName["variables.tf"].includes("What this module is for"));
assert.equal(byName["variables.tf"], 'variable "name" {\n  type = string\n}\n');
assert.equal(byName["README.md"], "# Not OpenTofu\n", "not part of the root module");

// What it organises still parses, and to the same stack.
const before = parseStack(mixed.filter((f) => f.name.endsWith(".tf")), config);
const after = parseStack(organized.filter((f) => f.name.endsWith(".tf")), config);
assert.deepEqual(
  after.graph.nodes.map((n) => n.id).sort(),
  before.graph.nodes.map((n) => n.id).sort(),
);
// And doing it twice changes nothing.
assert.deepEqual(organizeFiles(organized), organized);

console.log("stack-compose-wasm file layout: all assertions passed");

// --- 18. Addressing a published module -----------------------------------
// With a registry configured, what the editor writes is ordinary OpenTofu.
assert.equal(
  moduleSource(config, "dev", "eks", "hashicorp/aws"),
  "registry.acme.com/module/eks/aws",
);
assert.equal(moduleSource(config, "dev", "eks", "aws-6"), "registry.acme.com/module/eks/aws");
assert.equal(
  moduleSource(config, "dev", "eks", undefined),
  "registry.acme.com/module/eks/infraweave",
);
// Without one, the shorthand is the only thing that resolves.
assert.equal(moduleSource({}, "dev", "eks", "hashicorp/aws"), "infraweave::dev/eks");

// And what it writes, it reads back as the same module — with the track coming
// from the version, since the address has nowhere to put one.
const addressedAs = (version) =>
  parseStack(
    [
      {
        name: "main.tf",
        contents: `module "eks" {
  source  = "${moduleSource(config, "dev", "eks", "hashicorp/aws")}"
  version = "${version}"
}
`,
      },
    ],
    config,
  ).requirements[0];

assert.equal(addressedAs("0.1.6-dev").module, "eks");
assert.equal(addressedAs("0.1.6-dev").track, "dev");
assert.equal(addressedAs("0.1.6-dev").versionsPath, "/api/v1/modules/versions/dev/eks");
// A prerelease is opt-in, here as everywhere.
assert.equal(addressedAs("0.1.6").track, "stable");
assert.equal(addressedAs("~> 0.1-dev").track, "dev");
assert.equal(addressedAs("~> 0.1").track, "stable");

const addressed = parseStack(
  [
    {
      name: "main.tf",
      contents: `module "eks" {
  source  = "${moduleSource(config, "dev", "eks", "hashicorp/aws")}"
  version = "0.1.6-dev"
}
`,
    },
  ],
  config,
);
assert.ok(
  !addressed.diagnostics.some((d) => d.code === "foreign-module-source"),
  JSON.stringify(addressed.diagnostics),
);

// The shape that used to carry the track is not an address any more, and the
// diagnostic says what to write instead.
const oldForm = parseStack(
  [
    {
      name: "main.tf",
      contents: `module "eks" {
  source  = "registry.acme.com/dev/eks/aws"
  version = "0.1.6-dev"
}
`,
    },
  ],
  config,
);
const foreign = oldForm.diagnostics.find((d) => d.code === "foreign-module-source");
assert.ok(foreign, JSON.stringify(oldForm.diagnostics));
assert.ok(foreign.message.includes("registry.acme.com/module/eks/<system>"), foreign.message);

console.log("stack-compose-wasm module addressing: all assertions passed");

// --- 19. Where a value can be dragged ------------------------------------
const wiring = [
  {
    name: "main.tf",
    contents: `
variable "name"     { type = string }
variable "clusters" { type = list(string) }

module "bucket" {
  source  = "registry.acme.com/module/s3bucket/aws"
  version = "~> 0.1-dev"
}

module "queue" {
  source  = "registry.acme.com/module/sqsqueue/aws"
  version = "~> 1.0-dev"
}
`,
  },
];

const catalogForWiring = [
  {
    module: "s3bucket",
    module_name: "S3Bucket",
    module_type: "module",
    track: "dev",
    version: "0.1.3-dev",
    tf_variables: [
      { name: "bucket_name", type: "string" },
      { name: "allowed_origins", type: "list(string)", default: [] },
    ],
    tf_outputs: [
      // A pass-through, so its type is knowable without seeing inside.
      { name: "bucket_name", value: "var.bucket_name" },
      // A resource attribute, which is not.
      { name: "bucket_arn", value: "aws_s3_bucket.this.arn" },
    ],
  },
  {
    module: "sqsqueue",
    module_name: "SqsQueue",
    module_type: "module",
    track: "dev",
    version: "1.0.0-dev",
    tf_variables: [
      { name: "queue_name", type: "string" },
      { name: "subscribers", type: "list(string)", default: [] },
    ],
    tf_outputs: [{ name: "queue_url", value: "aws_sqs_queue.this.url" }],
  },
];

const fitOf = (expression, id, input) => {
  const target = connectionTargets(wiring, config, catalogForWiring, expression).find(
    (t) => t.id === id && t.input === input,
  );
  assert.ok(target, `no target ${id}:${input}`);
  return target;
};

// A string fits a string input, and reaches a list input as a one-element list.
assert.equal(fitOf("var.name", "module.bucket", "bucket_name").fit, "direct");
assert.equal(fitOf("var.name", "module.bucket", "bucket_name").typeName, "string");
const oneOrigin = fitOf("var.name", "module.bucket", "allowed_origins");
assert.equal(oneOrigin.fit, "wrapped");
assert.equal(oneOrigin.expression, "[var.name]");

// A list fits the list input, and reaches `for_each` with the wrap it needs.
assert.equal(fitOf("var.clusters", "module.bucket", "allowed_origins").fit, "direct");
const forEach = fitOf("var.clusters", "module.bucket", "for_each");
assert.equal(forEach.fit, "wrapped");
assert.equal(forEach.expression, "toset(var.clusters)");
// And a string has no business there at all.
assert.equal(fitOf("var.name", "module.bucket", "for_each").fit, "no");

// An output whose value passes an input straight through carries that type
// across to the next module, which is the whole point of reading `value`.
assert.equal(fitOf("module.bucket.bucket_name", "module.queue", "queue_name").fit, "direct");
const oneSubscriber = fitOf("module.bucket.bucket_name", "module.queue", "subscribers");
assert.equal(oneSubscriber.fit, "wrapped");
assert.equal(oneSubscriber.expression, "[module.bucket.bucket_name]");

// Nothing is known about an output that returns a resource attribute, so every
// port stays open rather than being dimmed on a guess.
for (const target of connectionTargets(
  wiring,
  config,
  catalogForWiring,
  "module.bucket.bucket_arn",
)) {
  assert.notEqual(target.fit, "no", `${target.id}:${target.input}`);
}

// A module is never offered its own ports.
assert.ok(
  !connectionTargets(wiring, config, catalogForWiring, "module.bucket.bucket_arn").some(
    (t) => t.id === "module.bucket",
  ),
);

// A local and an output take a value of any shape.
assert.equal(
  connectionTargets(
    [
      {
        name: "main.tf",
        contents: `variable "name" { type = string }\nlocals { p = "x" }\n`,
      },
    ],
    config,
    [],
    "var.name",
  ).find((t) => t.id === "local.p").fit,
  "direct",
);

console.log("stack-compose-wasm connection targets: all assertions passed");

// --- Manifest: which one a directory needs, and whether it is right ----------
{
  const { validateManifest, scaffoldManifest } = require("../pkg-node/stack_compose_wasm.js");
  const composition = [
    {
      name: "main.tf",
      contents:
        'module "site" {\n  source  = "registry.acme.com/module/s3bucket/aws"\n  version = "1.0.0"\n}\n',
    },
  ];

  // No manifest yet: not wrong, not publishable either.
  const missing = validateManifest(composition, config);
  assert.deepEqual(missing.map((d) => d.code), ["manifest-missing"]);
  assert.equal(missing[0].severity, "warning");

  // A composition is a stack, named from the hint in a shape the rules accept.
  const scaffold = scaffoldManifest(composition, config, "static-site");
  assert.equal(scaffold.name, "stack.yaml");
  assert.ok(scaffold.contents.includes("stackName: StaticSite"), scaffold.contents);
  const scaffolded = validateManifest([...composition, scaffold], config);
  assert.ok(
    scaffolded.every((d) => d.severity === "warning"),
    "a scaffold asks for a description, but has no errors: " + JSON.stringify(scaffolded),
  );

  // Describing a composition as a module is refused, as publishing would.
  const wrongKind = validateManifest(
    [
      ...composition,
      {
        name: "module.yaml",
        contents:
          "apiVersion: infraweave.io/v1\nkind: Module\nmetadata:\n  name: staticsite\nspec:\n" +
          "  moduleName: StaticSite\n  version: 1.0.0\n  description: d\n  reference: r\n" +
          "  providers:\n    - name: aws-5\n",
      },
    ],
    config,
  );
  assert.ok(
    wrongKind.some((d) => d.code === "manifest-wrong-kind" && d.severity === "error"),
    JSON.stringify(wrongKind),
  );

  console.log("stack-compose-wasm manifest: all assertions passed");
}
