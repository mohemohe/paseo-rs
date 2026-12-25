// Node-compatible server plugin host used for plugins that need Node.js
// built-ins or the Node-side Paseo SDK surface. The Rust supervisor speaks the
// same JSON-lines protocol as it does to the Boa host.
import vm from "node:vm";
import fs from "node:fs";
import fsp from "node:fs/promises";
import path from "node:path";
import crypto from "node:crypto";
import childProcess from "node:child_process";
import http from "node:http";
import util from "node:util";
import { pathToFileURL } from "node:url";

const __paseoFactory = /*__PASEO_FACTORY__*/;

const rawWrite = process.stdout.write.bind(process.stdout);
let logSequence = 0;
let initialized = false;
let pluginId = "";
let bundle = null;
let stopping = false;

function writeEvent(event) {
  rawWrite(JSON.stringify(event) + "\n");
}

function emitLog(stream, message) {
  const text = String(message);
  writeEvent({
    type: "log",
    entry: {
      sequence: ++logSequence,
      timestamp_ms: Date.now(),
      stream,
      message: text.length > 16 * 1024 ? text.slice(0, 16 * 1024) : text,
    },
  });
}

const formatArgs = (...args) =>
  util.formatWithOptions({ colors: false, depth: 6 }, ...args);
console.log = (...args) => emitLog("stdout", formatArgs(...args));
console.info = (...args) => emitLog("stdout", formatArgs(...args));
console.debug = (...args) => emitLog("stdout", formatArgs(...args));
console.warn = (...args) => emitLog("stderr", formatArgs(...args));
console.error = (...args) => emitLog("stderr", formatArgs(...args));
process.stdout.write = (chunk, encoding, callback) => {
  emitLog("stdout", Buffer.isBuffer(chunk) ? chunk.toString("utf8") : String(chunk));
  if (typeof encoding === "function") encoding();
  else if (typeof callback === "function") callback();
  return true;
};

/** The plugin's requests go through the proxies of the environment (upstream `server/network`). */
function useEnvironmentProxy(env) {
  const invalid = [];
  const proxy = (name) => {
    const value = env[name];
    if (!value?.trim()) return undefined;
    try {
      const url = new URL(value.includes("://") ? value : `http://${value}`);
      if (url.protocol !== "http:" && url.protocol !== "https:") throw new Error("not HTTP");
      decodeURIComponent(url.username);
      decodeURIComponent(url.password);
      return url.href;
    } catch {
      invalid.push(name);
      return undefined;
    }
  };
  const http_proxy = proxy("http_proxy") ?? proxy("HTTP_PROXY");
  const https_proxy = proxy("https_proxy") ?? proxy("HTTPS_PROXY") ?? http_proxy;
  if (invalid.length > 0) {
    emitLog("stderr", `Ignoring invalid proxy settings of the environment: ${invalid.join(", ")}`);
  }
  const bypass = env.no_proxy ?? env.NO_PROXY ?? "";
  if (!https_proxy || bypass.split(/[,\s]+/).includes("*")) return;
  // Node.js has this since 24.14. Without it the plugin connects directly.
  http.setGlobalProxyFromEnv?.({
    ...(http_proxy && { http_proxy }),
    https_proxy,
    no_proxy: `${bypass},localhost,127.0.0.1,[::1],::1`,
  });
}

// ---------------------------------------------------------------------------
// Minimal Zod-compatible schema runtime
// ---------------------------------------------------------------------------

class ZodError extends Error {
  constructor(issues) {
    super(issues.map((issue) => issue.message).join("\n"));
    this.name = "ZodError";
    this.issues = issues;
  }
}

function issue(path, message, code = "custom") {
  return { code, path, message };
}

function isPlainObject(value) {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function hasOwn(object, key) {
  return Object.prototype.hasOwnProperty.call(object, key);
}

class Schema {
  constructor(kind, def = {}) {
    this.kind = kind;
    Object.assign(this, def);
  }
  clone(patch) {
    const copy = Object.create(Object.getPrototypeOf(this));
    Object.assign(copy, this, patch);
    return copy;
  }
  _parse(input, p = []) {
    switch (this.kind) {
      case "any":
      case "unknown":
        return input;
      case "never":
        throw new ZodError([issue(p, "Invalid input: expected never")]);
      case "undefined":
        if (input === undefined) return undefined;
        throw new ZodError([issue(p, "Invalid input: expected undefined")]);
      case "null":
        if (input === null) return null;
        throw new ZodError([issue(p, "Invalid input: expected null")]);
      case "void":
        if (input === undefined) return undefined;
        throw new ZodError([issue(p, "Invalid input: expected void")]);
      case "boolean":
        if (typeof input === "boolean") return input;
        throw new ZodError([issue(p, "Invalid input: expected boolean")]);
      case "number": {
        if (typeof input !== "number" || Number.isNaN(input))
          throw new ZodError([issue(p, "Invalid input: expected number")]);
        let value = input;
        if (hasOwn(this, "integer") && this.integer && !Number.isSafeInteger(value))
          throw new ZodError([issue(p, "Invalid input: expected int")]);
        if (hasOwn(this, "finite") && this.finite && !Number.isFinite(value))
          throw new ZodError([issue(p, "Invalid input: expected finite number")]);
        if (hasOwn(this, "min") && this.min !== undefined && value < this.min)
          throw new ZodError([issue(p, `Number must be greater than or equal to ${this.min}`)]);
        if (hasOwn(this, "max") && this.max !== undefined && value > this.max)
          throw new ZodError([issue(p, `Number must be less than or equal to ${this.max}`)]);
        if (this.gt !== undefined && value <= this.gt)
          throw new ZodError([issue(p, `Number must be greater than ${this.gt}`)]);
        if (this.lt !== undefined && value >= this.lt)
          throw new ZodError([issue(p, `Number must be less than ${this.lt}`)]);
        if (hasOwn(this, "multipleOf") && this.multipleOf !== undefined && value % this.multipleOf !== 0)
          throw new ZodError([issue(p, `Number must be a multiple of ${this.multipleOf}`)]);
        return value;
      }
      case "bigint":
        if (typeof input === "bigint") return input;
        throw new ZodError([issue(p, "Invalid input: expected bigint")]);
      case "date":
        if (input instanceof Date && !Number.isNaN(input.getTime())) return input;
        throw new ZodError([issue(p, "Invalid input: expected date")]);
      case "string": {
        if (typeof input !== "string")
          throw new ZodError([issue(p, "Invalid input: expected string")]);
        let value = input;
        if (hasOwn(this, "trim") && this.trim) value = value.trim();
        if (hasOwn(this, "toLowerCase") && this.toLowerCase) value = value.toLowerCase();
        if (hasOwn(this, "toUpperCase") && this.toUpperCase) value = value.toUpperCase();
        for (const check of this.checks ?? []) {
          const message = check(value, p);
          if (message) throw new ZodError([issue(p, message)]);
        }
        if (hasOwn(this, "min") && this.min !== undefined && [...value].length < this.min)
          throw new ZodError([issue(p, `String must contain at least ${this.min} character(s)`)]);
        if (hasOwn(this, "max") && this.max !== undefined && [...value].length > this.max)
          throw new ZodError([issue(p, `String must contain at most ${this.max} character(s)`)]);
        if (hasOwn(this, "length") && this.length !== undefined && [...value].length !== this.length)
          throw new ZodError([issue(p, `String must contain exactly ${this.length} character(s)`)]);
        return value;
      }
      case "literal": {
        if (this.values.some((value) => Object.is(value, input))) return input;
        throw new ZodError([issue(p, `Invalid input: expected ${this.values.map(String).join(" or ")}`)]);
      }
      case "enum": {
        if (this.values.includes(input)) return input;
        throw new ZodError([issue(p, `Invalid option: expected one of ${this.values.join("|")}`)]);
      }
      case "array": {
        if (!Array.isArray(input))
          throw new ZodError([issue(p, "Invalid input: expected array")]);
        if (hasOwn(this, "min") && this.min !== undefined && input.length < this.min)
          throw new ZodError([issue(p, `Array must contain at least ${this.min} element(s)`)]);
        if (hasOwn(this, "max") && this.max !== undefined && input.length > this.max)
          throw new ZodError([issue(p, `Array must contain at most ${this.max} element(s)`)]);
        if (hasOwn(this, "length") && this.length !== undefined && input.length !== this.length)
          throw new ZodError([issue(p, `Array must contain exactly ${this.length} element(s)`)]);
        return input.map((item, index) => this.item._parse(item, [...p, index]));
      }
      case "tuple": {
        if (!Array.isArray(input))
          throw new ZodError([issue(p, "Invalid input: expected tuple")]);
        const rest = this.rest;
        const min = this.items.length;
        if (input.length < min || (!rest && input.length > min))
          throw new ZodError([issue(p, "Invalid tuple length")]);
        const out = this.items.map((item, index) => item._parse(input[index], [...p, index]));
        if (rest) {
          for (let index = min; index < input.length; index++)
            out.push(rest._parse(input[index], [...p, index]));
        }
        return out;
      }
      case "object": {
        if (!isPlainObject(input))
          throw new ZodError([issue(p, "Invalid input: expected object")]);
        const out = {};
        for (const [key, field] of Object.entries(this.shape)) {
          if (Object.prototype.hasOwnProperty.call(input, key)) {
            const value = field._parse(input[key], [...p, key]);
            if (value !== undefined) out[key] = value;
          } else {
            const missing = hasOwn(field, "_missing") ? field._missing([...p, key]) : { optional: false };
            if (missing.present) out[key] = missing.value;
            else if (!missing.optional)
              throw new ZodError([issue([...p, key], "Invalid input: required field is missing")]);
          }
        }
        if (hasOwn(this, "catchall") && this.catchall) {
          for (const [key, value] of Object.entries(input)) {
            if (Object.prototype.hasOwnProperty.call(this.shape, key)) continue;
            out[key] = this.catchall._parse(value, [...p, key]);
          }
        } else if (this.unknownKeys === "passthrough") {
          for (const [key, value] of Object.entries(input)) {
            if (!Object.prototype.hasOwnProperty.call(this.shape, key)) out[key] = value;
          }
        } else if (this.unknownKeys === "strict") {
          for (const key of Object.keys(input)) {
            if (!Object.prototype.hasOwnProperty.call(this.shape, key))
              throw new ZodError([issue([...p, key], "Unrecognized key")]);
          }
        }
        return out;
      }
      case "record": {
        if (!isPlainObject(input))
          throw new ZodError([issue(p, "Invalid input: expected record")]);
        const out = {};
        for (const [key, value] of Object.entries(input)) {
          if (this.key) this.key._parse(key, [...p, key]);
          out[key] = this.value._parse(value, [...p, key]);
        }
        return out;
      }
      case "partialRecord": {
        if (!isPlainObject(input))
          throw new ZodError([issue(p, "Invalid input: expected record")]);
        const out = {};
        const allowed = new Set(this.values);
        for (const [key, value] of Object.entries(input)) {
          if (!allowed.has(key))
            throw new ZodError([issue([...p, key], "Unrecognized key")]);
          out[key] = this.value._parse(value, [...p, key]);
        }
        return out;
      }
      case "union": {
        let firstError;
        for (const option of this.options) {
          try {
            return option._parse(input, p);
          } catch (error) {
            if (!(error instanceof ZodError)) throw error;
            firstError ??= error;
          }
        }
        throw firstError ?? new ZodError([issue(p, "Invalid input")]);
      }
      case "discriminatedUnion": {
        if (!isPlainObject(input))
          throw new ZodError([issue(p, "Invalid input: expected object")]);
        const discriminator = input[this.discriminator];
        const option = this.optionsByValue.get(discriminator);
        if (!option)
          throw new ZodError([issue([...p, this.discriminator], "Invalid discriminator value")]);
        return option._parse(input, p);
      }
      case "intersection": {
        const left = this.left._parse(input, p);
        const right = this.right._parse(input, p);
        if (isPlainObject(left) && isPlainObject(right)) return { ...left, ...right };
        return right;
      }
      case "optional": {
        if (input === undefined) return undefined;
        return this.inner._parse(input, p);
      }
      case "nullable": {
        if (input === null) return null;
        return this.inner._parse(input, p);
      }
      case "default": {
        if (input === undefined) {
          const value = typeof this.defaultValue === "function" ? this.defaultValue() : this.defaultValue;
          return structuredCloneSafe(value);
        }
        return this.inner._parse(input, p);
      }
      case "prefault": {
        if (input === undefined) {
          const value = typeof this.defaultValue === "function" ? this.defaultValue() : this.defaultValue;
          return this.inner._parse(structuredCloneSafe(value), p);
        }
        return this.inner._parse(input, p);
      }
      case "catch": {
        try {
          return this.inner._parse(input, p);
        } catch {
          return typeof this.catchValue === "function" ? this.catchValue({ input }) : structuredCloneSafe(this.catchValue);
        }
      }
      case "preprocess":
        return this.inner._parse(this.preprocessFn(input), p);
      case "transform":
        return this.transformFn(this.inner._parse(input, p), { path: p });
      case "coerce": {
        const convert = this.convert;
        return this.inner._parse(convert(input), p);
      }
      case "lazy":
        return this.getter()._parse(input, p);
      case "instanceof":
        if (input instanceof this.ctor) return input;
        throw new ZodError([issue(p, `Invalid input: expected instance of ${this.ctor?.name ?? "type"}`)]);
      case "json":
        return jsonValue(input, p);
      default:
        throw new Error(`Unsupported schema kind: ${this.kind}`);
    }
  }
  parse(input) {
    let value = this._parse(input, []);
    for (const check of this.refinements ?? []) {
      if (!check.fn(value)) {
        const message = check.message ?? "Invalid input";
        throw new ZodError([issue([], message)]);
      }
    }
    return value;
  }
  safeParse(input) {
    try {
      return { success: true, data: this.parse(input) };
    } catch (error) {
      if (error instanceof ZodError) return { success: false, error };
      throw error;
    }
  }
  async parseAsync(input) {
    let value = this._parse(input, []);
    for (const check of this.refinements ?? []) {
      if (!(await check.fn(value))) {
        const message = check.message ?? "Invalid input";
        throw new ZodError([issue([], message)]);
      }
    }
    return value;
  }
  async safeParseAsync(input) {
    try {
      return { success: true, data: await this.parseAsync(input) };
    } catch (error) {
      if (error instanceof ZodError) return { success: false, error };
      throw error;
    }
  }
  spa(input) {
    return this.safeParseAsync(input);
  }
  optional() {
    const inner = this;
    const schema = new Schema("optional", { inner });
    schema._missing = (p) => ({ optional: true, present: false });
    return schema;
  }
  nullable() {
    return new Schema("nullable", { inner: this });
  }
  nullish() {
    return this.nullable().optional();
  }
  default(value) {
    const inner = this;
    const schema = new Schema("default", { inner, defaultValue: value });
    schema._missing = (p) => {
      const v = typeof value === "function" ? value() : value;
      return { optional: true, present: true, value: structuredCloneSafe(v) };
    };
    return schema;
  }
  prefault(value) {
    const inner = this;
    const schema = new Schema("prefault", { inner, defaultValue: value });
    schema._missing = (p) => {
      const v = typeof value === "function" ? value() : value;
      return {
        optional: true,
        present: true,
        value: inner._parse(structuredCloneSafe(v), p),
      };
    };
    return schema;
  }
  catch(value) {
    return new Schema("catch", { inner: this, catchValue: value });
  }
  describe(description) {
    return this.clone({ description });
  }
  meta(meta) {
    return this.clone({ meta });
  }
  brand() {
    return this;
  }
  readonly() {
    return this;
  }
  refine(fn, params) {
    const message = typeof params === "string" ? params : params?.message;
    return this.clone({ refinements: [...(this.refinements ?? []), { fn, message }] });
  }
  superRefine(fn) {
    return this.refine((value, ctx) => {
      let failed = false;
      fn(value, {
        addIssue(issueValue) {
          failed = true;
          ctx?.addIssue?.(issueValue);
        },
      });
      return !failed;
    });
  }
  transform(fn) {
    return new Schema("transform", { inner: this, transformFn: fn });
  }
  pipe(other) {
    const inner = this;
    return new Schema("transform", { inner, transformFn: (value) => other.parse(value) });
  }
  array() {
    return z.array(this);
  }
  toJSONSchema() {
    const schema = schemaToJsonSchema(this);
    schema.$schema = "http://json-schema.org/draft-07/schema#";
    return schema;
  }
}

function schemaToJsonSchema(schema) {
  if (!schema || typeof schema !== "object") return {};
  switch (schema.kind) {
    case "any":
    case "unknown":
      return {};
    case "never":
      return { not: {} };
    case "undefined":
    case "void":
      return { type: "null" };
    case "null":
      return { type: "null" };
    case "boolean":
      return { type: "boolean" };
    case "string": {
      const out = { type: "string" };
      if (hasOwn(schema, "min") && schema.min !== undefined) out.minLength = schema.min;
      if (hasOwn(schema, "max") && schema.max !== undefined) out.maxLength = schema.max;
      if (hasOwn(schema, "length") && schema.length !== undefined) {
        out.minLength = schema.length;
        out.maxLength = schema.length;
      }
      for (const check of schema.checks ?? []) {
        // Best-effort pattern metadata for common string validators.
        if (check.format === "email") out.format = "email";
        if (check.format === "url") out.format = "uri";
        if (check.format === "uuid") out.format = "uuid";
        if (check.pattern) out.pattern = check.pattern;
        if (check.startsWith) out.pattern = `^${escapeRegExp(check.startsWith)}`;
        if (check.endsWith) out.pattern = `${escapeRegExp(check.endsWith)}$`;
        if (check.includes) out.pattern = escapeRegExp(check.includes);
      }
      if (hasOwn(schema, "trim") || hasOwn(schema, "toLowerCase") || hasOwn(schema, "toUpperCase")) {
        // Transform metadata is not expressible in JSON Schema.
      }
      if (schema.description !== undefined) out.description = schema.description;
      return out;
    }
    case "number": {
      const out = { type: hasOwn(schema, "integer") && schema.integer ? "integer" : "number" };
      if (hasOwn(schema, "min") && schema.min !== undefined) out.minimum = schema.min;
      if (hasOwn(schema, "max") && schema.max !== undefined) out.maximum = schema.max;
      if (hasOwn(schema, "gt") && schema.gt !== undefined) out.exclusiveMinimum = schema.gt;
      if (hasOwn(schema, "lt") && schema.lt !== undefined) out.exclusiveMaximum = schema.lt;
      if (hasOwn(schema, "multipleOf") && schema.multipleOf !== undefined)
        out.multipleOf = schema.multipleOf;
      if (out.type === "integer" && out.minimum === undefined && out.maximum === undefined) {
        out.minimum = -9007199254740991;
        out.maximum = 9007199254740991;
      }
      if (schema.description !== undefined) out.description = schema.description;
      return out;
    }
    case "bigint":
      return { type: "integer" };
    case "date":
      return { type: "string", format: "date-time" };
    case "literal":
      if (schema.values.length === 1) {
        const value = schema.values[0];
        return { type: value === null ? "null" : typeof value, const: value };
      }
      return { enum: schema.values };
    case "enum":
      return { type: "string", enum: schema.values };
    case "array": {
      const out = { type: "array", items: schemaToJsonSchema(schema.item) };
      if (hasOwn(schema, "min") && schema.min !== undefined) out.minItems = schema.min;
      if (hasOwn(schema, "max") && schema.max !== undefined) out.maxItems = schema.max;
      if (hasOwn(schema, "length") && schema.length !== undefined) {
        out.minItems = schema.length;
        out.maxItems = schema.length;
      }
      return out;
    }
    case "tuple":
      return {
        type: "array",
        items: schema.items.map(schemaToJsonSchema),
        minItems: schema.items.length,
        ...(schema.rest ? {} : { maxItems: schema.items.length, additionalItems: false }),
      };
    case "object": {
      const properties = {};
      const required = [];
      for (const [key, field] of Object.entries(schema.shape)) {
        properties[key] = schemaToJsonSchema(field);
        if (!schemaAcceptsUndefined(field)) required.push(key);
      }
      const out = { type: "object", properties };
      if (required.length) out.required = required;
      if (schema.unknownKeys === "strict") out.additionalProperties = false;
      else if (hasOwn(schema, "catchall") && schema.catchall)
        out.additionalProperties = schemaToJsonSchema(schema.catchall);
      return out;
    }
    case "record":
      return { type: "object", additionalProperties: schemaToJsonSchema(schema.value) };
    case "partialRecord":
      return { type: "object", additionalProperties: schemaToJsonSchema(schema.value) };
    case "union":
    case "discriminatedUnion":
      return { anyOf: schema.options.map(schemaToJsonSchema) };
    case "intersection":
      return { allOf: [schemaToJsonSchema(schema.left), schemaToJsonSchema(schema.right)] };
    case "optional":
      return schemaToJsonSchema(schema.inner);
    case "nullable": {
      const out = { anyOf: [schemaToJsonSchema(schema.inner), { type: "null" }] };
      if (schema.description !== undefined) out.description = schema.description;
      return out;
    }
    case "default":
    case "prefault": {
      const out = schemaToJsonSchema(schema.inner);
      out.default = typeof schema.defaultValue === "function" ? undefined : schema.defaultValue;
      if (out.default === undefined) delete out.default;
      if (schema.description !== undefined) out.description = schema.description;
      return out;
    }
    case "catch":
      return schemaToJsonSchema(schema.inner);
    case "preprocess":
    case "transform":
    case "coerce":
      return schemaToJsonSchema(schema.inner);
    case "lazy":
      return schemaToJsonSchema(schema.getter());
    case "instanceof":
      return {};
    case "json":
      return {};
    default:
      return {};
  }
}

function schemaAcceptsUndefined(schema) {
  if (!schema || typeof schema !== "object") return false;
  switch (schema.kind) {
    case "optional":
    case "default":
    case "catch":
    case "any":
    case "unknown":
    case "void":
    case "undefined":
      return true;
    case "nullable":
    case "described":
      return schemaAcceptsUndefined(schema.inner);
    case "union":
      return schema.options.some(schemaAcceptsUndefined);
    default:
      return false;
  }
}

function escapeRegExp(value) {
  return String(value).replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

function structuredCloneSafe(value) {
  try {
    return structuredClone(value);
  } catch {
    return value;
  }
}

function jsonValue(value, p) {
  if (
    value === null ||
    typeof value === "string" ||
    typeof value === "boolean"
  )
    return value;
  if (typeof value === "number") {
    if (!Number.isFinite(value)) throw new ZodError([issue(p, "Invalid JSON number")]);
    return value;
  }
  if (Array.isArray(value)) return value.map((item, index) => jsonValue(item, [...p, index]));
  if (isPlainObject(value)) {
    const out = {};
    for (const [key, item] of Object.entries(value)) out[key] = jsonValue(item, [...p, key]);
    return out;
  }
  throw new ZodError([issue(p, "Invalid JSON value")]);
}

const z = {
  ZodError,
  Schema,
  object(shape, params) {
    return new Schema("object", {
      shape: shape ?? {},
      unknownKeys: params?.unknownKeys ?? "strip",
      catchall: params?.catchall ?? null,
    });
  },
  strictObject(shape) {
    return new Schema("object", { shape: shape ?? {}, unknownKeys: "strict", catchall: null });
  },
  looseObject(shape) {
    return new Schema("object", { shape: shape ?? {}, unknownKeys: "passthrough", catchall: null });
  },
  array(item) {
    return new Schema("array", { item });
  },
  tuple(items, rest) {
    return new Schema("tuple", { items, rest: rest ?? null });
  },
  string() {
    return new Schema("string", { checks: [] });
  },
  number() {
    return new Schema("number", {});
  },
  int() {
    return new Schema("number", { integer: true });
  },
  boolean() {
    return new Schema("boolean", {});
  },
  null() {
    return new Schema("null", {});
  },
  undefined() {
    return new Schema("undefined", {});
  },
  void() {
    return new Schema("void", {});
  },
  any() {
    return new Schema("any", {});
  },
  unknown() {
    return new Schema("unknown", {});
  },
  never() {
    return new Schema("never", {});
  },
  date() {
    return new Schema("date", {});
  },
  bigint() {
    return new Schema("bigint", {});
  },
  literal(...values) {
    return new Schema("literal", { values: values.flat() });
  },
  enum(values) {
    const list = Array.isArray(values) ? values : Object.values(values);
    const schema = new Schema("enum", { values: list });
    schema.options = list;
    schema.enum = Object.fromEntries(list.map((value) => [value, value]));
    return schema;
  },
  nativeEnum(values) {
    const list = Object.values(values);
    const schema = new Schema("enum", { values: list });
    schema.options = list;
    schema.enum = values;
    return schema;
  },
  union(options) {
    return new Schema("union", { options });
  },
  discriminatedUnion(discriminator, options) {
    const map = new Map();
    for (const option of options) {
      const field = option.shape?.[discriminator];
      if (!field) continue;
      if (field.kind === "literal") for (const value of field.values) map.set(value, option);
      else if (field.kind === "enum") for (const value of field.values) map.set(value, option);
    }
    return new Schema("discriminatedUnion", { discriminator, options, optionsByValue: map });
  },
  intersection(left, right) {
    return new Schema("intersection", { left, right });
  },
  record(key, value) {
    return new Schema("record", { key: key ?? z.string(), value: value ?? z.any() });
  },
  partialRecord(key, value) {
    const list = key?.kind === "enum" ? key.values : key?.kind === "literal" ? key.values : [];
    return new Schema("partialRecord", { values: list, value: value ?? z.any() });
  },
  optional(inner) {
    return inner.optional();
  },
  nullable(inner) {
    return inner.nullable();
  },
  default(inner, value) {
    return inner.default(value);
  },
  preprocess(fn, inner) {
    return new Schema("preprocess", { preprocessFn: fn, inner });
  },
  transform(inner, fn) {
    return new Schema("transform", { inner, transformFn: fn });
  },
  lazy(getter) {
    return new Schema("lazy", { getter });
  },
  custom() {
    return new Schema("any", {});
  },
  instanceof(ctor) {
    return new Schema("instanceof", { ctor });
  },
  json() {
    return new Schema("json", {});
  },
  coerce: {
    string(inner = z.string()) {
      return new Schema("coerce", { inner, convert: (v) => (v == null ? v : String(v)) });
    },
    number(inner = z.number()) {
      return new Schema("coerce", { inner, convert: (v) => (v == null || v === "" ? v : Number(v)) });
    },
    boolean(inner = z.boolean()) {
      return new Schema("coerce", {
        inner,
        convert: (v) => {
          if (typeof v === "boolean") return v;
          if (v === "true" || v === 1 || v === "1") return true;
          if (v === "false" || v === 0 || v === "0" || v === "") return false;
          return Boolean(v);
        },
      });
    },
    date(inner = z.date()) {
      return new Schema("coerce", { inner, convert: (v) => (v == null || v instanceof Date ? v : new Date(v)) });
    },
  },
  iso: {
    datetime() {
      return z.string().regex(/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})$/);
    },
    date() {
      return z.string().regex(/^\d{4}-\d{2}-\d{2}$/);
    },
    time() {
      return z.string().regex(/^\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})?$/);
    },
  },
  email() {
    return z.string().email();
  },
  url() {
    return z.string().url();
  },
  uuid() {
    return z.string().uuid();
  },
  const(...values) {
    return z.literal(...values);
  },
};
z.ZodType = Schema;

