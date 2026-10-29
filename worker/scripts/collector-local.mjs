// Wrangler's CLI enables DevTools; its API can disable the inspector entirely.
import { unstable_DevEnv as DevEnv } from "wrangler";
import { lstatSync, mkdirSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { isAbsolute, join, resolve } from "node:path";

function collectorStateDirectory() {
  const configured = process.env.GENTLY_COLLECTOR_STATE_DIR;
  if (configured === undefined) {
    return fileURLToPath(new URL("../.wrangler/state", import.meta.url));
  }
  if (!isAbsolute(configured) || resolve(configured) !== configured) {
    throw new Error("collector state directory must be an absolute normalized path");
  }
  let current = "/";
  const components = configured.split("/").filter(Boolean);
  for (let index = 0; index < components.length; index += 1) {
    current = join(current, components[index]);
    try {
      lstatSync(current);
    } catch (error) {
      if (error.code !== "ENOENT") throw error;
      mkdirSync(current, { mode: 0o700 });
    }
    const metadata = lstatSync(current);
    if (metadata.isSymbolicLink() || !metadata.isDirectory()) {
      throw new Error("collector state directory contains an unsafe path component");
    }
    if (index === components.length - 1 &&
        (metadata.uid !== process.getuid() || (metadata.mode & 0o777) !== 0o700)) {
      throw new Error("collector state directory must be private and owned by this user");
    }
  }
  if (components.length === 0) {
    throw new Error("collector state directory cannot be the filesystem root");
  }
  return configured;
}

const runtime = new DevEnv();
let signalStopped;
const stopped = new Promise((resolve) => { signalStopped = () => resolve("stopped"); });
for (const signal of ["SIGINT", "SIGTERM"]) {
  process.on(signal, signalStopped);
}
let signalFailure;
const failed = new Promise((resolve) => { signalFailure = () => resolve("failed"); });
runtime.on("error", signalFailure);
let startupTimer;
const timedOut = new Promise((resolve) => {
  startupTimer = setTimeout(() => resolve("failed"), 30_000);
});

try {
  const starting = runtime.startWorker({
    config: fileURLToPath(new URL("../wrangler.local.toml", import.meta.url)),
    envFiles: ["/dev/null"],
    sendMetrics: false,
    dev: {
      remote: false,
      inspector: false,
      server: { hostname: "127.0.0.1", port: 8787 },
      persist: collectorStateDirectory(),
      liveReload: false,
      // Serve the code this process started with: a checkout or edit must not
      // swap the Worker under a database migrated for different code.
      watch: false,
      enableContainers: false,
      generateTypes: false,
      logLevel: "none",
    },
  }).then(async (worker) => {
    await worker.ready;
    if (await worker.inspectorUrl !== undefined) {
      throw new Error("Inspector must be disabled");
    }
    return "ready";
  });
  const result = await Promise.race([starting, stopped, failed, timedOut]);
  clearTimeout(startupTimer);
  if (result === "failed" || result === "ready" && await Promise.race([stopped, failed]) === "failed") {
    throw new Error("Local Worker failed");
  }
} catch {
  // Dependency errors may contain binding values; report only a fixed message.
  console.error("Gently local Worker failed; diagnostic values withheld.");
  process.exitCode = 1;
} finally {
  clearTimeout(startupTimer);
  // Worker.dispose() waits for readiness, which need not settle on startup failure.
  // Teardown the underlying runtime instead, with a bound so the supervisor can
  // reap the entire process group even if a dependency's cleanup hangs.
  const cleanupTimer = setTimeout(() => {
    console.error("Gently local Worker cleanup timed out; diagnostic values withheld.");
    process.exit(1);
  }, 5_000);
  try {
    await runtime.teardown();
  } catch {
    console.error("Gently local Worker cleanup failed; diagnostic values withheld.");
    process.exitCode = 1;
  } finally {
    clearTimeout(cleanupTimer);
  }
}
