((nativeStored, nativePersist, nativeChanged) => {
  // Mirrors upstream PluginSettingsStore (server/src/server/plugins/settings/index.ts).
  // File access, the sha256 revision and the change event are native.
  let queue = Promise.resolve();
  const serial = (work) => {
    const pending = queue.then(work);
    queue = pending.catch(() => undefined);
    return pending;
  };

  function message(error) {
    if (error && error.name === "ZodError" && Array.isArray(error.issues))
      return error.issues.map((issue) => issue.message).join("\n");
    return error instanceof Error ? error.message : String(error);
  }

  function parseEnvelope(raw) {
    const envelope = JSON.parse(raw);
    if (!envelope || typeof envelope !== "object" || Array.isArray(envelope))
      throw new Error("Invalid settings envelope");
    if (!Number.isSafeInteger(envelope.version) || envelope.version <= 0)
      throw new Error("Invalid settings version");
    if (!Object.prototype.hasOwnProperty.call(envelope, "values"))
      throw new Error("Invalid settings values");
    return { version: envelope.version, values: envelope.values };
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

  function copyState(state) {
    if (state.status === "invalid") return { ...state };
    return { ...state, values: JSON.parse(JSON.stringify(state.values)) };
  }

  function reportListenerError(id, error) {
    console.error(`Plugin settings subscriber failed for ${id}`, error);
  }

  const persist = (definition, values) =>
    nativePersist(definition.id, JSON.stringify({ version: definition.version, values }));

  return function register(definition) {
    const listeners = new Set();
    const notify = (state) => {
      for (const listener of listeners) {
        try {
          Promise.resolve(listener(copyState(state))).catch((error) =>
            reportListenerError(definition.id, error),
          );
        } catch (error) {
          reportListenerError(definition.id, error);
        }
      }
    };

    async function read() {
      const stored = nativeStored(definition.id);
      try {
        const envelope = stored.raw === null ? null : parseEnvelope(stored.raw);
        let values = envelope?.values ?? {};
        if (envelope && envelope.version !== definition.version) {
          if (envelope.version > definition.version)
            throw new Error("Settings were saved by a newer plugin version");
          if (typeof definition.migrate !== "function")
            throw new Error(`Settings version ${envelope.version} requires a migration`);
          values = await definition.migrate(values, envelope.version);
        }
        const parsed = await definition.schema.parseAsync(values);
        requireJson(parsed);
        const migrated = envelope !== null && envelope.version !== definition.version;
        const revision = migrated ? persist(definition, parsed) : stored.revision;
        const result = { status: "ready", values: parsed, revision };
        if (migrated) {
          notify(result);
          nativeChanged(definition.id);
        }
        return result;
      } catch (error) {
        return { status: "invalid", revision: stored.revision, error: message(error) };
      }
    }

    async function write(revision, values, intent) {
      const stored = nativeStored(definition.id);
      if (stored.revision !== revision)
        return {
          status: "conflict",
          error: "Settings changed on another client. Reload before saving again.",
        };
      let parsed;
      try {
        if (intent === "save" && stored.raw !== null) {
          const envelope = parseEnvelope(stored.raw);
          if (envelope.version !== definition.version)
            throw new Error("Reload or reset settings before saving a different schema version");
        }
        parsed = await definition.schema.parseAsync(values);
        requireJson(parsed);
      } catch (error) {
        return { status: "invalid", error: message(error) };
      }
      const nextRevision = persist(definition, parsed);
      notify({ status: "ready", values: parsed, revision: nextRevision });
      nativeChanged(definition.id);
      return { status: "saved", values: parsed, revision: nextRevision };
    }

    const readSerial = () => serial(read);
    return {
      settings: {
        read: readSerial,
        subscribe(listener) {
          listeners.add(listener);
          return () => {
            listeners.delete(listener);
          };
        },
      },
      read: readSerial,
      write: (input) => serial(() => write(input.revision, input.values, "save")),
      reset: (input) => serial(() => write(input.revision, {}, "reset")),
    };
  };
})