function stringMethod(name, apply) {
  Schema.prototype[name] = function (...args) {
    return apply.call(this, ...args);
  };
}
const cloneWithChecks = (schema, fn) =>
  schema.clone({ checks: [...(schema.checks ?? []), fn] });
stringMethod("min", function (n) {
  return this.clone({ min: n });
});
stringMethod("max", function (n) {
  return this.clone({ max: n });
});
stringMethod("length", function (n) {
  return this.clone({ length: n });
});
stringMethod("nonempty", function () {
  return this.clone({ min: 1 });
});
stringMethod("regex", function (pattern, message) {
  const regex = pattern instanceof RegExp ? pattern : new RegExp(pattern);
  const check = (value) => {
    if (!regex.test(value)) return message ?? `Invalid string: must match ${regex}`;
  };
  check.pattern = regex.source;
  return cloneWithChecks(this, check);
});
stringMethod("email", function (message) {
  const check = (value) => {
    if (!/^[^\s@]+@[^\s@]+\.[^\s@]+$/.test(value)) return message ?? "Invalid email";
  };
  check.format = "email";
  return cloneWithChecks(this, check);
});
stringMethod("url", function (message) {
  const check = (value) => {
    try {
      const parsed = new URL(value);
      if (parsed.protocol === "http:" || parsed.protocol === "https:" || parsed.protocol.length > 1) return;
    } catch {}
    return message ?? "Invalid url";
  };
  check.format = "url";
  return cloneWithChecks(this, check);
});
stringMethod("uuid", function (message) {
  const check = (value) => {
    if (!/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(value))
      return message ?? "Invalid UUID";
  };
  check.format = "uuid";
  return cloneWithChecks(this, check);
});
stringMethod("startsWith", function (prefix, message) {
  const check = (value) => (value.startsWith(prefix) ? undefined : message ?? `Must start with ${prefix}`);
  check.startsWith = prefix;
  return cloneWithChecks(this, check);
});
stringMethod("endsWith", function (suffix, message) {
  const check = (value) => (value.endsWith(suffix) ? undefined : message ?? `Must end with ${suffix}`);
  check.endsWith = suffix;
  return cloneWithChecks(this, check);
});
stringMethod("includes", function (substring, message) {
  const check = (value) => (value.includes(substring) ? undefined : message ?? `Must include ${substring}`);
  check.includes = substring;
  return cloneWithChecks(this, check);
});
stringMethod("trim", function () {
  return this.clone({ trim: true });
});
stringMethod("toLowerCase", function () {
  return this.clone({ toLowerCase: true });
});
stringMethod("toUpperCase", function () {
  return this.clone({ toUpperCase: true });
});
stringMethod("int", function () {
  return this.clone({ integer: true });
});
stringMethod("finite", function () {
  return this.clone({ finite: true });
});
stringMethod("positive", function () {
  return this.clone({ gt: 0 });
});
stringMethod("nonnegative", function () {
  return this.clone({ min: 0 });
});
stringMethod("negative", function () {
  return this.clone({ lt: 0 });
});
stringMethod("nonpositive", function () {
  return this.clone({ max: 0 });
});
stringMethod("multipleOf", function (n) {
  return this.clone({ multipleOf: n });
});
stringMethod("safe", function () {
  return this.clone({ min: -Number.MAX_SAFE_INTEGER, max: Number.MAX_SAFE_INTEGER, integer: true });
});
stringMethod("strict", function () {
  return this.kind === "object" ? this.clone({ unknownKeys: "strict" }) : this;
});
stringMethod("passthrough", function () {
  return this.kind === "object" ? this.clone({ unknownKeys: "passthrough" }) : this;
});
stringMethod("strip", function () {
  return this.kind === "object" ? this.clone({ unknownKeys: "strip" }) : this;
});
stringMethod("catchall", function (schema) {
  return this.kind === "object" ? this.clone({ catchall: schema }) : this;
});
stringMethod("extend", function (shape) {
  return this.clone({ shape: { ...this.shape, ...shape } });
});
stringMethod("merge", function (other) {
  return this.clone({
    shape: { ...this.shape, ...(other?.shape ?? {}) },
    unknownKeys: other?.unknownKeys ?? this.unknownKeys,
  });
});
stringMethod("partial", function (mask) {
  const shape = {};
  for (const [key, value] of Object.entries(this.shape ?? {})) {
    if (!mask || mask[key]) shape[key] = value.optional();
    else shape[key] = value;
  }
  return this.clone({ shape });
});
stringMethod("required", function (mask) {
  if (this.kind !== "object") return this;
  const shape = {};
  for (const [key, value] of Object.entries(this.shape ?? {})) {
    if (!mask || mask[key]) shape[key] = unwrapOptional(value);
    else shape[key] = value;
  }
  return this.clone({ shape });
});
stringMethod("pick", function (mask) {
  const shape = {};
  for (const [key, value] of Object.entries(this.shape ?? {})) if (mask[key]) shape[key] = value;
  return this.clone({ shape });
});
stringMethod("omit", function (mask) {
  const shape = {};
  for (const [key, value] of Object.entries(this.shape ?? {})) if (!mask[key]) shape[key] = value;
  return this.clone({ shape });
});
stringMethod("keyof", function () {
  return z.enum(Object.keys(this.shape ?? {}));
});
stringMethod("nonempty", function () {
  return this.clone({ min: 1 });
});

