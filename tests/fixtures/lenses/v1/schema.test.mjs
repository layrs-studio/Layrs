// The Rust contract tests serialize the golden fixture; this checks that the
// published JSON Schema accepts it and refuses the shared invalid vectors.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import Ajv2020 from "ajv/dist/2020.js";

const json = (path) => JSON.parse(readFileSync(new URL(path, import.meta.url), "utf8"));
const golden = json("contract.golden.json"), schema = json("../../../../schemas/lenses/v1/lens-contract.schema.json");
const ajv = new Ajv2020.default({ strict: false, validateFormats: false });
ajv.addSchema(schema);
const accepts = (definition, value) => ajv.compile({ $ref: `${schema.$id}#/$defs/${definition}` })(value);
const edited = (value, edit) => { const copy = structuredClone(value); edit(copy); return copy; };

test("the schema accepts every golden document", () => {
  const { autoResolved, conflicted, unsupported } = golden.reconcileResults;
  for (const [definition, value] of [["lensManifest", golden.manifest], ["previewWindow", golden.previewWindow],
    ["diffWindow", golden.diffWindow], ["reconcileRequest", golden.reconcileInput],
    ["reconcileResponse", autoResolved], ["reconcileResponse", conflicted], ["reconcileResponse", unsupported]]) {
    assert.ok(accepts(definition, value), `${definition}: ${ajv.errorsText()}`);
  }
});

test("the schema agrees with the shared vectors", () => {
  const { paths, quotas } = json("bundle-validation.vectors.json");
  const entry = (manifest) => manifest.bundle.entrypoints.reconcile;
  for (const { name, value, valid } of paths) assert.equal(accepts("lensManifest", edited(golden.manifest, (m) => { entry(m).path = value; })), valid, name);
  for (const { name, value, valid } of quotas) assert.equal(accepts("lensManifest", edited(golden.manifest, (m) => { entry(m).resources.maxMemoryBytes = value; })), valid, name);
  for (const { name, value } of json("contract-negative.vectors.json").reconcileSides) {
    if (name === "present_size_matches_bytes") continue; // JSON Schema cannot compare the two fields.
    assert.equal(accepts("reconcileRequest", { ...golden.reconcileInput, base: value }), false, name);
  }
  const { autoResolved, conflicted, unsupported } = golden.reconcileResults, methods = [{ method: "manual", scope: "file" }];
  assert.equal(accepts("reconcileResponse", edited(autoResolved, (r) => { r.result.resolutionMethods = methods; })), false);
  assert.equal(accepts("reconcileResponse", edited(unsupported, (r) => { r.result.resolutionMethods = methods; })), false);
  assert.equal(accepts("reconcileResponse", edited(conflicted, (r) => { r.result.segments[1].text = "not allowed"; })), false);
  assert.equal(accepts("reconcileResponse", edited(autoResolved, (r) => { delete r.result.resolved.bytes; })), false);
});
