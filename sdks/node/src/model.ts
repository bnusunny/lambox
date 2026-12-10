/**
 * Decoding and encoding for the generated protocol types (`types.ts`).
 *
 * Each generated object type lists its fields as `[name, spec, required, omitNull, fallback]`.
 * A spec is `"str"`, `"bool"`, `["int", minimum]`, `["named", TypeName]`, `["list", spec]`,
 * `["map", spec]` or `["nullable", spec]`. Decoding is strict about types, because a value of
 * the wrong type is a protocol error, and ignores unknown fields, because the protocol only adds
 * optional fields within a major version. Missing optional fields get their default, as in the
 * Python SDK.
 */

export type Spec =
  | "str"
  | "bool"
  | readonly ["int", number | null]
  | readonly ["named", string]
  | readonly ["list", Spec]
  | readonly ["map", Spec]
  | readonly ["nullable", Spec];

export type FieldSpec = readonly [name: string, spec: Spec, required: boolean, omitNull: boolean, fallback: unknown];

/** A value does not match its protocol type. */
export class ProtocolValueError extends Error {
  override name = "ProtocolValueError";
}

/** Decodes JSON values into a protocol type and encodes them back. */
export interface Codec<T> {
  readonly typeName: string;
  /** Parse a decoded JSON value. Throws `ProtocolValueError` when it does not match. */
  decode(value: unknown): T;
  /** The JSON object for a value, leaving out optional fields that are null. */
  encode(value: T): Record<string, unknown>;
}

const enums = new Map<string, readonly string[]>();
const models = new Map<string, readonly FieldSpec[]>();

export function defineEnum(name: string, values: readonly string[]): void {
  enums.set(name, values);
}

export function defineModel<T>(name: string, fields: readonly FieldSpec[]): Codec<T> {
  models.set(name, fields);
  return {
    typeName: name,
    decode: (value) => decodeObject(name, value, name) as T,
    encode: (value) => encodeObject(name, value as Record<string, unknown>),
  };
}

function fail(path: string, expected: string, value: unknown): ProtocolValueError {
  return new ProtocolValueError(`${path}: expected ${expected}, got ${JSON.stringify(value)}`);
}

function isPlainObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function copy(value: unknown): unknown {
  return value === undefined ? undefined : structuredClone(value);
}

function decode(spec: Spec, value: unknown, path: string): unknown {
  if (spec === "str") {
    if (typeof value !== "string") throw fail(path, "a string", value);
    return value;
  }
  if (spec === "bool") {
    if (typeof value !== "boolean") throw fail(path, "true or false", value);
    return value;
  }
  switch (spec[0]) {
    case "int": {
      if (typeof value !== "number" || !Number.isInteger(value)) throw fail(path, "an integer", value);
      const min = spec[1];
      if (min !== null && value < min) throw fail(path, `an integer of at least ${min}`, value);
      return value;
    }
    case "nullable":
      return value === null ? null : decode(spec[1], value, path);
    case "list":
      if (!Array.isArray(value)) throw fail(path, "a list", value);
      return value.map((v, i) => decode(spec[1], v, `${path}[${i}]`));
    case "map":
      if (!isPlainObject(value)) throw fail(path, "an object", value);
      return Object.fromEntries(Object.entries(value).map(([k, v]) => [k, decode(spec[1], v, `${path}.${k}`)]));
    case "named": {
      const values = enums.get(spec[1]);
      if (values !== undefined) {
        if (typeof value !== "string") throw fail(path, `a ${spec[1]}`, value);
        if (!values.includes(value)) throw fail(path, `one of ${JSON.stringify(values)}`, value);
        return value;
      }
      return decodeObject(spec[1], value, path);
    }
  }
}

function fieldsOf(name: string): readonly FieldSpec[] {
  const fields = models.get(name);
  if (fields === undefined) throw new Error(`unknown protocol type ${name}`);
  return fields;
}

function decodeObject(name: string, data: unknown, path: string): Record<string, unknown> {
  if (!isPlainObject(data)) throw fail(path, `a ${name} object`, data);
  const out: Record<string, unknown> = {};
  for (const [field, spec, required, , fallback] of fieldsOf(name)) {
    if (Object.hasOwn(data, field)) {
      out[field] = decode(spec, data[field], `${path}.${field}`);
    } else if (required) {
      throw new ProtocolValueError(`${path}: missing ${field}`);
    } else if (fallback !== undefined) {
      out[field] = copy(fallback);
    }
  }
  return out;
}

function encode(spec: Spec, value: unknown): unknown {
  if (value === null || value === undefined || typeof spec === "string") return value ?? null;
  switch (spec[0]) {
    case "nullable":
      return encode(spec[1], value);
    case "list":
      return (value as unknown[]).map((v) => encode(spec[1], v));
    case "map":
      return Object.fromEntries(Object.entries(value as Record<string, unknown>).map(([k, v]) => [k, encode(spec[1], v)]));
    case "named":
      return enums.has(spec[1]) ? value : encodeObject(spec[1], value as Record<string, unknown>);
    default:
      return value;
  }
}

function encodeObject(name: string, value: Record<string, unknown>): Record<string, unknown> {
  const out: Record<string, unknown> = {};
  for (const [field, spec, required, omitNull, fallback] of fieldsOf(name)) {
    let v = value[field];
    if (v === undefined) {
      if (required) throw new ProtocolValueError(`${name}: missing ${field}`);
      v = copy(fallback);
    }
    if ((v === null || v === undefined) && omitNull) continue;
    out[field] = encode(spec, v);
  }
  return out;
}
