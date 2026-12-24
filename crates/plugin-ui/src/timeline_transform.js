// Upstream `plugins/timeline/model.ts`: what a transformer may return, and what it is given.
(function () {
  "use strict";
  const { parse, stringify } = JSON;

  function freeze(value) {
    if (value !== null && typeof value === "object") {
      for (const child of Object.values(value)) freeze(child);
      Object.freeze(value);
    }
    return value;
  }

  function isTimelineData(value, ancestors) {
    if (value === null || typeof value === "string" || typeof value === "boolean") return true;
    if (typeof value === "number") return Number.isFinite(value);
    if (typeof value !== "object") return false;
    if (ancestors.has(value)) return false;
    if (!Array.isArray(value)) {
      const prototype = Object.getPrototypeOf(value);
      if (prototype !== Object.prototype && prototype !== null) return false;
      if (Reflect.ownKeys(value).some((key) => typeof key !== "string")) return false;
    }
    ancestors.add(value);
    const values = Array.isArray(value) ? value : Object.values(value);
    const valid = values.every((child) => isTimelineData(child, ancestors));
    ancestors.delete(value);
    return valid;
  }

  function parseItem(item) {
    if (!item || typeof item !== "object" || item.type !== "plugin") {
      throw new Error('transformed timeline items must have type "plugin"');
    }
    const { kind, id, version, data } = item;
    if (typeof kind !== "string" || !/^[a-z][a-z0-9-]*$/.test(kind)) {
      throw new Error(`invalid transformed timeline item kind: ${String(kind)}`);
    }
    if (id !== undefined && (typeof id !== "string" || id.length === 0)) {
      throw new Error(`invalid transformed timeline item id: ${String(id)}`);
    }
    if (!Number.isInteger(version) || version < 1) {
      throw new Error(`invalid transformed timeline item version: ${String(version)}`);
    }
    if (!isTimelineData(data, new Set())) {
      throw new Error(`transformed timeline item ${kind} data must be JSON-compatible`);
    }
    return { id, kind, version, data };
  }

  return function (transform, item, phase) {
    const output = transform({ item: freeze(parse(item)), phase });
    if (output === undefined) return undefined;
    if (!output || typeof output !== "object") {
      throw new Error("transform must return an object containing items");
    }
    const { items } = output;
    if (!Array.isArray(items)) throw new Error("transform result items must be an array");
    return stringify(items.map(parseItem));
  };
})();
