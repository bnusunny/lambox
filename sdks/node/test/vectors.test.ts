/**
 * The language-neutral conformance vectors (schema/vectors) against the generated types, with
 * the rules the Rust runner (crates/lambox-testkit) uses: a valid case parses and survives a round
 * trip unchanged; an invalid case is refused.
 */

import assert from "node:assert/strict";
import { readFileSync, readdirSync } from "node:fs";
import path from "node:path";
import { describe, test } from "node:test";

import { ProtocolValueError, type Codec, types } from "../src/index.js";
import { ROOT } from "./helpers.js";

const VECTORS = path.join(ROOT, "schema", "vectors");

interface VectorFile {
  type: string;
  cases: { name: string; valid: boolean; value: unknown }[];
}

const files: VectorFile[] = readdirSync(VECTORS)
  .filter((f) => f.endsWith(".json"))
  .sort()
  .map((f) => JSON.parse(readFileSync(path.join(VECTORS, f), "utf8")) as VectorFile);

test("every schema type has vectors", () => {
  const covered = new Set(files.map((f) => f.type));
  const schemas = readdirSync(path.join(ROOT, "schema"))
    .filter((f) => f.endsWith(".schema.json"))
    .map((f) => f.replace(/\.schema\.json$/, ""));
  assert.deepEqual(schemas.filter((s) => !covered.has(s)), []);
});

for (const file of files) {
  describe(file.type, () => {
    const codec = (types as unknown as Record<string, Codec<unknown>>)[file.type];
    for (const c of file.cases) {
      test(c.name, () => {
        assert.ok(codec, `no generated codec for ${file.type}`);
        if (c.valid) {
          const value = codec.decode(c.value);
          const again = codec.decode(JSON.parse(JSON.stringify(codec.encode(value))));
          assert.deepEqual(again, value, "a round trip changes the value");
        } else {
          assert.throws(() => codec.decode(c.value), ProtocolValueError);
        }
      });
    }
  });
}