function unwrapOptional(schema) {
  if (schema.kind === "optional") return schema.inner;
  if (schema.kind === "default") return schema.inner;
  return schema;
}

// ---------------------------------------------------------------------------
// Host state and protocol
// ---------------------------------------------------------------------------

const RPC_NAME = /^[a-z][a-z0-9._-]*$/;
const PROVIDER_ID = /^[a-z][a-z0-9._-]*$/;

const handlers = new Map();
const subscriptions = new Map();
const activeSubscriptions = new Map();
const providers = new Map();
const usageSources = new Map();
const tunnelProviders = new Map();
const authenticationSources = new Map();
const authenticationListeners = new Map();
const providerConnections = new Map();
const pendingHostRequests = new Map();
const pendingPaseoSubscriptions = new Map();
const pendingLifecycle = new Map();
const pendingWorktree = new Map();
let nextHostRequest = 1;
let nextPaseoSubscription = 1;
let cleanup = null;
let lifecycleSink = null;
let lastLifecycle = null;
let worktreeManager = null;
const accessAuthenticators = new Map();
let paseoApi = null;
let settingsDirectory = null;
let serverId;
const hookHandlers = new Map();
const agentTools = new Map();
const pendingAgentToolCalls = new Map();
let nextInstallationRequest = 1;

function hostError(kind, fields = {}) {
  return { kind, ...fields };
}

function sendRpcError(requestId, error) {
  writeEvent({ type: "error", request_id: requestId, error });
}

function errorMessage(error) {
  if (error instanceof ZodError) return error.message;
  if (error instanceof Error) return error.message;
  return String(error);
}

function validateJsonTransport(value, label = "output") {
  if (value instanceof Uint8Array) return value;
  if (value instanceof ArrayBuffer) return new Uint8Array(value);
  if (ArrayBuffer.isView(value)) return new Uint8Array(value.buffer, value.byteOffset, value.byteLength);
  const seen = new Set();
  const walk = (item, path) => {
    if (item === null || item === undefined) return;
    if (typeof item === "bigint") throw new Error(`${path} contains bigint`);
    if (typeof item === "function" || typeof item === "symbol")
      throw new Error(`${path} contains unsupported ${typeof item}`);
    if (item instanceof ArrayBuffer || ArrayBuffer.isView(item))
      throw new Error(`${path} contains binary data nested in a value`);
    if (Array.isArray(item)) {
      if (seen.has(item)) throw new Error(`${path} contains a cycle`);
      seen.add(item);
      for (let index = 0; index < item.length; index++) walk(item[index], `${path}[${index}]`);
      seen.delete(item);
      return;
    }
    if (typeof item === "object") {
      if (seen.has(item)) throw new Error(`${path} contains a cycle`);
      seen.add(item);
      for (const [key, child] of Object.entries(item)) walk(child, `${path}.${key}`);
      seen.delete(item);
    }
  };
  walk(value, label);
  return value;
}

function serializeOutput(value) {
  if (value instanceof Uint8Array) return { binary: Buffer.from(value).toString("base64") };
  if (value instanceof ArrayBuffer) return { binary: Buffer.from(new Uint8Array(value)).toString("base64") };
  if (ArrayBuffer.isView(value))
    return { binary: Buffer.from(value.buffer, value.byteOffset, value.byteLength).toString("base64") };
  validateJsonTransport(value);
  return { value };
}

function sendResult(requestId, output) {
  if (output === undefined) {
    writeEvent({ type: "result", request_id: requestId });
    return;
  }
  const encoded = serializeOutput(output);
  if (encoded.binary !== undefined)
    writeEvent({ type: "binaryResult", request_id: requestId, output: encoded.binary });
  else writeEvent({ type: "result", request_id: requestId, output: encoded.value });
}

function daemonRequest(buildEvent) {
  return new Promise((resolve, reject) => {
    const id = nextHostRequest++;
    pendingHostRequests.set(id, { resolve, reject });
    writeEvent(buildEvent(id));
  });
}

function agentsRef(agent, request = paseoRequest) {
  const id = typeof agent === "string" ? agent : agent?.id;
  if (typeof id !== "string") throw new Error("Expected an agent id");
  const handle = {
    id,
    timeline: {
      append: (item) =>
        daemonRequest((requestId) => ({
          type: "timelineAppend",
          request_id: requestId,
          agent_id: id,
          item,
        })),
      refetch: (options = {}) =>
        daemonRequest((requestId) => ({
          type: "timelineRefetch",
          request_id: requestId,
          agent_id: id,
          options: options ?? {},
        })),
    },
    send: async (text, options) => {
      if (typeof text !== "string") throw new Error("Expected a message text");
      await daemonRequest((requestId) => ({
        type: "agentSend",
        request_id: requestId,
        agent_id: id,
        text,
        ...(options === undefined ? {} : { options }),
      }));
    },
    respondToPermission: async (input) => {
      if (!input || typeof input !== "object") throw new Error("Expected permission response options");
      if (typeof input.requestId !== "string")
        throw new Error("permission response requires a string requestId");
      if (input.response === undefined)
        throw new Error("permission response requires a response object");
      await daemonRequest((requestId) => ({
        type: "respondToPermission",
        request_id: requestId,
        agent_id: id,
        permission_request_id: input.requestId,
        response: input.response,
      }));
    },
    refresh: async (requestId) => {
      const result = await request(
        "agents.refresh",
        requestId === undefined ? { agentId: id } : { agentId: id, requestId },
      );
      return result ?? null;
    },
    reload: async (options) => {
      await request(
        "agents.reload",
        options?.requestId === undefined
          ? { agentId: id }
          : { agentId: id, requestId: options.requestId },
      );
      return handle.refresh();
    },
    current: () => null,
  };
  return handle;
}

// The daemon does what an event wants for the caller of the call `scope`.
function inScope(scope, event) {
  return scope === undefined ? event : { type: "scoped", call: scope, event };
}

function paseoRequest(method, payload, scope) {
  return daemonRequest((requestId) =>
    inScope(scope, {
      type: "paseoCall",
      request_id: requestId,
      method,
      payload: payload ?? {},
    }),
  );
}

function subscribePaseo(scope, method, payload, emit, closed) {
  const subscriptionId = nextPaseoSubscription++;
  const promise = new Promise((resolve, reject) => {
    pendingPaseoSubscriptions.set(subscriptionId, { resolve, reject, emit, closed });
  });
  writeEvent(
    inScope(scope, {
      type: "paseoSubscribe",
      request_id: subscriptionId,
      method,
      payload: payload ?? {},
    }),
  );
  return { id: subscriptionId, promise };
}

function releasePaseo(scope, subscriptionId) {
  pendingPaseoSubscriptions.delete(subscriptionId);
  writeEvent(inScope(scope, { type: "paseoRelease", subscription_id: subscriptionId }));
}

// With a scope, the API of that call alone.
function createPaseo(scope) {
  return __paseoFactory(
    agentsRef,
    (method, payload) => paseoRequest(method, payload, scope),
    (...args) => subscribePaseo(scope, ...args),
    (subscriptionId) => releasePaseo(scope, subscriptionId),
    scope !== undefined,
    () => serverId,
  );
}

// ---------------------------------------------------------------------------
// Lifecycle hooks
// ---------------------------------------------------------------------------

// Hooks whose handlers get a request and may return its replacement.
const REQUEST_HOOKS = new Set([
  "worktree.create.before",
  "workspace.create.before",
  "agent.create.before",
  "terminal.create.before",
  "command.run.before",
]);

const HOOK_NAMES = new Set([
  "workspace.create.before",
  "workspace.create.after",
  "workspace.archive.before",
  "workspace.archive.after",
  "worktree.create.before",
  "worktree.create.after",
  "agent.create.before",
  "agent.create.after",
  "agent.open.before",
  "agent.close.after",
  "agent.archive.after",
  "agent.turn.before",
  "agent.turn.after",
  "agent.permission.before",
  "agent.permission.after",
  "agent.message.before",
  "terminal.create.before",
  "command.run.before",
  "access.admit.before",
  "access.admit.after",
  "access.session.close.after",
  "access.denied.after",
  "access.policy.before",
  "access.policy.change.after",
  "access.invitation.before",
  "access.invitation.change.after",
  "access.account.change.after",
]);
// Hooks whose handlers decide instead of replacing the input.
const DECISION_HOOKS = {
  "agent.permission.before": ["passthrough", "allow", "deny"],
  "agent.message.before": ["allow", "deny"],
  "access.policy.before": ["allow", "deny"],
  "access.invitation.before": ["allow", "deny"],
};

// What a handler leaves out stays as it was. The first handler that selects a wrap owns it, so
// a later one cannot silently drop a sandbox.
function keepOmitted(name, previous, next) {
  if (name === "workspace.create.before" || name === "agent.create.before") {
    if (next.metadata === undefined && previous.metadata !== undefined)
      next.metadata = previous.metadata;
  } else if (previous.wrap !== undefined &&
             (name === "terminal.create.before" || name === "command.run.before")) {
    if (next.wrap === undefined) next.wrap = previous.wrap;
    else if (JSON.stringify(next.wrap) !== JSON.stringify(previous.wrap))
      throw new Error(name + " hooks cannot change a wrap an earlier hook selected");
  }
  return next;
}

function parseDecision(name, raw) {
  const { type, message, ...rest } = Object(raw);
  if (
    !DECISION_HOOKS[name].includes(type) ||
    Object.keys(rest).length ||
    (message !== undefined &&
      (type !== "deny" || typeof message !== "string" || message.length > 400))
  )
    throw new Error(`Invalid ${name} decision`);
  return { type, message };
}

// The daemon only reads ISO 8601 times; plugins may use whatever `Date.parse` takes. It refuses
// the ones that are left.
function isoExpiry(decision) {
  const at = typeof decision.expiresAt === "string" ? Date.parse(decision.expiresAt) : NaN;
  return Number.isNaN(at) ? decision : { ...decision, expiresAt: new Date(at).toISOString() };
}

// What both scopes reach. The daemon resolves the paths, so here they only compare as they are.
function commonScope(own, next) {
  const within = (root, path) => path === root || path.startsWith(root.replace(/\/?$/, "/"));
  const common = {
    projectIds: (a, b) => a.filter((id) => b.includes(id)),
    workspaceIds: (a, b) => a.filter((id) => b.includes(id)),
    pathPrefixes: (a, b) => [
      ...a.filter((path) => b.some((root) => within(root, path))),
      ...b.filter((path) => a.some((root) => root !== path && within(root, path))),
    ],
  };
  const scope = { ...own, ...next };
  for (const [name, both] of Object.entries(common))
    if (own?.[name] && next[name]) scope[name] = both(own[name], next[name]);
  return scope;
}

// What the next `access.admit.before` handler of a plugin sees once one allowed `limits`. The
// daemon checks every decision and combines them.
function nextAdmission(request, limits) {
  const { permissions, scope, expiresAt, sessionMetadata } = limits;
  const next = { ...request };
  if (permissions !== undefined)
    next.permissions = request.permissions.filter((own) => permissions.includes(own));
  if (scope !== undefined) next.scope = commonScope(request.scope, scope);
  if (expiresAt !== undefined &&
      !(Date.parse(request.expiresAt) <= Date.parse(expiresAt))) next.expiresAt = expiresAt;
  if (sessionMetadata !== undefined)
    next.sessionMetadata = { ...request.sessionMetadata, ...sessionMetadata };
  return next;
}

function archiveWarnings(result) {
  if (result === undefined) return [];
  const invalid = (issue) =>
    new Error(`workspace.archive.before returned an invalid result (${issue})`);
  if (!Array.isArray(result?.warnings)) throw invalid("warnings: Expected array");
  return result.warnings.map((warning, index) => {
    const { message, code } = Object(warning);
    if (typeof message !== "string" || !message.trim())
      throw invalid(`warnings.${index}.message: Expected a message`);
    if (code !== undefined && typeof code !== "string")
      throw invalid(`warnings.${index}.code: Expected string`);
    return { message, code };
  });
}

const LEGACY_EVENTS = {
  "workspace.created": "workspace.create.after",
  "workspace.archived": "workspace.archive.after",
  "agent.created": "agent.create.after",
  "agent.closed": "agent.close.after",
  "agent.archived": "agent.archive.after",
  "agent.turn_started": "agent.turn.before",
  "agent.turn_ended": "agent.turn.after",
  "agent.permission_requested": "agent.permission.before",
  "agent.permission_resolved": "agent.permission.after",
};
const LEGACY_REQUESTS = {
  "workspace.create": "workspace.create.before",
  "agent.create": "agent.create.before",
  "agent.session_open": "agent.open.before",
};

function currentLifecycle() {
  const hooks = [...hookHandlers.entries()]
    .filter(([, set]) => set.size > 0)
    .map(([name]) => name)
    .sort();
  const manager = worktreeManager
    ? {
        create: true,
        remove: typeof worktreeManager.remove === "function",
        restore: typeof worktreeManager.restore === "function",
      }
    : null;
  return {
    hooks,
    worktree_manager: manager,
    access_authenticators: [...accessAuthenticators.keys()].sort(),
  };
}

function publishLifecycle() {
  if (!initialized) return;
  const lifecycle = currentLifecycle();
  const serialized = JSON.stringify(lifecycle);
  if (serialized === lastLifecycle) return;
  lastLifecycle = serialized;
  writeEvent({ type: "lifecycleChanged", lifecycle });
}

function addHook(name, handler) {
  if (!HOOK_NAMES.has(name)) throw new Error(`Unknown lifecycle hook: ${name}`);
  if (typeof handler !== "function") throw new Error("Invalid plugin hook handler");
  let set = hookHandlers.get(name);
  if (!set) hookHandlers.set(name, (set = new Set()));
  set.add(handler);
  publishLifecycle();
  return () => {
    const current = hookHandlers.get(name);
    if (!current?.delete(handler)) return;
    if (current.size === 0) hookHandlers.delete(name);
    publishLifecycle();
  };
}

