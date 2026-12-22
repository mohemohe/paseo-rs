import type { PluginServerContext } from "@getpaseo/plugin/server";
import { createGreeting } from "./server/greeting";

export default function contribute(server: PluginServerContext) {
  server.addHook("agent.create.after", async ({ agent }) => {
    console.log(createGreeting(agent.id));
  });
  return () => {};
}
