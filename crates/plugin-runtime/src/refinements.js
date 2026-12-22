(() => {
  // Keep callback closures local to the realm. Native shapes still handle
  // normalization and JSON Schema generation.
  const visitors = new WeakMap();
  const nativeSafeParse = new WeakMap();

  function makeError(issues) {
    const error = new Error(JSON.stringify(issues));
    error.name = "ZodError";
    error.issues = issues;
    return error;
  }

  function runChecksSync(visit, input, value, path) {
    const checks = visit(input, value, path);
    let step = checks.next();
    while (!step.done) {
      if (step.value instanceof Promise)
        throw new Error("Async refinement requires parseAsync");
      step = checks.next(step.value);
    }
    return step.value;
  }

  async function runChecksAsync(visit, input, value, path) {
    const checks = visit(input, value, path);
    let step = checks.next();
    while (!step.done) step = checks.next(await step.value);
    return step.value;
  }

  function installParse(schema, parseImpl) {
    schema.parse = (input) => parseImpl(input);
    schema.safeParse = (input) => {
      try {
        return { success: true, data: schema.parse(input) };
      } catch (error) {
        return { success: false, error };
      }
    };
    schema.parseAsync = async (input) => parseImpl(input);
    nativeSafeParse.set(schema, schema.safeParse);
  }

  const chainMethods = [
    "min",
    "max",
    "length",
    "nonempty",
    "int",
    "positive",
    "nonnegative",
    "negative",
    "finite",
    "multipleOf",
    "trim",
    "toLowerCase",
    "toUpperCase",
    "email",
    "url",
    "uuid",
    "regex",
    "startsWith",
    "endsWith",
    "includes",
    "default",
    "catch",
    "describe",
    "optional",
    "nullable",
    "nullish",
    "strict",
    "passthrough",
    "strip",
    "extend",
    "merge",
    "pick",
    "omit",
    "partial",
    "required",
    "meta",
    "brand",
    "readonly",
  ];

  function decorate(schema, visit) {
    if (!schema || typeof schema !== "object") return schema;
    for (const name of chainMethods) {
      const build = schema[name];
      if (typeof build !== "function") continue;
      schema[name] = (...args) => {
        const next = build.call(schema, ...args);
        if (!visit) return decorate(next, visit);
        if (["optional", "nullable", "nullish"].includes(name)) {
          return decorate(next, function* (input, value, path) {
            if (value === undefined && name !== "nullable") return value;
            if (value === null && name !== "optional") return value;
            return yield* visit(input, value, path);
          });
        }
        return decorate(next, visit);
      };
    }

    schema.refine = (check, params) => {
      if (typeof check !== "function") throw new TypeError("refine expects a function");
      const message = typeof params === "string" ? params : params?.message ?? "Invalid input";
      const next = schema._clone();
      return decorate(next, function* (input, value, path) {
        if (visit) value = yield* visit(input, value, path);
        if (!(yield check(value))) {
          throw makeError([{ code: "custom", path, message }]);
        }
        return value;
      });
    };

    schema.superRefine = (check) => {
      if (typeof check !== "function") throw new TypeError("superRefine expects a function");
      const next = schema._clone();
      return decorate(next, function* (input, value, path) {
        if (visit) value = yield* visit(input, value, path);
        const issues = [];
        const result = check(value, {
          addIssue(issue) {
            issues.push({
              code: issue?.code ?? "custom",
              path: issue?.path ? [...path, ...issue.path] : path,
              message: issue?.message ?? "Invalid input",
            });
          },
          addIssues(list) {
            for (const issue of list || []) this.addIssue(issue);
          },
        });
        if (result instanceof Promise) yield result;
        if (issues.length) throw makeError(issues);
        return value;
      });
    };

    schema.transform = (transform) => {
      if (typeof transform !== "function") throw new TypeError("transform expects a function");
      const source = schema;
      const next = schema._clone();
      installParse(next, (input) => transform(source.parse(input)));
      return decorate(next);
    };

    schema.pipe = (target) => {
      if (!target || typeof target.parse !== "function")
        throw new TypeError("pipe expects a schema");
      const source = schema;
      const next = target._clone ? target._clone() : target;
      installParse(next, (input) => target.parse(source.parse(input)));
      return decorate(next);
    };

    schema.or = (other) => {
      const source = schema;
      const next = source._clone();
      installParse(next, (input) => {
        const result = source.safeParse(input);
        if (result.success) return result.data;
        return other.parse(input);
      });
      return decorate(next);
    };

    if (!visit) return schema;
    visitors.set(schema, visit);
    const parse = schema.parse;
    const safeParse = schema.safeParse;
    const parseAsync = schema.parseAsync;
    const baseSafeParse = (input) => {
      try {
        return { success: true, data: parse.call(schema, input) };
      } catch (error) {
        return { success: false, error };
      }
    };
    nativeSafeParse.set(schema, baseSafeParse);
    schema.parse = (input) =>
      runChecksSync(visit, input, parse.call(schema, input), []);
    schema.safeParse = (input) => {
      try {
        return { success: true, data: schema.parse(input) };
      } catch (error) {
        return { success: false, error };
      }
    };
    schema.parseAsync = async (input) =>
      runChecksAsync(visit, input, await parseAsync.call(schema, input), []);
    return schema;
  }

  function wrapResult(name, args) {
    if (name === "coerce" || name === "iso") {
      const object = build => build;
      return null;
    }
    return null;
  }

  return (name, build) => {
    if (name === "coerce" || name === "iso") {
      const object = build();
      const wrapped = {};
      for (const key of Object.keys(object)) {
        const value = object[key];
        wrapped[key] =
          typeof value === "function" ? (...callArgs) => decorate(value(...callArgs)) : value;
      }
      return wrapped;
    }
    return (...args) => {
    if (name === "preprocess") {
      const preprocess = args[0];
      const inner = args[1];
      if (typeof preprocess !== "function" || !inner || typeof inner.parse !== "function")
        throw new TypeError("preprocess expects a function and a schema");
      const schema = inner._clone();
      installParse(schema, (input) => inner.parse(preprocess(input)));
      return decorate(schema);
    }
    if (name === "lazy") {
      const getter = args[0];
      if (typeof getter !== "function") throw new TypeError("lazy expects a getter function");
      const schema = build(...args);
      let resolved;
      const get = () => (resolved ??= getter());
      installParse(schema, (input) => get().parse(input));
      schema.safeParse = (input) => {
        try {
          return { success: true, data: schema.parse(input) };
        } catch (error) {
          return { success: false, error };
        }
      };
      schema.parseAsync = async (input) => get().parseAsync(input);
      return decorate(schema);
    }
    if (name === "custom") {
      const check = args[0];
      if (typeof check !== "function") throw new TypeError("custom expects a validator function");
      const schema = build(...args);
      installParse(schema, (input) => {
        if (!check(input)) throw makeError([{ code: "custom", path: [], message: "Invalid input" }]);
        return input;
      });
      return decorate(schema);
    }
    const schema = build(...args);
    const [inner] = args;
    if (name === "object" || name === "strictObject") {
      const fields = Object.keys(inner || {})
        .map((key) => [key, visitors.get(inner[key])])
        .filter(([, visit]) => visit);
      if (fields.length) {
        return decorate(schema, function* (input, value, path) {
          for (const [key, visit] of fields) {
            if (input && typeof input === "object" && key in input) {
              const parsed = yield* visit(input[key], value[key], [...path, key]);
              if (parsed !== undefined) value[key] = parsed;
            }
          }
          return value;
        });
      }
    }
    if (name === "array" && visitors.has(inner)) {
      const visit = visitors.get(inner);
      return decorate(schema, function* (input, values, path) {
        for (let i = 0; i < values.length; i++)
          values[i] = yield* visit(input[i], values[i], [...path, i]);
        return values;
      });
    }
    if (name === "tuple" && Array.isArray(inner)) {
      const fields = inner.map((item) => visitors.get(item));
      if (fields.some(Boolean)) {
        return decorate(schema, function* (input, values, path) {
          for (let i = 0; i < fields.length; i++) {
            const visit = fields[i];
            if (visit) values[i] = yield* visit(input[i], values[i], [...path, i]);
          }
          return values;
        });
      }
    }
    if (name === "record" && args.length === 2) {
      const valueVisit = visitors.get(args[1]);
      if (valueVisit) {
        return decorate(schema, function* (input, value, path) {
          for (const key of Object.keys(value)) {
            if (input && typeof input === "object" && key in input)
              value[key] = yield* valueVisit(input[key], value[key], [...path, key]);
          }
          return value;
        });
      }
    }
    if ((name === "union" || name === "discriminatedUnion") && Array.isArray(inner)) {
      const options = inner.slice();
      if (options.some((option) => visitors.has(option))) {
        return decorate(schema, function* (input, value, path) {
          // The first native match may have stripped fields needed by later options.
          let failure;
          for (const option of options) {
            const parse = nativeSafeParse.get(option) ?? option.safeParse;
            const result = parse.call(option, input);
            if (!result.success) continue;
            const visit = visitors.get(option);
            if (!visit) return result.data;
            try {
              return yield* visit(input, result.data, path);
            } catch (error) {
              if (error.name !== "ZodError") throw error;
              failure ??= error;
            }
          }
          throw failure ?? makeError([{ code: "invalid_union", path, message: "Invalid input" }]);
        });
      }
    }
    if (name === "discriminatedUnion" && Array.isArray(args[1])) {
      const options = args[1].slice();
      if (options.some((option) => visitors.has(option))) {
        return decorate(schema, function* (input, value, path) {
          let failure;
          for (const option of options) {
            const parse = nativeSafeParse.get(option) ?? option.safeParse;
            const result = parse.call(option, input);
            if (!result.success) continue;
            const visit = visitors.get(option);
            if (!visit) return result.data;
            try {
              return yield* visit(input, result.data, path);
            } catch (error) {
              if (error.name !== "ZodError") throw error;
              failure ??= error;
            }
          }
          throw failure ?? makeError([{ code: "invalid_union", path, message: "Invalid input" }]);
        });
      }
    }
    return decorate(schema);
    };
  };
})()