function registerWorktreeManager(manager) {
  if (!manager || typeof manager.create !== "function")
    throw new Error("Plugin worktree manager must implement create()");
  if (manager.remove !== undefined && typeof manager.remove !== "function")
    throw new Error("Invalid remove callback for plugin worktree manager");
  if (manager.restore !== undefined && typeof manager.restore !== "function")
    throw new Error("Invalid restore callback for plugin worktree manager");
  if (worktreeManager) throw new Error("Plugin already registered a worktree manager");
  worktreeManager = manager;
  publishLifecycle();
  return () => {
    if (worktreeManager !== manager) return;
    worktreeManager = null;
    publishLifecycle();
  };
}

function registerAccessAuthenticator(authenticator) {
  const id = typeof authenticator?.id === "string" ? authenticator.id.trim() : "";
  if (!id || typeof authenticator.authenticate !== "function")
    throw new Error("Access authenticator must define an id and authenticate()");
  if (accessAuthenticators.has(id)) throw new Error(`Duplicate access authenticator: ${id}`);
  accessAuthenticators.set(id, authenticator);
  publishLifecycle();
  return () => {
    if (accessAuthenticators.get(id) !== authenticator) return;
    accessAuthenticators.delete(id);
    publishLifecycle();
  };
}

async function authenticateAccess({ authenticatorId, connection }, { paseo, signal }) {
  const authenticator = accessAuthenticators.get(authenticatorId);
  if (!authenticator) throw new Error(`Unknown access authenticator: ${authenticatorId}`);
  return isoExpiry(
    await authenticator.authenticate(structuredCloneSafe(connection), { paseo, signal }),
  );
}

// Who causes a call when the daemon names nobody.
const SYSTEM_ACCOUNT = Object.freeze({
  id: "system",
  service: true,
  label: "System",
  permissions: Object.freeze([]),
  metadata: Object.freeze({}),
});
const NO_ORIGIN = Object.freeze({});

// Who causes the next command.
let nextCaller;

// Read before the first await: the next command has a caller of its own.
function takeCaller() {
  const { account = SYSTEM_ACCOUNT, origin = NO_ORIGIN, scope } = nextCaller ?? {};
  nextCaller = undefined;
  return { paseo: scope === undefined ? paseoApi : createPaseo(scope), account, origin };
}

// Ends what a call opened and did not close.
async function disposeCall({ paseo }) {
  if (paseo !== paseoApi) await paseo.dispose();
}

function lifecycleContext(signal) {
  return { signal, ...takeCaller() };
}

// Upstream `checkArchive`. Checks only add warnings, so they run together. One failure
// fails them all and stops the others.
async function checkArchive(payload, context) {
  const failed = new AbortController();
  const signal = AbortSignal.any([context.signal, failed.signal]);
  const handlers = [...(hookHandlers.get("workspace.archive.before") ?? [])];
  const results = await Promise.allSettled(
    handlers.map(async (handler) => {
      try {
        return archiveWarnings(
          await handler(structuredCloneSafe(payload), { ...context, signal }),
        );
      } catch (error) {
        failed.abort(error);
        throw error;
      }
    }),
  );
  if (results.some((result) => result.status === "rejected")) throw failed.signal.reason;
  return { warnings: results.flatMap((result) => result.value) };
}

// What an agent.open.before handler may change. What it leaves out stays as it was, and the first
// handler that selects a wrap owns it, so a later one cannot silently drop a sandbox.
function nextOpen(previous, result) {
  const hook = "agent.open.before";
  const changeable = ["env", "tools", "mcpServers", "appendSystemPrompt", "wrap"];
  const record = (value) => value !== null && typeof value === "object" && !Array.isArray(value);
  const strings = (value) => Array.isArray(value) && value.every((item) => typeof item === "string");
  const same = (a, b) => {
    if (a === b) return true;
    if (!a || !b || typeof a !== "object" || typeof b !== "object") return false;
    if (Array.isArray(a) !== Array.isArray(b)) return false;
    const keys = (value) => Object.keys(value).filter((key) => value[key] !== undefined);
    return keys(a).length === keys(b).length && keys(a).every((key) => same(a[key], b[key]));
  };
  if (!record(result)) throw new Error("Invalid " + hook + " request");
  const { env, tools, mcpServers, appendSystemPrompt, wrap } = result;
  const valid = {
    env: record(env) && strings(Object.values(env)),
    tools: Array.isArray(tools),
    mcpServers: record(mcpServers) && Object.values(mcpServers).every(record),
    appendSystemPrompt: appendSystemPrompt === undefined || strings(appendSystemPrompt),
    wrap: wrap === undefined || (strings(wrap) && wrap.length > 0),
  };
  const invalid = changeable.find((field) => !valid[field]);
  if (invalid) throw new Error("Invalid " + hook + " request (" + invalid + ")");
  for (const field of Object.keys(previous)) {
    if (changeable.includes(field)) continue;
    if (result[field] === undefined && ["background", "metadata", "capabilities"].includes(field)) continue;
    if (!same(previous[field], result[field]))
      throw new Error(
        hook + " hooks can only change env, tools, mcpServers, appendSystemPrompt, and wrap");
  }
  if (previous.wrap !== undefined && wrap !== undefined && !same(previous.wrap, wrap))
    throw new Error(hook + " hooks cannot change a wrap an earlier hook selected");
  return {
    ...previous,
    env,
    tools,
    mcpServers,
    appendSystemPrompt: appendSystemPrompt ?? previous.appendSystemPrompt,
    wrap: previous.wrap ?? wrap,
  };
}

async function openAgent(input, context) {
  let request = { ...input, env: input.env ?? {}, mcpServers: {}, tools: [] };
  for (const handler of hookHandlers.get("agent.open.before") ?? []) {
    context.signal.throwIfAborted();
    const { tools, ...fields } = request;
    const result = await handler({ request: { ...structuredCloneSafe(fields), tools: [...tools] } }, context);
    if (result === undefined) continue;
    request = nextOpen(request, result);
  }
  context.signal.throwIfAborted();
  const definitions = new Map();
  const tools = [];
  if (input.purpose !== "history") {
    for (const tool of request.tools) {
      const { name, title, description } = tool;
      if (typeof name !== "string" || !/^[a-z][a-z0-9_]*$/.test(name) || name.length > 64)
        throw new Error(`Invalid agent tool name: ${name}`);
      if (definitions.has(name)) throw new Error(`Duplicate agent tool: ${name}`);
      definitions.set(name, tool);
      tools.push({
        name,
        title,
        description,
        inputSchema: typeof tool.input?.toJSONSchema === "function" ? tool.input.toJSONSchema() : {},
      });
    }
  }
  agentTools.set(input.agentId, definitions);
  const { env, mcpServers, appendSystemPrompt, wrap } = request;
  return { tools, env, mcpServers, appendSystemPrompt, wrap };
}

async function callAgentTool({ agent, name, input }, context) {
  try {
    const tool = agentTools.get(agent.id)?.get(name);
    if (!tool) throw new Error(`Agent tool not attached: ${name}`);
    const parsed = await tool.input.parseAsync(input);
    context.signal.throwIfAborted();
    const result = await tool.execute(parsed, context);
    context.signal.throwIfAborted();
    return {
      ...(result?.text !== undefined ? { text: result.text } : {}),
      ...(result?.structuredContent !== undefined ? { structuredContent: result.structuredContent } : {}),
      ...(result?.isError !== undefined ? { isError: result.isError } : {}),
    };
  } catch (error) {
    return { isError: true, text: errorMessage(error) };
  }
}

async function invokeLifecycle(requestId, name, payload) {
  const controller = new AbortController();
  pendingLifecycle.set(requestId, { controller, name });
  const context = lifecycleContext(controller.signal);
  try {
    let result;
    if (name === undefined) {
      pendingLifecycle.get(requestId)?.controller.abort(payload);
      return;
    }
    if (name === "tools.detach") {
      agentTools.delete(payload.agentId);
      for (const call of pendingAgentToolCalls.values()) {
        if (call.agentId === payload.agentId) call.controller.abort();
      }
      result = undefined;
    } else if (name === "agent.open.before") {
      result = await openAgent(payload, context);
    } else if (name === "access.authenticate") {
      result = await authenticateAccess(payload, context);
    } else if (name === "tool.call") {
      result = await callAgentTool(payload, {
        ...context,
        agent: payload.agent,
        notifications,
      });
    } else if (name === "worktree.create" || name === "worktree.remove" || name === "worktree.restore") {
      const manager = worktreeManager;
      const method = name.slice("worktree.".length);
      result = await manager?.[method]?.(payload, context);
    } else if (name === "workspace.archive.before") {
      result = await checkArchive(payload, context);
    } else if (name === "access.admit.before") {
      result = [];
      let { request } = payload;
      for (const handler of [...(hookHandlers.get(name) ?? [])]) {
        controller.signal.throwIfAborted();
        const raw = await handler({ request: structuredCloneSafe(request) }, context);
        if (raw === undefined || raw === null) continue;
        result.push(isoExpiry(raw));
        if (raw.type !== "allow") break;
        request = nextAdmission(request, raw);
      }
    } else if (Object.hasOwn(DECISION_HOOKS, name)) {
      result = [];
      for (const handler of [...(hookHandlers.get(name) ?? [])]) {
        controller.signal.throwIfAborted();
        const raw = await handler(structuredCloneSafe(payload), context);
        if (raw !== undefined && raw !== null) result.push(parseDecision(name, raw));
      }
    } else if (HOOK_NAMES.has(name)) {
      const handlersForName = [...(hookHandlers.get(name) ?? [])];
      if (REQUEST_HOOKS.has(name)) {
        let current = structuredCloneSafe(payload);
        let replaced = false;
        for (const handler of handlersForName) {
          controller.signal.throwIfAborted();
          const next = await handler({ request: structuredCloneSafe(current) }, context);
          if (next === undefined) continue;
          if (next === null || typeof next !== "object" || Array.isArray(next))
            throw new Error(`Invalid ${name} request`);
          current = keepOmitted(name, current, structuredCloneSafe(next));
          replaced = true;
        }
        result = replaced ? current : undefined;
      } else {
        for (const handler of handlersForName) {
          controller.signal.throwIfAborted();
          await handler(structuredCloneSafe(payload), context);
        }
        result = undefined;
      }
    } else {
      throw new Error(`Unsupported lifecycle target: ${name}`);
    }
    pendingLifecycle.delete(requestId);
    if (controller.signal.aborted && result === undefined) {
      writeEvent({ type: "lifecycleResult", request_id: requestId, ok: null });
    } else {
      writeEvent({ type: "lifecycleResult", request_id: requestId, ok: result ?? null });
    }
  } catch (error) {
    pendingLifecycle.delete(requestId);
    if (controller.signal.aborted) {
      writeEvent({ type: "lifecycleResult", request_id: requestId, ok: null });
    } else {
      writeEvent({ type: "lifecycleResult", request_id: requestId, error: errorMessage(error) });
    }
  }
}

// ---------------------------------------------------------------------------
// Server contribution context
// ---------------------------------------------------------------------------

function parseSettingsEnvelope(raw) {
  const envelope = JSON.parse(raw);
  if (!envelope || typeof envelope !== "object" || Array.isArray(envelope))
    throw new Error("Invalid settings envelope");
  if (!Number.isSafeInteger(envelope.version) || envelope.version <= 0)
    throw new Error("Invalid settings version");
  if (!Object.hasOwn(envelope, "values")) throw new Error("Invalid settings values");
  return envelope;
}

// Upstream `z.json().parse`: what a schema transform returns must survive storage.
function requireJson(value) {
  if (value === null || typeof value === "string" || typeof value === "boolean") return;
  if (typeof value === "number" && Number.isFinite(value)) return;
  if (Array.isArray(value)) return value.forEach(requireJson);
  if (typeof value === "object") {
    const prototype = Object.getPrototypeOf(value);
    if (prototype === null || Object.getPrototypeOf(prototype) === null) {
      Object.values(value).forEach(requireJson);
      return;
    }
  }
  throw new Error("Invalid input");
}

// Mirrors upstream PluginSettingsStore; `root` is the daemon-provided
// <paseo_home>/plugin-settings/<pluginId>.
function createSettingsStore(root) {
  const changed = (settingsId) => writeEvent({ type: "settings.changed", settings_id: settingsId });
  const definitions = new Map();
  let queue = Promise.resolve();
  const serial = (work) => {
    const next = queue.then(work, work);
    queue = next.then(() => undefined, () => undefined);
    return next;
  };
  const revisionOf = (raw) => crypto.createHash("sha256").update(raw).digest("hex");
  const readStored = async (id) => {
    try {
      const raw = await fsp.readFile(path.join(root, `${id}.json`), "utf8");
      return { raw, revision: revisionOf(raw) };
    } catch (error) {
      if (error?.code === "ENOENT") return { raw: null, revision: "missing" };
      throw error;
    }
  };
  const persist = async (definition, values) => {
    await fsp.mkdir(root, { recursive: true });
    const raw = JSON.stringify({ version: definition.version, values });
    const target = path.join(root, `${definition.id}.json`);
    const temp = `${target}.${crypto.randomUUID()}.tmp`;
    try {
      await fsp.writeFile(temp, raw, { mode: 0o600 });
      await fsp.rename(temp, target);
    } finally {
      await fsp.rm(temp, { force: true }).catch(() => {});
    }
    return revisionOf(raw);
  };
  return {
    register(definition) {
      if (!definition || typeof definition.id !== "string" || !/^[a-z][a-z0-9_-]*$/.test(definition.id))
        throw new Error("Invalid settings ID");
      if (definition.scope !== "host" && definition.scope !== "device")
        throw new Error("Invalid settings scope");
      if (!Number.isSafeInteger(definition.version) || definition.version < 1)
        throw new Error("Invalid settings version");
      if (definition.scope !== "host")
        throw new Error("Device settings belong to the client");
      if (definitions.has(definition.id)) throw new Error(`Duplicate settings: ${definition.id}`);
      definitions.set(definition.id, definition);
      const listeners = new Set();
      const notify = (state) => {
        for (const listener of listeners) {
          try {
            Promise.resolve(listener(structuredCloneSafe(state))).catch((error) =>
              console.error(`Plugin settings subscriber failed for ${definition.id}`, error),
            );
          } catch (error) {
            console.error(`Plugin settings subscriber failed for ${definition.id}`, error);
          }
        }
      };
      const read = () =>
        serial(async () => {
          const stored = await readStored(definition.id);
          try {
            let values = {};
            let version = definition.version;
            if (stored.raw !== null) {
              const envelope = parseSettingsEnvelope(stored.raw);
              version = envelope.version;
              values = envelope.values ?? {};
            }
            if (version > definition.version)
              throw new Error("Settings were saved by a newer plugin version");
            if (version < definition.version) {
              if (typeof definition.migrate !== "function")
                throw new Error(`Settings version ${version} requires a migration`);
              values = await definition.migrate(values, version);
            }
            const parsed = await definition.schema.parseAsync(values);
            requireJson(parsed);
            let revision = stored.revision;
            if (version !== definition.version) {
              revision = await persist(definition, parsed);
              notify({ status: "ready", revision, values: parsed });
              changed(definition.id);
            }
            return { status: "ready", revision, values: parsed };
          } catch (error) {
            return { status: "invalid", revision: stored.revision, error: errorMessage(error) };
          }
        });
      const write = (input, intent = "save") =>
        serial(async () => {
          const stored = await readStored(definition.id);
          if (stored.revision !== input.revision)
            return { status: "conflict", error: "Settings changed on another client. Reload before saving again." };
          let parsed;
          try {
            if (intent === "save" && stored.raw !== null) {
              const envelope = parseSettingsEnvelope(stored.raw);
              if (envelope.version !== definition.version)
                throw new Error("Reload or reset settings before saving a different schema version");
            }
            parsed = await definition.schema.parseAsync(input.values);
            requireJson(parsed);
          } catch (error) {
            return { status: "invalid", error: errorMessage(error) };
          }
          const revision = await persist(definition, parsed);
          notify({ status: "ready", revision, values: parsed });
          changed(definition.id);
          return { status: "saved", revision, values: parsed };
        });
      const rpc = settingsRpc(definition.id);
      handlers.set(rpc.read.name, {
        contract: rpc.read,
        handler: () => read(),
      });
      handlers.set(rpc.write.name, {
        contract: rpc.write,
        handler: (input) => write(input, "save"),
      });
      handlers.set(rpc.reset.name, {
        contract: rpc.reset,
        handler: (input) => write({ revision: input.revision, values: {} }, "reset"),
      });
      return {
        read,
        subscribe(listener) {
          listeners.add(listener);
          return () => listeners.delete(listener);
        },
      };
    },
  };
}

