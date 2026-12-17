if (typeof URL.parse !== "function") {
  URL.parse = (input, base) => {
    try {
      return base !== undefined ? new URL(input, base) : new URL(input);
    } catch {
      return null;
    }
  };
}
const { runCli } = await import("./dsh-node/node_modules/@deepseek-ai/dsh/lib/bin.js");
await runCli();
