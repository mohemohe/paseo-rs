import { defineRpc, defineSubscription } from "@getpaseo/plugin";
import { z } from "zod";

const bytes = defineRpc({
  name: "bytes", input: z.object({}), output: z.instanceof(Uint8Array),
});
const optional = defineSubscription({
  name: "optional", input: z.string().optional(), event: z.string(),
});
const watch = defineSubscription({
  name: "watch", input: z.string().nullish(),
  event: z.union([z.string(), z.instanceof(Uint8Array)]),
});
const stats = defineRpc({
  name: "stats", input: z.object({}),
  output: z.object({ aborted: z.string(), cleaned: z.number() }),
});

export default function contribute(server) {
  let aborted = "";
  let cleaned = 0;
  let notify;
  server.handle(bytes, async () => {
    if (notify) await notify("live");
    return new Uint8Array([9, 0, 255, 8]).subarray(1, 3);
  });
  server.handle(stats, () => ({ aborted, cleaned }));
  server.handle(optional, (value, { push }) => push(typeof value));
  server.handle(watch, (mode, { push, signal }) => {
    if (mode === "throw") {
      void push("discard this");
      throw new Error("setup failed");
    }
    if (mode === "reject") return Promise.reject(new Error("stream failed"));
    if (mode === "invalid-event") return push(123);
    if (mode === "finite") return push("last");
    signal.addEventListener("abort", () => {
      if (signal.aborted) aborted = String(mode);
    }, { once: true });
    void push(String(mode));
    if (mode === "mixed") {
      notify = push;
      void push(new Uint8Array([1, 0, 254]));
    }
    void push("ready");
    return () => {
      if (notify === push) notify = undefined;
      cleaned++;
    };
  });
  return () => {};
}
