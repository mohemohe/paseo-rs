// Upstream `plugins/notification-open.ts`.
(function () {
  "use strict";
  const { parse } = JSON;

  function freeze(value) {
    if (value !== null && typeof value === "object") {
      for (const child of Object.values(value)) freeze(child);
      Object.freeze(value);
    }
    return value;
  }

  return async function (handlers, { context: _, ...capabilities }, notificationId, data, warn) {
    const event = Object.freeze({
      type: "opened",
      notificationId,
      data: data === undefined ? undefined : freeze(parse(data)),
    });
    const context = { ...capabilities, event };
    let handled = false;
    for (const handler of handlers) {
      try {
        await handler(context);
        handled = true;
      } catch (error) {
        warn(error);
      }
    }
    return handled;
  };
})();
