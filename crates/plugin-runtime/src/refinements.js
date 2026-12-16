(() => {
  // Keep callback closures local to the realm. Native shapes still handle
  // normalization and JSON Schema generation.
  const visitors = new WeakMap();
  const nativeSafeParse = new WeakMap();

  function decorate(schema, visit) {
    for (const name of ["min", "max", "int", "describe", "optional", "nullable", "nullish"]) {
      const build = schema[name];
      if (!build) continue;
      schema[name] = (...args) => {
        const next = build.call(schema, ...args);
        if (!visit || !["optional", "nullable", "nullish"].includes(name))
          return decorate(next, visit);
        return decorate(next, function* (input, value, path) {
          if (value === undefined && name !== "nullable") return value;
          if (value === null && name !== "optional") return value;
          return yield* visit(input, value, path);
        });
      };
    }
    const clone = schema.refine;
    schema.refine = (check, params) => {
      if (typeof check !== "function") throw new TypeError("refine expects a function");
      const message = typeof params === "string" ? params : params?.message ?? "Invalid input";
      return decorate(clone.call(schema), function* (input, value, path) {
        if (visit) value = yield* visit(input, value, path);
        if (!(yield check(value))) {
          const issues = [{code: "custom", path, message}];
          const error = new Error(JSON.stringify(issues));
          error.name = "ZodError";
          error.issues = issues;
          throw error;
        }
        return value;
      });
    };
    if (!visit) return schema;
    visitors.set(schema, visit);
    nativeSafeParse.set(schema, schema.safeParse);
    const parse = schema.parse;
    // Visitors yield predicates so sync and async parsing share branch selection.
    schema.parse = input => {
      const checks = visit(input, parse.call(schema, input), []);
      let step = checks.next();
      while (!step.done) {
        if (step.value instanceof Promise) throw new Error("Async refinement requires parseAsync");
        step = checks.next(step.value);
      }
      return step.value;
    };
    schema.safeParse = input => {
      try { return {success: true, data: schema.parse(input)}; }
      catch (error) { return {success: false, error}; }
    };
    schema.parseAsync = async input => {
      const checks = visit(input, parse.call(schema, input), []);
      let step = checks.next();
      while (!step.done) step = checks.next(await step.value);
      return step.value;
    };
    return schema;
  }

  return (name, build) => (...args) => {
    const schema = build(...args);
    const [inner] = args;
    if (name === "object") {
      const fields = Object.keys(inner).map(key => [key, visitors.get(inner[key])])
        .filter(([, visit]) => visit);
      if (fields.length) return decorate(schema, function* (input, value, path) {
        for (const [key, visit] of fields) {
          const parsed = yield* visit(input[key], value[key], [...path, key]);
          if (parsed !== undefined) value[key] = parsed;
        }
        return value;
      });
    }
    if (name === "array" && visitors.has(inner)) {
      const visit = visitors.get(inner);
      return decorate(schema, function* (input, values, path) {
        for (let i = 0; i < values.length; i++)
          values[i] = yield* visit(input[i], values[i], [...path, i]);
        return values;
      });
    }
    if (name === "union" && inner.some(option => visitors.has(option))) {
      const options = inner.slice();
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
        throw failure;
      });
    }
    return decorate(schema);
  };
})()
