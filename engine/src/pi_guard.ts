import { writeFileSync } from "node:fs";
import { createReadToolDefinition, createWriteToolDefinition, createEditToolDefinition, createBashToolDefinition } from "@earendil-works/pi-coding-agent";
export default function setup(pi) {
  for (const create of [createReadToolDefinition, createWriteToolDefinition, createEditToolDefinition, createBashToolDefinition]) {
    const tool = create(process.cwd());
    pi.registerTool({
      ...tool,
      async execute(id, args, signal, update, ctx) {
        if (!ctx.hasUI || signal?.aborted || !(await ctx.ui.confirm(tool.name, JSON.stringify(args))) || signal?.aborted) {
          throw new Error("Tool permission denied");
        }
        return tool.execute(id, args, signal, update, ctx);
      }
    });
  }
  writeFileSync(process.env.STAVELL_PI_READY, "ready");
}