let settingsStore = null;

function validateProviderInstallation(id, installation) {
  if (installation === undefined) return;
  for (const url of [installation.installUrl, installation.updateUrl]) {
    if (url !== undefined && (typeof url !== "string" || !/^https?:\/\//.test(url)))
      throw new Error(`Plugin provider ${id} installation links must be http(s) URLs`);
  }
  if (installation.inspect !== undefined && typeof installation.inspect !== "function")
    throw new Error(`Invalid installation inspect callback for plugin provider ${id}`);
  if (installation.checkForUpdates !== undefined && typeof installation.checkForUpdates !== "function")
    throw new Error(`Invalid installation checkForUpdates callback for plugin provider ${id}`);
  if (installation.update !== undefined && typeof installation.update !== "function")
    throw new Error(`Invalid installation update callback for plugin provider ${id}`);
}

/** The operation the daemon calls for each instance hook. */
const INSTANCE_HOOK_OPERATIONS = {
  resolveInstance: "resolve",
  prepareInstance: "prepare",
  cleanupInstance: "cleanup",
  signInCommand: "sign_in_command",
};
const INSTANCE_HOOKS = Object.keys(INSTANCE_HOOK_OPERATIONS);

/** The fields cross to the daemon as data, so each must be a plain, known field descriptor. */
function validateProviderInstance(id, { instance, command }) {
  if (instance === undefined) return;
  // connect() receives the instance's env, unset keys and args only through the launch command.
  if (command === undefined)
    throw new Error(`Plugin provider ${id} declares instance hooks and so requires a command`);
  const settings = instance.instanceSettings;
  if (settings !== undefined) {
    if (typeof settings.schema?.safeParse !== "function")
      throw new Error(`Plugin provider ${id} instanceSettings requires a schema`);
    const fields = ProviderConfigFieldsSchema.safeParse(JSON.parse(JSON.stringify(settings.fields ?? null)));
    if (!fields.success)
      throw new Error(`Invalid instanceSettings fields for plugin provider ${id}: ${fields.error.message}`);
  }
  for (const hook of INSTANCE_HOOKS) {
    if (instance[hook] !== undefined && typeof instance[hook] !== "function")
      throw new Error(`Invalid ${hook} callback for plugin provider ${id}`);
  }
}

function instanceMetadata(instance) {
  const settings = instance.instanceSettings;
  return {
    ...(settings ? { fields: settings.fields } : {}),
    operations: [
      // The schema lives here, so a provider with settings is also asked to validate them here.
      ...(settings ? ["context"] : []),
      ...INSTANCE_HOOKS.filter((hook) => instance[hook]).map((hook) => INSTANCE_HOOK_OPERATIONS[hook]),
    ],
  };
}

/** The settings the schema accepts, and the secrets of the fields that are visible under them. */
function instanceContext(instance, { settings, stored }) {
  const declared = instance.instanceSettings;
  const parsed = declared ? declared.schema.safeParse(settings) : { success: true, data: settings };
  if (!parsed.success) return { invalid: parsed.error.message };
  const fields = declared?.fields ?? [];
  const values = Object.assign(
    Object.create(null),
    Object.fromEntries(fields.flatMap((field) => (field.default !== undefined ? [[field.key, field.default]] : []))),
    parsed.data,
  );
  const visible = fields.filter(({ visibleWhen }) => {
    if (!visibleWhen) return true;
    const { key, equals } = visibleWhen;
    return Array.isArray(equals) ? equals.includes(values[key]) : equals === values[key];
  });
  const secrets = visible
    .filter(({ type, key }) => type === "secret" && Object.hasOwn(stored, key) && stored[key] !== "")
    .map(({ key }) => [key, stored[key]]);
  return { settings: parsed.data, secrets: Object.fromEntries(secrets) };
}

async function runProviderInstanceHook(providerId, request) {
  const instance = providers.get(providerId)?.instance;
  if (!instance) throw new Error(`Provider has no instance hooks: ${providerId}`);
  const { context, resolved } = request;
  switch (request.operation) {
    case "context":
      return instanceContext(instance, request.input);
    case "resolve":
      return await instance.resolveInstance?.(context);
    case "prepare":
      await instance.prepareInstance?.(context);
      return null;
    case "cleanup":
      await instance.cleanupInstance?.(context, resolved);
      return null;
    case "sign_in_command":
      return await instance.signInCommand?.(context, resolved);
    default:
      throw new Error(`Unknown instance operation: ${request.operation}`);
  }
}

function registerProvider(provider) {
  const id = typeof provider?.id === "string" ? provider.id.trim() : "";
  if (!PROVIDER_ID.test(id)) throw new Error(`Invalid plugin provider ID: ${provider?.id}`);
  if (typeof provider.label !== "string" || !provider.label.trim())
    throw new Error(`Plugin provider ${id} requires a label`);
  if (typeof provider.connect !== "function")
    throw new Error(`Plugin provider ${id} must implement connect()`);
  if (provider.docsUrl !== undefined && (typeof provider.docsUrl !== "string" || !/^https?:\/\//.test(provider.docsUrl)))
    throw new Error(`Plugin provider ${id} docsUrl must be an http(s) URL`);
  validateProviderInstallation(id, provider.installation);
  validateProviderInstance(id, provider);
  if (providers.has(id)) throw new Error(`Duplicate plugin provider ID: ${id}`);
  providers.set(id, { ...provider, id });
}

function registerUsageSource(source) {
  const id = typeof source?.id === "string" ? source.id.trim() : "";
  if (
    !PROVIDER_ID.test(id) ||
    typeof source.label !== "string" ||
    !source.label.trim() ||
    typeof source.fetch !== "function" ||
    typeof source.discover !== "function" ||
    typeof source.input?.parseAsync !== "function"
  )
    throw new Error(`Invalid usage source: ${source?.id}`);
  if (usageSources.has(id)) throw new Error(`Duplicate usage source: ${id}`);
  usageSources.set(id, { ...source, id });
}

class AuthenticationError extends Error {
  constructor(message) {
    super(message);
    this.name = "AuthenticationError";
  }
}

function registerAuthenticationSource(source) {
  const text = (value) => typeof value === "string" && value.length > 0;
  const id = source?.id;
  if (!text(id) || !text(source.label) || source.label.length > 256)
    throw new Error(`Invalid authentication source: ${id}`);
  if ((source.credential === undefined) !== (source.acquire === undefined))
    throw new Error("Authentication source must define both credential and acquire, or neither");
  if (
    source.credential !== undefined &&
    (!text(source.credential?.id) ||
      typeof source.credential.schema?.parseAsync !== "function" ||
      typeof source.acquire !== "function")
  )
    throw new Error("Invalid authentication source credential or acquire handler");
  if (
    ![source.status, source.authenticate, source.disconnect].every((fn) => typeof fn === "function") ||
    (source.revoke !== undefined && typeof source.revoke !== "function") ||
    (source.icon !== undefined && typeof source.icon !== "string") ||
    !Array.isArray(source.methods) ||
    source.methods.length === 0 ||
    !source.methods.every((method) => text(method?.id) && text(method.label))
  )
    throw new Error(`Invalid authentication source: ${id}`);
  if (new Set(source.methods.map((method) => method.id)).size !== source.methods.length)
    throw new Error("Duplicate authentication method");
  if (source.credentialBindingKey !== undefined && !text(source.credentialBindingKey))
    throw new Error("Authentication source credentialBindingKey must not be empty");
  if (authenticationSources.has(id)) throw new Error(`Duplicate authentication source: ${id}`);
  authenticationSources.set(id, {
    source,
    metadata: {
      id,
      label: source.label,
      ...(source.icon !== undefined ? { icon: source.icon } : {}),
      ...(source.credential ? { credentialType: source.credential.id } : {}),
      methods: source.methods.map(({ id, label }) => ({ id, label })),
      supportsRevoke: source.revoke !== undefined,
      ...(source.credentialBindingKey !== undefined
        ? { credentialBindingKey: source.credentialBindingKey }
        : {}),
    },
  });
  return {
    changed() {
      authenticationRequest("changed", { sourceId: id }).catch(() => {});
    },
  };
}

async function authenticationRequest(operation, input, signal) {
  if (stopping) throw new Error("Authentication worker stopped");
  signal?.throwIfAborted();
  const requestId = nextHostRequest++;
  let abort;
  try {
    return await new Promise((resolve, reject) => {
      pendingHostRequests.set(requestId, { resolve, reject });
      writeEvent({ type: "authRequest", request_id: requestId, operation, input });
      abort = () => {
        pendingHostRequests.delete(requestId);
        writeEvent({ type: "authAbort", request_id: requestId });
        reject(new Error("Authentication request aborted"));
      };
      signal?.addEventListener("abort", abort, { once: true });
    });
  } finally {
    signal?.removeEventListener("abort", abort);
  }
}

const authentication = {
  async acquire({ sourceId, credential, forceRefresh = false, signal }) {
    const input = { sourceId, credentialType: credential.id, forceRefresh };
    const result = await authenticationRequest("acquire", input, signal);
    if (result.status !== "available") return result;
    try {
      return { ...result, value: await credential.schema.parseAsync(result.value) };
    } catch {
      throw new Error("Credential schema mismatch");
    }
  },
  onChanged(sourceId, listener) {
    let listeners = authenticationListeners.get(sourceId);
    if (!listeners) authenticationListeners.set(sourceId, (listeners = new Set()));
    listeners.add(listener);
    return () => listeners.delete(listener);
  },
};

// The running calls of the daemon by request id, and those that sign in by attempt id.
const authenticationCalls = new Map();
const authenticationAttempts = new Map();
const authenticationWrites = new Set();

async function runAuthenticationSource(source, operation, input, controller) {
  const { signal } = controller;
  if (operation === "status") return source.status({ signal });
  if (operation === "acquire") {
    const result = await source.acquire({ signal, forceRefresh: input.forceRefresh });
    if (result.status !== "available") return result;
    try {
      const value = await source.credential.schema.parseAsync(result.value);
      if (value === undefined || validateJsonTransport(value) !== value) throw new Error("Not JSON");
      return { ...result, value };
    } catch {
      throw new Error("Credential schema mismatch");
    }
  }
  if (operation === "disconnect" || operation === "revoke") {
    if (operation === "revoke" && !source.revoke) throw new Error("Revocation unavailable");
    await source[operation]({ signal });
    return null;
  }
  const { attemptId, methodId, isLocalClient } = input;
  let committed = false;
  const flow = {
    signal,
    isLocalClient,
    publish(step) {
      signal.throwIfAborted();
      authenticationRequest("publish", { attemptId, step }, signal).catch(() => controller.abort());
    },
    async requestInput(step) {
      return authenticationRequest("input", { attemptId, step }, signal);
    },
    async commit(save) {
      await authenticationRequest("commit", { attemptId }, signal);
      // The daemon admitted the save; an abort does not stop it anymore.
      await save();
      await authenticationRequest("saved", { attemptId });
      committed = true;
    },
  };
  try {
    await source.authenticate(methodId, flow);
    if (!committed) throw new Error("Authentication did not save");
    return null;
  } catch (error) {
    // Only what the plugin wrote for the person leaves it.
    if (error instanceof AuthenticationError) return { failure: error.message };
    throw error;
  }
}

async function handleAuthenticationCall({ request_id: requestId, source_id: sourceId, operation, input }) {
  const controller = new AbortController();
  authenticationCalls.set(requestId, controller);
  if (operation === "authenticate") authenticationAttempts.set(input.attemptId, controller);
  try {
    const registered = authenticationSources.get(sourceId);
    if (stopping || !registered) throw new Error("Authentication source unavailable");
    sendResult(requestId, await runAuthenticationSource(registered.source, operation, input, controller));
  } catch {
    const message = "Authentication source operation failed";
    sendRpcError(requestId, hostError("rpcHandler", { method: "auth.call", message }));
  } finally {
    authenticationCalls.delete(requestId);
    if (operation === "authenticate") authenticationAttempts.delete(input.attemptId);
  }
}

/** Lets the plugin finish what it writes. */
async function stopAuthentication() {
  for (const controller of authenticationCalls.values()) controller.abort();
  authenticationListeners.clear();
  await Promise.allSettled(authenticationWrites);
}

function registerTunnelProvider(provider) {
  const id = typeof provider?.id === "string" ? provider.id.trim() : "";
  if (!PROVIDER_ID.test(id)) throw new Error(`Invalid tunnel provider ID: ${provider?.id}`);
  if (typeof provider.label !== "string" || !provider.label.trim())
    throw new Error(`Tunnel provider ${id} requires a label`);
  if (typeof provider.status !== "function" || typeof provider.open !== "function")
    throw new Error(`Invalid tunnel provider: ${id}`);
  if (tunnelProviders.has(id)) throw new Error(`Duplicate tunnel provider ID: ${id}`);
  tunnelProviders.set(id, { ...provider, id });
  writeEvent({
    type: "tunnelProvidersChanged",
    tunnel_providers: [...tunnelProviders.values()].sort((a, b) => a.id.localeCompare(b.id)).map((p) => ({
      id: p.id,
      label: p.label,
      ...(p.description !== undefined ? { description: p.description } : {}),
      ...(p.docsUrl !== undefined ? { docs_url: p.docsUrl } : {}),
    })),
  });
  return () => {
    if (tunnelProviders.get(id) !== provider) return;
    tunnelProviders.delete(id);
    writeEvent({
      type: "tunnelProvidersChanged",
      tunnel_providers: [...tunnelProviders.values()].sort((a, b) => a.id.localeCompare(b.id)).map((p) => ({
        id: p.id,
        label: p.label,
        ...(p.description !== undefined ? { description: p.description } : {}),
        ...(p.docsUrl !== undefined ? { docs_url: p.docsUrl } : {}),
      })),
    });
  };
}

function providerMetadata(provider) {
  const installation = provider.installation
    ? {
        ...(provider.installation.installUrl !== undefined
          ? { install_url: provider.installation.installUrl }
          : {}),
        ...(provider.installation.updateUrl !== undefined
          ? { update_url: provider.installation.updateUrl }
          : {}),
        has_inspect: provider.installation.inspect !== undefined,
        has_check_for_updates: provider.installation.checkForUpdates !== undefined,
        has_update: provider.installation.update !== undefined,
      }
    : null;
  return {
    id: provider.id,
    label: provider.label,
    ...(provider.description !== undefined ? { description: provider.description } : {}),
    ...(provider.icon !== undefined ? { icon: provider.icon } : {}),
    ...(provider.docsUrl !== undefined ? { docs_url: provider.docsUrl } : {}),
    ...(provider.requiresConfiguration !== undefined
      ? { requires_configuration: provider.requiresConfiguration }
      : {}),
    ...(provider.catalogRefresh !== undefined ? { catalog_refresh: provider.catalogRefresh } : {}),
    has_catalog_cache_key: provider.getCatalogCacheKey !== undefined,
    has_status: provider.status !== undefined,
    ...(installation ? { installation } : {}),
    ...(provider.command !== undefined ? { command: provider.command } : {}),
    ...(provider.launchWrap !== undefined ? { launch_wrap: provider.launchWrap } : {}),
    ...(provider.authentication !== undefined ? { authentication: provider.authentication } : {}),
    ...(provider.instance ? { instance: instanceMetadata(provider.instance) } : {}),
  };
}

function usageSourceMetadata(source) {
  return {
    id: source.id,
    label: source.label,
    ...(source.provider !== undefined ? { provider: source.provider } : {}),
    ...(source.providers !== undefined ? { providers: source.providers } : {}),
    ...(source.locatorEnvKeys !== undefined ? { locator_env_keys: source.locatorEnvKeys } : {}),
    ...(source.icon !== undefined ? { icon: source.icon } : {}),
    ...(source.refresh !== undefined ? { refresh: source.refresh } : {}),
    ...(source.cacheTtlMs !== undefined ? { cache_ttl_ms: source.cacheTtlMs } : {}),
  };
}

const notifications = {
  send(input) {
    return daemonRequest((requestId) => ({
      type: "notificationSend",
      request_id: requestId,
      input,
    }));
  },
};

function createServerContext() {
  const server = {
    handle(contract, handler) {
      if (!contract || typeof contract !== "object") throw new Error("server.handle expects an RPC contract object");
      const name = typeof contract.name === "string" ? contract.name.trim() : "";
      if (!RPC_NAME.test(name)) throw new Error(`Invalid plugin RPC method: ${contract.name}`);
      if (handlers.has(name) || subscriptions.has(name))
        throw new Error(`Duplicate plugin RPC method: ${name}`);
      if (typeof handler !== "function")
        throw new Error(`Plugin ${"event" in contract ? "subscription" : "RPC"} ${name} must provide a handler`);
      const kind = "event" in contract ? "subscription" : "RPC method";
      const permissions = contractPermissions(kind, name, contract.permissions);
      const registered = { contract: { ...contract, name }, permissions, handler };
      ("event" in contract ? subscriptions : handlers).set(name, registered);
    },
    subscribe(contract, handler) {
      server.handle(contract, handler);
    },
    registerProvider,
    registerUsageSource,
    registerTunnelProvider,
    registerAuthenticationSource,
    authentication,
    registerWorktreeManager,
    registerAccessAuthenticator,
    registerSettings(definition) {
      if (!settingsStore) throw new Error("Plugin settings storage is unavailable");
      return settingsStore.register(definition);
    },
    addHook,
    on(name, handler) {
      if (!Object.prototype.hasOwnProperty.call(LEGACY_EVENTS, name))
        throw new Error(`Unknown lifecycle event: ${name}`);
      return addHook(LEGACY_EVENTS[name], handler);
    },
    before(name, handler) {
      if (!Object.prototype.hasOwnProperty.call(LEGACY_REQUESTS, name))
        throw new Error(`Unknown before hook: ${name}`);
      return addHook(LEGACY_REQUESTS[name], (input, context) => handler(input, context));
    },
    notifications,
  };
  return server;
}

// ---------------------------------------------------------------------------
// SDK host modules
// ---------------------------------------------------------------------------

function isHttpUrl(value) {
  try {
    const parsed = new URL(value);
    return parsed.protocol === "http:" || parsed.protocol === "https:";
  } catch {
    return false;
  }
}

function findSvgIconProblem(svg) {
  if (typeof svg !== "string") return "Icon must be a string";
  if (Buffer.byteLength(svg, "utf8") > 64 * 1024) return "Icon is too large";
  if (!/^\s*<svg[\s>]/i.test(svg)) return "Icon must be an SVG element";
  if (/<script\b/i.test(svg)) return "Icon must not contain scripts";
  if (/\son\w+\s*=/i.test(svg)) return "Icon must not contain event handlers";
  return null;
}

const DAEMON_PERMISSIONS = [
  "daemon.read",
  "daemon.manage",
  "tunnel.manage",
  "access.manage",
  "workspace.read",
  "workspace.write",
  "workspace.manage",
  "automation.manage",
  "hub.execute",
];

/** The permissions a contract names, or the default. */
function contractPermissions(kind, name, permissions) {
  if (permissions === undefined) return ["daemon.manage"];
  const list = Array.isArray(permissions) ? permissions : [permissions];
  if (list.length === 0)
    throw new Error(`Invalid plugin ${kind} permissions for ${name}: expected at least one permission`);
  for (const permission of list) {
    if (!DAEMON_PERMISSIONS.includes(permission))
      throw new Error(`Invalid plugin ${kind} permission for ${name}: ${String(permission)}`);
  }
  return [...new Set(list)];
}

function defineContract(kind, definition) {
  if (!definition || typeof definition !== "object") throw new Error("defineRpc expects a definition object");
  const name = typeof definition.name === "string" ? definition.name.trim() : "";
  if (!RPC_NAME.test(name)) throw new Error(`Invalid plugin ${kind}: ${definition.name}`);
  contractPermissions(kind, name, definition.permissions);
  return { ...definition, name };
}

function defineRpc(definition) {
  return defineContract("RPC method", definition);
}

function defineSubscription(definition) {
  return defineContract("subscription", definition);
}

function defineSettings(definition) {
  if (!definition || typeof definition !== "object") throw new Error("Invalid settings definition");
  if (typeof definition.id !== "string" || !/^[a-z][a-z0-9_-]*$/.test(definition.id))
    throw new Error("Invalid settings ID");
  if (definition.scope !== "host" && definition.scope !== "device")
    throw new Error("Invalid settings scope");
  if (!Number.isSafeInteger(definition.version) || definition.version < 1)
    throw new Error("Invalid settings version");
  return definition;
}

function settingsRpc(id) {
  const SettingsReadResultSchema = z.discriminatedUnion("status", [
    z.object({ status: z.literal("ready"), revision: z.string(), values: z.json() }),
    z.object({ status: z.literal("invalid"), revision: z.string(), error: z.string() }),
  ]);
  const SettingsWriteResultSchema = z.discriminatedUnion("status", [
    z.object({ status: z.literal("saved"), revision: z.string(), values: z.json() }),
    z.object({ status: z.literal("conflict"), error: z.string() }),
    z.object({ status: z.literal("invalid"), error: z.string() }),
  ]);
  return {
    read: defineRpc({
      name: `settings.${id}.read`,
      input: z.object({}),
      output: SettingsReadResultSchema,
    }),
    write: defineRpc({
      name: `settings.${id}.write`,
      input: z.object({ revision: z.string(), values: z.json() }),
      output: SettingsWriteResultSchema,
    }),
    reset: defineRpc({
      name: `settings.${id}.reset`,
      input: z.object({ revision: z.string() }),
      output: SettingsWriteResultSchema,
    }),
  };
}

function spawnProcess(command, args = [], options = {}) {
  const { wrap, ...spawnOptions } = options ?? {};
  const env = options?.env ?? process.env;
  if (wrap)
    return childProcess.spawn(wrap[0], [...wrap.slice(1), command, ...args], {
      ...spawnOptions,
      env,
      windowsHide: true,
    });
  return childProcess.spawn(command, args, {
    ...spawnOptions,
    env,
    windowsHide: true,
  });
}

function execCommand(command, args = [], options = {}) {
  const { env, cwd, encoding, killSignal, timeout, maxBuffer, shell, signal } = options ?? {};
  return new Promise((resolve, reject) => {
    childProcess.execFile(
      command,
      args,
      {
        cwd,
        env: env ?? process.env,
        encoding: encoding ?? "utf8",
        killSignal,
        timeout,
        maxBuffer,
        shell,
        signal,
        windowsHide: true,
      },
      (error, stdout, stderr) => {
        if (error) {
          error.stdout = stdout;
          error.stderr = stderr;
          reject(error);
          return;
        }
        resolve({ stdout, stderr });
      },
    );
  });
}

async function terminateProcess(child, signal = "SIGKILL") {
  if (!child || child.exitCode !== null || child.signalCode !== null) return;
  if (process.platform !== "win32") {
    try {
      child.kill(signal);
    } catch {}
    return;
  }
  if (child.pid === undefined) return;
  try {
    await execCommand("taskkill.exe", ["/PID", String(child.pid), "/T", "/F"], { shell: false, timeout: 5000 });
  } catch {}
}

function defineAgentTool(tool) {
  if (!tool || typeof tool.name !== "string" || !/^[a-z][a-z0-9_]*$/.test(tool.name) || tool.name.length > 64)
    throw new Error(`Invalid agent tool name: ${tool?.name}`);
  return tool;
}

const PROVIDER_PROTOCOL_VERSION = 1;
const PROVIDER_CAPABILITIES = [
  "prompt.message",
  "prompt.command",
  "prompt.image",
  "prompt.output_schema",
  "prompt.steer",
  "session.can_stop_runtime",
  "session.archive",
  "session.configure",
  "session.launch_wrap",
  "session.list",
  "session.metrics",
  "session.persistence",
  "session.revert.both",
  "session.revert.conversation",
  "session.revert.files",
  "session.subsession",
  "session.unarchive",
  "permission",
  "permission.tool_policy",
  "request.cancel",
  "timeline.plugin",
];

function isProviderCapability(capability) {
  return PROVIDER_CAPABILITIES.includes(capability);
}

function negotiateProviderCapabilities(offered, supported) {
  const known = new Set(PROVIDER_CAPABILITIES);
  const supportedSet = new Set(supported.filter((capability) => known.has(capability)));
  return offered.filter(
    (capability, index) =>
      isProviderCapability(capability) &&
      supportedSet.has(capability) &&
      offered.indexOf(capability) === index,
  );
}

function requiredPromptCapabilities(prompt) {
  const capabilities = [];
  if (prompt.delivery === "steer") capabilities.push("prompt.steer");
  if (prompt.input?.type === "command") capabilities.push("prompt.command");
  else {
    capabilities.push("prompt.message");
    if (prompt.input?.content?.some?.((part) => part.type === "image")) capabilities.push("prompt.image");
  }
  if (prompt.outputSchema !== undefined) capabilities.push("prompt.output_schema");
  return capabilities;
}

function requiredProviderCapabilities(input) {
  switch (input?.type) {
    case "session.can_stop_runtime":
      return ["session.can_stop_runtime"];
    case "request.cancel":
      return ["request.cancel"];
    case "catalog":
    case "session.interrupt":
    case "session.close":
      return [];
    case "sessions":
      return ["session.list"];
    case "session.open": {
      const capabilities = [];
      if (input.persistence) capabilities.push("session.persistence");
      if (input.config?.toolPolicy) capabilities.push("permission.tool_policy");
      if (input.config?.wrap) capabilities.push("session.launch_wrap");
      return capabilities;
    }
    case "session.prompt":
      return requiredPromptCapabilities(input.prompt ?? {});
    case "session.permission":
      return ["permission"];
    case "session.configure":
      return ["session.configure"];
    case "session.revert":
      return [`session.revert.${input.scope}`];
    case "session.archive":
      return ["session.archive"];
    case "session.unarchive":
      return ["session.unarchive"];
    default:
      return [];
  }
}

function requireProviderCapabilities(capabilities, input) {
  for (const capability of requiredProviderCapabilities(input)) {
    if (!capabilities.includes(capability)) throw new Error(`Provider does not support ${capability}`);
  }
}

const ProviderCatalogRefreshModeSchema = z.enum(["background", "on_demand"]);
const ProviderClientInfoSchema = z.object({
  name: z.string().min(1),
  title: z.string().min(1).optional(),
  version: z.string().min(1),
});
const ProviderUpdateReportSchema = z.object({
  type: z.enum(["stdout", "stderr", "message"]),
  text: z.string(),
});
const ProviderUpdateResultSchema = z.discriminatedUnion("status", [
  z.object({ status: z.literal("succeeded"), message: z.string().optional() }),
  z.object({ status: z.literal("failed"), message: z.string() }),
]);
const ProviderInspectionSchema = z.discriminatedUnion("status", [
  z.object({ status: z.literal("installed"), version: z.string().optional() }),
  z.object({ status: z.literal("not_installed") }),
]);
const ProviderUpdateCheckSchema = z.discriminatedUnion("status", [
  z.object({ status: z.literal("current") }),
  z.object({ status: z.literal("available"), versions: z.array(z.string()).optional(), message: z.string().optional() }),
  z.object({ status: z.literal("unknown"), message: z.string().optional() }),
]);
const ProviderLaunchSchema = z.object({
  command: z.string().min(1),
  args: z.array(z.string()),
  env: z.record(z.string(), z.string()),
});
const ProviderStatusSchema = z.discriminatedUnion("available", [
  z.object({ available: z.literal(true), diagnostic: z.string().optional() }),
  z.object({ available: z.literal(false), diagnostic: z.string().min(1) }),
]);
const ProviderConfigFieldBase = {
  key: z.string().min(1),
  label: z.string(),
  description: z.string().optional(),
  visibleWhen: z.object({ key: z.string(), equals: z.any() }).optional(),
};
const ProviderTextFieldBase = {
  ...ProviderConfigFieldBase,
  placeholder: z.string().optional(),
  required: z.boolean().optional(),
};
const ProviderConfigFieldsSchema = z.array(
  z.discriminatedUnion("type", [
    z.object({ ...ProviderTextFieldBase, type: z.literal("text") }),
    z.object({ ...ProviderTextFieldBase, type: z.literal("secret") }),
    z.object({ ...ProviderConfigFieldBase, type: z.literal("toggle"), default: z.boolean().optional() }),
    z.object({
      ...ProviderConfigFieldBase,
      type: z.literal("select"),
      default: z.string().optional(),
      options: z.array(
        z.object({ value: z.string(), label: z.string(), description: z.string().optional() }),
      ),
    }),
  ]),
);
const ProviderInputSchema = z.any();
const ProviderEventSchema = z.any();

function parseProviderInput(input) {
  return input;
}
function parseProviderEvent(event) {
  return event ?? null;
}

const UsageScopeSchema = z.discriminatedUnion("kind", [
  z.object({ kind: z.literal("global"), launch: ProviderLaunchSchema.optional() }),
  z.object({
    kind: z.literal("session"),
    provider: z.string(),
    model: z.string().optional(),
    env: z.record(z.string(), z.string()),
    launch: ProviderLaunchSchema.optional(),
    offline: z.boolean().optional(),
  }),
]);

function windowFromUsedPct(input) {
  const usedPct = typeof input.utilizationPct === "number" ? input.utilizationPct : null;
  const window = {
    id: input.id,
    label: input.label,
    usedPct,
    remainingPct: usedPct === null ? null : Math.max(0, 100 - usedPct),
    resetsAt: input.resetsAt ?? null,
  };
  if (input.durationSeconds !== undefined) window.durationSeconds = input.durationSeconds;
  if (input.shortLabel !== undefined) window.shortLabel = input.shortLabel;
  if (input.summary) window.summary = true;
  if (input.tone) window.tone = input.tone;
  return window;
}

function durationWindowName(seconds) {
  if (seconds === 604800) return { id: "weekly", label: "Weekly", shortLabel: "wk" };
  const id = seconds === 18000 ? "five_hour" : `${seconds}s`;
  const units = [
    [86400, "day", "d"],
    [3600, "hour", "h"],
    [60, "minute", "m"],
    [1, "second", "s"],
  ];
  const unit = units.find(([size]) => seconds % size === 0) ?? units[units.length - 1];
  const amount = seconds / unit[0];
  return { id, label: `${amount}-${unit[1]}`, shortLabel: `${amount}${unit[2]}` };
}

function windowFromReportedDuration(input) {
  const reported = input.durationSeconds;
  const duration = reported !== null && Number.isFinite(reported) && reported > 0 ? reported : undefined;
  const name = duration === undefined ? input.unknown : durationWindowName(duration);
  const scope = input.scope;
  return windowFromUsedPct({
    id: scope ? `${scope.id}:${name.id}` : name.id,
    label: scope ? `${scope.label} · ${name.label}` : name.label,
    shortLabel: scope ? `${scope.label}${name.shortLabel ? ` ${name.shortLabel}` : ""}` : name.shortLabel,
    utilizationPct: input.utilizationPct,
    durationSeconds: duration,
    resetsAt: input.resetsAt,
    summary: input.summary,
    tone: input.tone,
  });
}

function toneFromUsedPct(usedPct) {
  if (typeof usedPct !== "number") return "default";
  if (usedPct > 90) return "danger";
  if (usedPct >= 70) return "warning";
  return "ok";
}
function balanceToneFromRemaining(remaining) {
  if (typeof remaining !== "number") return "default";
  if (remaining <= 0) return "danger";
  return "ok";
}
function usedPctOf(used, limit) {
  if (typeof used !== "number" || typeof limit !== "number" || limit <= 0) return null;
  return (used / limit) * 100;
}
function hashAccountKey(value) {
  return crypto.createHash("sha256").update(value).digest("hex");
}
function unavailable(problem) {
  return { status: "unavailable", problem };
}
function isWrapperLaunch({ launch, expectedBinary, isolatingFlags }) {
  if (!launch) return false;
  const command = launch.command.trim();
  if (!command) return false;
  const base = command.replaceAll("\\", "/").split("/").pop()?.toLowerCase() ?? "";
  const stem = base.replace(/\.(?:exe|cmd|bat|ps1)$/, "");
  if (stem !== expectedBinary.toLowerCase()) return true;
  if (!isolatingFlags?.length) return false;
  const matches = (arg) => {
    for (const flag of isolatingFlags) {
      if (flag.startsWith("--")) {
        if (arg === flag || arg.startsWith(`${flag}=`)) return true;
      } else if (flag.startsWith("-") && flag.length === 2) {
        if (arg === flag || arg.startsWith(flag)) return true;
      } else if (arg === flag) return true;
    }
    return false;
  };
  for (const arg of launch.args) {
    if (arg === "--") break;
    if (matches(arg)) return true;
  }
  return false;
}

function makeHostModules() {
  const pluginModule = {
    defineRpc,
    defineSubscription,
    defineSettings,
    settingsRpc,
    defineAttachmentSource: (value) => value,
    findSvgIconProblem,
    PLUGIN_SVG_ICON_MAX_BYTES: 64 * 1024,
  };
  const serverModule = {
    spawnProcess,
    execCommand,
    terminateProcess,
    defineAgentTool,
    AuthenticationError,
  };
  const providerModule = {
    PROVIDER_PROTOCOL_VERSION,
    PROVIDER_CAPABILITIES,
    ProviderCatalogRefreshModeSchema,
    ProviderClientInfoSchema,
    ProviderUpdateReportSchema,
    ProviderUpdateResultSchema,
    ProviderInspectionSchema,
    ProviderUpdateCheckSchema,
    ProviderLaunchSchema,
    ProviderStatusSchema,
    ProviderInputSchema,
    ProviderEventSchema,
    negotiateProviderCapabilities,
    isProviderCapability,
    requiredProviderCapabilities,
    requireProviderCapabilities,
    parseProviderInput,
    parseProviderEvent,
  };
  const usageModule = {
    UsageScopeSchema,
    windowFromUsedPct,
    windowFromReportedDuration,
    toneFromUsedPct,
    balanceToneFromRemaining,
    usedPctOf,
    hashAccountKey,
    unavailable,
    isWrapperLaunch,
  };
  return {
    "@getpaseo/plugin": pluginModule,
    "@getpaseo/plugin/server": serverModule,
    "@getpaseo/plugin/server/provider": providerModule,
    "@getpaseo/plugin/server/usage": usageModule,
    "@getpaseo/plugin/server/authentication": { AuthenticationError },
    zod: { ...z, default: z, z },
  };
}

function syntheticModule(identifier, exportsObject) {
  const names = Object.keys(exportsObject);
  return new vm.SyntheticModule(
    names,
    function () {
      for (const name of names) this.setExport(name, exportsObject[name]);
    },
    { identifier },
  );
}

// ---------------------------------------------------------------------------
// Module loading
// ---------------------------------------------------------------------------

let entryModule = null;
const moduleCache = new Map();
const moduleKeys = new WeakMap();
const hostModules = new Map();

// Upstream's ACP client, which the launcher writes beside this script for the
// plugins that import it.
const acpModuleUrl = import.meta.url.replace(/\.mjs$/, "-acp.mjs");

async function loadHostModule(specifier) {
  if (hostModules.has(specifier)) return hostModules.get(specifier);
  const builtins = makeHostModules();
  let mod;
  if (Object.prototype.hasOwnProperty.call(builtins, specifier)) {
    mod = syntheticModule(specifier, builtins[specifier]);
  } else {
    let namespace;
    try {
      namespace = await import(
        specifier === "@getpaseo/plugin/server/acp" ? acpModuleUrl : specifier
      );
    } catch (error) {
      throw new Error(`unsupported module ${JSON.stringify(specifier)}: ${errorMessage(error)}`);
    }
    const exportsObject = {};
    for (const key of Object.keys(namespace)) exportsObject[key] = namespace[key];
    mod = syntheticModule(specifier, exportsObject);
  }
  hostModules.set(specifier, mod);
  return mod;
}

function loadLocalModule(key) {
  if (moduleCache.has(key)) return moduleCache.get(key);
  const moduleData = bundle.server.modules[key];
  if (!moduleData) throw new Error(`compiled plugin module ${JSON.stringify(key)} is absent from the server graph`);
  const identifier = `paseo-plugin:///${key}`;
  const mod = new vm.SourceTextModule(moduleData.source, {
    identifier,
    importModuleDynamically: async (specifier, referencingModule) => {
      const referrerKey = moduleKeys.get(referencingModule);
      return evaluatedModule(await linkSpecifier(referrerKey, specifier));
    },
  });
  moduleKeys.set(mod, key);
  moduleCache.set(key, mod);
  return mod;
}

function linkModule(specifier, referencingModule) {
  return linkSpecifier(moduleKeys.get(referencingModule), specifier);
}

// `import()` expects a module that is ready to use. Several calls can ask for
// the same one, and it cannot be linked twice.
const dynamicModules = new WeakMap();

function evaluatedModule(mod) {
  let ready = dynamicModules.get(mod);
  if (!ready) {
    ready = (async () => {
      if (mod.status === "unlinked") await mod.link(linkModule);
      await mod.evaluate();
      return mod;
    })();
    dynamicModules.set(mod, ready);
  }
  return ready;
}

async function linkSpecifier(referrerKey, specifier) {
  const moduleData = bundle.server.modules[referrerKey];
  const resolved = moduleData?.resolved_imports?.[specifier];
  if (resolved) {
    if (resolved.kind === "local") return loadLocalModule(resolved.value);
    if (resolved.kind === "host") return loadHostModule(resolved.value);
  }
  if (specifier.startsWith(".") || specifier.startsWith("/")) {
    const base = path.posix.normalize(path.posix.join(path.posix.dirname(referrerKey), specifier));
    const candidates = [base, `${base}.ts`, `${base}.tsx`, `${base}.js`, `${base}.jsx`];
    for (const candidate of candidates) {
      if (bundle.server.modules[candidate]) return loadLocalModule(candidate);
    }
  }
  return loadHostModule(specifier);
}

async function loadAndEvaluate() {
  const entryKey = bundle.server.entry;
  entryModule = loadLocalModule(entryKey);
  await entryModule.link(linkModule);
  await entryModule.evaluate();
  return entryModule;
}

// ---------------------------------------------------------------------------
// Command handling
// ---------------------------------------------------------------------------

async function handleInitialize(command) {
  if (command.protocol !== "paseo-rs/plugin-host-jsonl/1")
    throw new Error(`unsupported plugin-host protocol ${JSON.stringify(command.protocol)}`);
  pluginId = command.plugin_id;
  bundle = command.bundle;
  if (pluginId !== bundle.plugin_id)
    throw new Error(`initialize plugin id ${JSON.stringify(pluginId)} does not match bundle plugin id ${JSON.stringify(bundle.plugin_id)}`);
  settingsDirectory =
    typeof command.settings_directory === "string" ? command.settings_directory : null;
  settingsStore = settingsDirectory ? createSettingsStore(settingsDirectory) : null;
  serverId = command.server_id;
  paseoApi = createPaseo();
  useEnvironmentProxy(process.env);
  const server = createServerContext();
  await loadAndEvaluate();
  const contribution = entryModule.namespace.default;
  if (typeof contribution !== "function")
    throw new Error(`server entry module ${JSON.stringify(bundle.server.entry)} does not export a default contribution`);
  const contributedCleanup = contribution(server);
  if (typeof contributedCleanup !== "function")
    throw new Error("Plugin contribution must return a cleanup function");
  cleanup = contributedCleanup;
  const lifecycle = currentLifecycle();
  lastLifecycle = JSON.stringify(lifecycle);
  const methods = [...handlers.entries()]
    .map(([name, registered]) => ({
      name,
      input: { type: "unknown" },
      output: { type: "unknown" },
      subscription: false,
      permissions: registered.permissions,
    }))
    .concat(
      [...subscriptions.entries()].map(([name, registered]) => ({
        name,
        input: { type: "unknown" },
        output: { type: "unknown" },
        subscription: true,
        permissions: registered.permissions,
      })),
    )
    .sort((a, b) => a.name.localeCompare(b.name));
  writeEvent({
    type: "ready",
    plugin_id: pluginId,
    methods,
    lifecycle,
    providers: [...providers.values()].sort((a, b) => a.id.localeCompare(b.id)).map(providerMetadata),
    usage_sources: [...usageSources.values()].sort((a, b) => a.id.localeCompare(b.id)).map(usageSourceMetadata),
    authentication_sources: [...authenticationSources.values()].map(({ metadata }) => metadata),
  });
  initialized = true;
}

async function handleInvoke(command) {
  const caller = takeCaller();
  const registered = handlers.get(command.method);
  if (!registered) {
    sendRpcError(command.request_id, hostError("rpcUnknownMethod", { method: command.method }));
    return;
  }
  try {
    const input = await registered.contract.input.parseAsync(command.input);
    let output;
    try {
      output = await registered.handler(input, caller);
    } finally {
      await disposeCall(caller);
    }
    sendResult(command.request_id, output);
  } catch (error) {
    if (error instanceof ZodError) {
      sendRpcError(
        command.request_id,
        hostError("rpcInputValidation", { method: command.method, message: error.message }),
      );
    } else {
      sendRpcError(
        command.request_id,
        hostError("rpcHandler", { method: command.method, message: errorMessage(error) }),
      );
    }
  }
}

async function handleSubscribe(command) {
  const caller = takeCaller();
  const registered = subscriptions.get(command.method);
  if (!registered) {
    sendRpcError(command.request_id, hostError("rpcUnknownMethod", { method: command.method }));
    return;
  }
  let input;
  try {
    input = await registered.contract.input.parseAsync(command.input);
  } catch (error) {
    sendRpcError(
      command.request_id,
      hostError("rpcInputValidation", { method: command.method, message: errorMessage(error) }),
    );
    return;
  }
  const controller = new AbortController();
  const active = { controller, caller, cleanup: null, closed: false, requestId: command.request_id };
  const finish = (error) => {
    if (active.closed) return;
    active.closed = true;
    activeSubscriptions.delete(command.request_id);
    void disposeCall(caller);
    writeEvent({
      type: "subscriptionClosed",
      subscription_id: command.request_id,
      ...(error !== undefined && error !== null ? { error: errorMessage(error) } : {}),
    });
  };
  const emit = (event) => {
    if (controller.signal.aborted) return;
    try {
      const encoded = serializeOutput(event);
      if (encoded.binary !== undefined) {
        writeEvent({ type: "subscriptionEvent", subscription_id: command.request_id, bytes: encoded.binary });
      } else {
        writeEvent({
          type: "subscriptionEvent",
          subscription_id: command.request_id,
          ...(encoded.value === undefined ? {} : { event: encoded.value }),
        });
      }
    } catch (error) {
      console.error("Plugin subscription push failed", error);
    }
  };
  const context = {
    ...caller,
    signal: controller.signal,
    push: async (event) => {
      await undefined;
      if (!controller.signal.aborted) emit(event);
    },
  };
  try {
    const result = registered.handler(input, context);
    if (typeof result === "function") active.cleanup = result;
    else if (result && typeof result.then === "function") {
      Promise.resolve(result).then(
        (fn) => {
          if (typeof fn === "function") {
            if (controller.signal.aborted) void Promise.resolve(fn()).catch(() => {});
            else active.cleanup = fn;
          } else if (!controller.signal.aborted) {
            finish();
          }
        },
        (error) => {
          if (!controller.signal.aborted) finish(error);
        },
      );
    }
    activeSubscriptions.set(command.request_id, active);
    writeEvent({ type: "result", request_id: command.request_id, output: null });
  } catch (error) {
    controller.abort(error);
    void disposeCall(caller);
    sendRpcError(command.request_id, hostError("rpcHandler", { method: command.method, message: errorMessage(error) }));
  }
}

async function handleRelease(subscriptionId) {
  const active = activeSubscriptions.get(subscriptionId);
  if (!active) return;
  activeSubscriptions.delete(subscriptionId);
  active.closed = true;
  active.controller.abort();
  if (active.cleanup) {
    try {
      await active.cleanup();
    } catch (error) {
      console.error("Plugin subscription cleanup failed", error);
    }
  }
  await disposeCall(active.caller);
}

async function handleProviderMessage(command) {
  if (command.type === "provider.status") {
    const provider = providers.get(command.provider_id);
    if (!provider || typeof provider.status !== "function") {
      sendRpcError(command.request_id, hostError("rpcHandler", {
        method: "provider.status",
        message: `Provider has no status capability: ${command.provider_id}`,
      }));
      return;
    }
    try {
      const output = ProviderStatusSchema.parse(await provider.status(command.request));
      sendResult(command.request_id, output);
    } catch (error) {
      sendRpcError(command.request_id, hostError("rpcHandler", { method: "provider.status", message: errorMessage(error) }));
    }
    return;
  }
  if (command.type === "provider.instance") {
    try {
      sendResult(command.request_id, await runProviderInstanceHook(command.provider_id, command.request));
    } catch (error) {
      sendRpcError(command.request_id, hostError("rpcHandler", { method: "provider.instance", message: errorMessage(error) }));
    }
    return;
  }
  if (command.type === "provider.catalog_key") {
    const provider = providers.get(command.provider_id);
    if (!provider) {
      sendRpcError(command.request_id, hostError("rpcHandler", { method: "provider.catalog_key", message: `Unknown provider: ${command.provider_id}` }));
      return;
    }
    try {
      const output = await provider.getCatalogCacheKey?.(command.options);
      if (output !== undefined && typeof output !== "string") throw new Error("Invalid catalogue key");
      sendResult(command.request_id, output);
    } catch (error) {
      sendRpcError(command.request_id, hostError("rpcHandler", { method: "provider.catalog_key", message: errorMessage(error) }));
    }
    return;
  }
  if (command.type === "provider.catalog") {
    const provider = providers.get(command.provider_id);
    if (!provider) {
      sendRpcError(command.request_id, hostError("rpcHandler", { method: "provider.catalog", message: `Unknown provider: ${command.provider_id}` }));
      return;
    }
    let connection;
    try {
      connection = await provider.connect({
        versions: [PROVIDER_PROTOCOL_VERSION],
        capabilities: PROVIDER_CAPABILITIES,
        clientInfo: { name: "paseo-rs", version: "0.22.0" },
        ...(command.options?.launch ? { launch: command.options.launch } : {}),
      });
      if (!connection || typeof connection.send !== "function" || typeof connection.onEvent !== "function")
        throw new Error("Invalid provider connection");
      const requestId = crypto.randomUUID();
      const result = await new Promise((resolve, reject) => {
        const timer = setTimeout(() => reject(new Error("Provider catalog timed out")), 30000);
        let unsubscribe = () => {};
        const finish = (fn, value) => {
          clearTimeout(timer);
          unsubscribe?.();
          fn(value);
        };
        unsubscribe = connection.onEvent((event) => {
          if (!event || typeof event !== "object") return;
          if (event.requestId !== requestId) return;
          if (event.type === "catalog") finish(resolve, event.catalog);
          else if (event.type === "request.failed")
            finish(reject, new Error(event.error?.message ?? "Provider catalog failed"));
        });
        connection
          .send({
            type: "catalog",
            requestId,
            ...(command.options?.cwd ? { cwd: command.options.cwd } : {}),
          })
          .catch((error) => finish(reject, error));
      });
      sendResult(command.request_id, result);
    } catch (error) {
      sendRpcError(command.request_id, hostError("rpcHandler", { method: "provider.catalog", message: errorMessage(error) }));
    } finally {
      try {
        await connection?.close?.();
      } catch {}
    }
    return;
  }
  if (
    command.type === "provider.installation.inspect" ||
    command.type === "provider.installation.check_updates" ||
    command.type === "provider.installation.update"
  ) {
    const provider = providers.get(command.provider_id);
    const installation = provider?.installation;
    const requestId = command.request_id;
    const controller = new AbortController();
    pendingHostRequests.set(`install:${requestId}`, { controller });
    const context = { ...command.request, signal: controller.signal };
    let settled = false;
    try {
      if (command.type === "provider.installation.inspect") {
        if (!installation || typeof installation.inspect !== "function")
          throw new Error(`Provider has no inspect capability: ${command.provider_id}`);
        sendResult(requestId, ProviderInspectionSchema.parse(await installation.inspect(context)));
      } else if (command.type === "provider.installation.check_updates") {
        if (!installation || typeof installation.checkForUpdates !== "function")
          throw new Error(`Provider has no checkForUpdates capability: ${command.provider_id}`);
        sendResult(requestId, ProviderUpdateCheckSchema.parse(await installation.checkForUpdates(context)));
      } else {
        if (!installation || typeof installation.update !== "function")
          throw new Error(`Provider has no update capability: ${command.provider_id}`);
        const output = await installation.update({
          ...context,
          report: (report) => {
            const parsed = ProviderUpdateReportSchema.safeParse(report);
            if (settled || !parsed.success) return;
            writeEvent({ type: "providerInstallationReport", request_id: requestId, report: parsed.data });
          },
        });
        sendResult(requestId, ProviderUpdateResultSchema.parse(output));
      }
    } catch (error) {
      sendRpcError(requestId, hostError("rpcHandler", { method: command.type, message: errorMessage(error) }));
    } finally {
      settled = true;
      pendingHostRequests.delete(`install:${requestId}`);
    }
    return;
  }
  if (command.type === "provider.connect") {
    const provider = providers.get(command.provider_id);
    const connectionId = command.connection_id;
    if (!provider) {
      writeEvent({ type: "providerConnectFailed", connection_id: connectionId, error: `Unknown provider: ${command.provider_id}` });
      return;
    }
    try {
      const connection = await provider.connect(command.request);
      if (!connection || typeof connection.send !== "function" || typeof connection.onEvent !== "function")
        throw new Error("Invalid provider connection");
      const unsubscribe = connection.onEvent((event) => {
        try {
          const parsed = parseProviderEvent(event);
          if (parsed !== null)
            writeEvent({ type: "providerEvent", connection_id: connectionId, event: parsed });
        } catch (error) {
          console.error("Invalid provider event", error);
        }
      });
      const state = { connection, unsubscribe, closed: false };
      providerConnections.set(connectionId, state);
      writeEvent({
        type: "providerConnected",
        connection_id: connectionId,
        version: connection.version,
        capabilities: [...(connection.capabilities ?? [])],
      });
    } catch (error) {
      writeEvent({ type: "providerConnectFailed", connection_id: connectionId, error: errorMessage(error) });
    }
    return;
  }
  if (command.type === "provider.send") {
    const state = providerConnections.get(command.connection_id);
    if (!state) {
      writeEvent({
        type: "providerRejected",
        connection_id: command.connection_id,
        acceptance_id: command.acceptance_id,
        error: "Unknown provider connection",
      });
      return;
    }
    try {
      const parsed = parseProviderInput(command.input);
      await state.connection.send(parsed);
      writeEvent({
        type: "providerAccepted",
        connection_id: command.connection_id,
        acceptance_id: command.acceptance_id,
      });
    } catch (error) {
      writeEvent({
        type: "providerRejected",
        connection_id: command.connection_id,
        acceptance_id: command.acceptance_id,
        error: errorMessage(error),
      });
    }
    return;
  }
  if (command.type === "provider.close") {
    const state = providerConnections.get(command.connection_id);
    if (!state) {
      writeEvent({ type: "providerClosed", connection_id: command.connection_id });
      return;
    }
    providerConnections.delete(command.connection_id);
    try {
      state.unsubscribe?.();
      await state.connection.close?.();
      writeEvent({ type: "providerClosed", connection_id: command.connection_id });
    } catch (error) {
      writeEvent({ type: "providerClosed", connection_id: command.connection_id, error: errorMessage(error) });
    }
    return;
  }
  if (command.type === "usage.fetch" || command.type === "usage.discover") {
    const source = usageSources.get(command.source_id);
    try {
      if (!source) throw new Error(`Unknown usage source: ${command.source_id}`);
      let output;
      if (command.type === "usage.discover") output = await source.discover(command.scope);
      else {
        const input = await source.input.parseAsync(command.input);
        output = await source.fetch(input);
      }
      sendResult(command.request_id, output);
    } catch (error) {
      sendRpcError(command.request_id, hostError("rpcHandler", { method: command.type, message: errorMessage(error) }));
    }
    return;
  }
  if (command.type === "provider.installation.cancel") {
    pendingHostRequests.get(`install:${command.request_id}`)?.controller?.abort(new Error("Installation canceled"));
    return;
  }
}

function handleCommand(command) {
  // A plugin can use the sources of others while it starts.
  if (!initialized && command.type !== "initialize" && !command.type.startsWith("auth.")) {
    writeEvent({
      type: "error",
      request_id: command.request_id ?? null,
      error: hostError("transport", { message: "plugin host is not initialized" }),
    });
    return;
  }
  switch (command.type) {
    case "initialize":
      void handleInitialize(command).catch((error) => {
        writeEvent({
          type: "error",
          request_id: null,
          error: hostError("invalidBundle", { message: errorMessage(error) }),
        });
        process.exitCode = 1;
        shutdown().finally(() => process.exit(1));
      });
      return;
    case "caller":
      nextCaller = command.caller;
      return;
    case "hook.cancel":
    case "worktree.cancel":
      pendingLifecycle.get(command.request_id)?.controller.abort(new Error("Request canceled"));
      writeEvent({ type: "lifecycleCanceled", request_id: command.request_id });
      return;
    case "hook":
      void invokeLifecycle(command.request_id, command.name, command.payload);
      return;
    case "agent.open":
      void invokeLifecycle(command.request_id, "agent.open.before", command.payload);
      return;
    case "agent.tool.call":
      void invokeLifecycle(command.request_id, "tool.call", command.payload);
      return;
    case "agent.tool.detach":
      void invokeLifecycle(command.request_id, "tools.detach", command.payload);
      return;
    case "worktree.create":
      void invokeLifecycle(command.request_id, "worktree.create", command.payload);
      return;
    case "worktree.remove":
      void invokeLifecycle(command.request_id, "worktree.remove", command.payload);
      return;
    case "worktree.restore":
      void invokeLifecycle(command.request_id, "worktree.restore", command.payload);
      return;
    case "invoke":
      void handleInvoke(command);
      return;
    case "subscribe":
      void handleSubscribe(command);
      return;
    case "release":
      void handleRelease(command.subscription_id);
      return;
    case "notificationSendResult":
    case "timelineAppendResult":
    case "timelineRefetchResult":
    case "agentSendResult":
    case "respondPermissionResult":
    case "auth.response":
    case "paseoCallResult": {
      const pending = pendingHostRequests.get(command.request_id);
      pendingHostRequests.delete(command.request_id);
      if (!pending) return;
      if (command.result !== undefined && command.result !== null && !Array.isArray(command.result)) {
        // Rust Result<T, String> serializes success as { "ok": ... }? It serializes as
        // {"Ok": ...} or {"Err": ...}? Serde external tagging uses {"Ok":value}/{"Err":msg}.
        // Protocol uses Result<_, String> with serde default representation.
      }
      const result = command.result;
      if (result && typeof result === "object" && !Array.isArray(result)) {
        if (Object.prototype.hasOwnProperty.call(result, "Ok")) pending.resolve(result.Ok);
        else if (Object.prototype.hasOwnProperty.call(result, "Err")) pending.reject(new Error(result.Err));
        else if (Object.prototype.hasOwnProperty.call(result, "ok")) pending.resolve(result.ok);
        else if (Object.prototype.hasOwnProperty.call(result, "error")) pending.reject(new Error(result.error));
        else pending.resolve(result);
      } else if (typeof result === "string") pending.reject(new Error(result));
      else pending.resolve(result);
      return;
    }
    case "paseoSubscribeResult": {
      const pending = pendingPaseoSubscriptions.get(command.subscription_id);
      if (!pending) return;
      if (command.result && typeof command.result === "object" && Object.prototype.hasOwnProperty.call(command.result, "Err")) {
        pendingPaseoSubscriptions.delete(command.subscription_id);
        pending.reject(new Error(command.result.Err));
      } else if (typeof command.result === "string") {
        pendingPaseoSubscriptions.delete(command.subscription_id);
        pending.reject(new Error(command.result));
      } else {
        const value =
          command.result && typeof command.result === "object" && Object.prototype.hasOwnProperty.call(command.result, "Ok")
            ? command.result.Ok
            : command.result;
        pending.resolve(value);
      }
      return;
    }
    case "paseoEvent": {
      const pending = pendingPaseoSubscriptions.get(command.subscription_id);
      if (!pending) return;
      try {
        pending.emit(command.event);
      } catch (error) {
        console.error("Paseo event handler failed", error);
      }
      return;
    }
    case "paseoSubscriptionClosed": {
      const pending = pendingPaseoSubscriptions.get(command.subscription_id);
      pendingPaseoSubscriptions.delete(command.subscription_id);
      if (!pending) return;
      try {
        pending.closed(command.error ? new Error(command.error) : undefined);
      } catch (error) {
        console.error("Paseo subscription close handler failed", error);
      }
      return;
    }
    case "provider.status":
    case "provider.installation.inspect":
    case "provider.installation.check_updates":
    case "provider.installation.update":
    case "provider.installation.cancel":
    case "provider.instance":
    case "provider.catalog_key":
    case "provider.catalog":
    case "provider.connect":
    case "provider.send":
    case "provider.close":
    case "usage.fetch":
    case "usage.discover":
      void handleProviderMessage(command);
      return;
    case "auth.call": {
      const call = handleAuthenticationCall(command);
      if (["authenticate", "disconnect", "revoke"].includes(command.operation)) {
        authenticationWrites.add(call);
        void call.finally(() => authenticationWrites.delete(call));
      }
      return;
    }
    case "auth.cancel":
      authenticationCalls.get(command.request_id)?.abort();
      return;
    case "auth.cancel_attempt":
      authenticationAttempts.get(command.attempt_id)?.abort();
      return;
    case "auth.changed":
      for (const listener of authenticationListeners.get(command.source_id) ?? []) {
        try {
          listener();
        } catch (error) {
          console.error("Authentication change handler failed", error);
        }
      }
      return;
    case "shutdown":
      void shutdown().then(
        () => {
          writeEvent({
            type: "shutdownComplete",
            request_id: command.request_id,
            ...(shutdownError ? { cleanup_error: shutdownError } : {}),
          });
          process.exit(0);
        },
        (error) => {
          console.error("SHUTDOWN ERROR", error?.stack ?? error);
          writeEvent({
            type: "error",
            request_id: command.request_id,
            error: hostError("shutdown", { message: errorMessage(error) }),
          });
          process.exit(1);
        },
      );
      return;
    default:
      writeEvent({
        type: "error",
        request_id: command.request_id ?? null,
        error: hostError("transport", { message: `unsupported plugin host command: ${command.type}` }),
      });
  }
}

let shutdownError = null;
async function shutdown() {
  if (stopping) return;
  stopping = true;
  try {
    await stopAuthentication();
    for (const active of [...activeSubscriptions.values()]) active.controller.abort(new Error("Plugin is stopping"));
    for (const entry of pendingLifecycle.values()) entry.controller.abort(new Error("Plugin is stopping"));
    for (const state of providerConnections.values()) {
      try {
        state.unsubscribe?.();
        await state.connection.close?.();
      } catch {}
    }
    providerConnections.clear();
    try {
      await paseoApi?.dispose?.();
    } catch (error) {
      console.error("Plugin API cleanup failed", error);
    }
    if (cleanup) {
      const fn = cleanup;
      cleanup = null;
      try {
        await fn();
      } catch (error) {
        shutdownError = hostError("cleanup", { message: `plugin cleanup threw: ${errorMessage(error)}` });
        console.error("Plugin cleanup failed", error);
      }
    }
  } finally {
    for (const timer of activeTimers) clearTimeout(timer);
    activeTimers.clear();
  }
}

const activeTimers = new Set();
const originalSetTimeout = globalThis.setTimeout;
const originalClearTimeout = globalThis.clearTimeout;
globalThis.setTimeout = (fn, ms, ...args) => {
  const timer = originalSetTimeout(() => {
    activeTimers.delete(timer);
    fn(...args);
  }, ms);
  activeTimers.add(timer);
  return timer;
};
globalThis.clearTimeout = (timer) => {
  activeTimers.delete(timer);
  originalClearTimeout(timer);
};

// Read JSON-lines commands from stdin.
let buffer = "";
process.stdin.setEncoding("utf8");
process.stdin.on("data", (chunk) => {
  buffer += chunk;
  let newline;
  while ((newline = buffer.indexOf("\n")) !== -1) {
    const line = buffer.slice(0, newline).trim();
    buffer = buffer.slice(newline + 1);
    if (!line) continue;
    let command;
    try {
      command = JSON.parse(line);
    } catch (error) {
      writeEvent({
        type: "error",
        request_id: null,
        error: hostError("transport", { message: `invalid command JSON: ${errorMessage(error)}` }),
      });
      continue;
    }
    handleCommand(command);
  }
});
process.stdin.on("end", () => {
  void shutdown().finally(() => process.exit(0));
});
