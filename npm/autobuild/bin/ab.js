#!/usr/bin/env node
"use strict";

const { spawn, execFileSync } = require("child_process");
const path = require("path");

const PLATFORM_PACKAGES = {
  "darwin-arm64": "@defrex/autobuild-darwin-arm64",
  "darwin-x64": "@defrex/autobuild-darwin-x64",
  "linux-x64": "@defrex/autobuild-linux-x64",
  "linux-arm64": "@defrex/autobuild-linux-arm64",
};

const RELEASES_URL = "https://github.com/defrex/autobuild/releases";
const FORWARDED_SIGNALS = ["SIGINT", "SIGTERM", "SIGHUP"];

// `ab up` exits with this code to ask for a restart on the freshly installed binary (ADR 021).
const AB_EXIT_RESTART = 75;
// Loop guard, same rule as the Rust side: a restart within RAPID_RESTART_MS of the child's start
// is rapid, and the wrapper stops after MAX_RAPID_RESTARTS rapid restarts in a row.
const RAPID_RESTART_MS = 30000;
const MAX_RAPID_RESTARTS = 3;

// Re-resolves the wrapper package fresh from the install anchor, then the platform package from
// that wrapper's real directory. Runs in a fresh `node` process (`node -e <src> <anchor> <pkg>`)
// so Node's module caches can never return a stale path. Kept byte-identical to
// `src/restart/npm_resolve.js`, which the `ab up` probe runs.
const RESOLVER_SOURCE = `"use strict";
const path = require("path");
const [anchor, pkg] = process.argv.slice(1);
const entry = require.resolve("@defrex/autobuild/bin/ab.js", { paths: [anchor] });
const bin = require.resolve(pkg + "/bin/ab", { paths: [path.dirname(entry)] });
console.log(JSON.stringify({ entry: entry, bin: bin }));
`;

// The project (or global prefix) this wrapper was installed into, from the launch path as typed
// (`process.argv[1]`, not realpath'd), falling back to this file. Under pnpm/bun content-addressed
// stores the anchor is the directory above `node_modules/.pnpm` / `node_modules/.bun`; otherwise
// it is the directory above the last `node_modules` segment.
function installAnchor(candidates) {
  for (const candidate of candidates) {
    if (!candidate) continue;
    const segs = path.resolve(candidate).split(path.sep);
    if (!segs.includes("node_modules")) continue;
    let cut = -1;
    for (let i = 0; i + 1 < segs.length; i++) {
      if (segs[i] === "node_modules" && (segs[i + 1] === ".pnpm" || segs[i + 1] === ".bun")) {
        cut = i;
        break;
      }
    }
    if (cut === -1) cut = segs.lastIndexOf("node_modules");
    return segs.slice(0, cut).join(path.sep) || path.sep;
  }
  return path.dirname(__filename);
}

function resolveFresh(anchor, pkg) {
  const out = execFileSync(process.execPath, ["-e", RESOLVER_SOURCE, anchor, pkg], {
    encoding: "utf8",
    stdio: ["ignore", "pipe", "pipe"],
    timeout: 10000,
  });
  const bin = JSON.parse(out).bin;
  if (typeof bin !== "string" || bin === "") throw new Error("resolver printed no binary path");
  return bin;
}

function resolverError(err) {
  const stderr = err && err.stderr ? String(err.stderr) : "";
  const line = stderr.split("\n").find((l) => /Error/.test(l));
  if (line) return line.trim();
  return String((err && err.message) || err).split("\n")[0];
}

function main() {
  const key = `${process.platform}-${process.arch}`;
  const pkg = PLATFORM_PACKAGES[key];

  if (!pkg) {
    const supported = Object.keys(PLATFORM_PACKAGES).join(", ");
    process.stderr.write(
      `Error: @defrex/autobuild does not ship a prebuilt binary for platform "${process.platform}" and architecture "${process.arch}".\n` +
        `Supported platforms: ${supported}.\n` +
        `Check available downloads or build from source at: ${RELEASES_URL}\n`
    );
    process.exit(1);
    return;
  }

  let binPath;
  try {
    binPath = require.resolve(`${pkg}/bin/ab`);
  } catch (err) {
    process.stderr.write(
      `Error: Could not find the platform binary package "${pkg}" for ${key}.\n` +
        `Common causes:\n` +
        `  - Dependencies were installed with --no-optional or --omit=optional.\n` +
        `  - node_modules was installed on a different OS or CPU architecture (e.g. host vs container).\n` +
        `Fix: reinstall @defrex/autobuild on this platform with optional dependencies enabled (e.g. "npm install" or "bun install").\n` +
        `Standalone binaries are also available at: ${RELEASES_URL}\n`
    );
    if (err && err.code && err.code !== "MODULE_NOT_FOUND") {
      process.stderr.write(`Details: ${err.message}\n`);
    }
    process.exit(1);
    return;
  }

  const anchor = installAnchor([process.argv[1], __filename]);
  const args = process.argv.slice(2);
  const fs = require("fs");
  const dir = fs.mkdtempSync(path.join(require("os").tmpdir(), "ab-restart-"));
  const cleanup = () => fs.rmSync(dir, { recursive: true, force: true });
  process.once("exit", cleanup);
  const restartArgs = [];
  for (let i = 0; i < args.length; i++) {
    if (args[i] === "--handoff-from") i++;
    else if (!args[i].startsWith("--handoff-from=")) restartArgs.push(args[i]);
  }

  const spawnChild = (bin, restarts) => {
    const env = {
      ...process.env,
      AB_RESTART_RECORD: path.join(dir, "record"),
      AB_NPM_WRAPPER: "1",
      AB_NPM_WRAPPER_NODE: process.execPath,
      AB_NPM_WRAPPER_ANCHOR: anchor,
      AB_NPM_WRAPPER_PKG: pkg,
    };
    if (restarts > 0) {
      env.AB_RESTART_COUNT = String(restarts);
    } else {
      delete env.AB_RESTART_COUNT;
    }
    const startedAt = Date.now();
    // A fast child can announce readiness before spawn returns. Register first
    // so signals queue until Node resumes the event loop with child assigned.
    const signalHandlers = new Map();
    for (const signal of FORWARDED_SIGNALS) {
      const handler = () => {
        try {
          child.kill(signal);
        } catch (_) {
          // Child may have already exited.
        }
      };
      signalHandlers.set(signal, handler);
      process.on(signal, handler);
    }

    const child = spawn(bin, restarts ? restartArgs : args, { stdio: "inherit", env });

    const cleanupSignalHandlers = () => {
      for (const [signal, handler] of signalHandlers.entries()) {
        process.removeListener(signal, handler);
      }
      signalHandlers.clear();
    };

    child.on("error", (err) => {
      cleanupSignalHandlers();
      process.stderr.write(
        `Error: Failed to execute Autobuild binary at "${bin}": ${err.message}\n`
      );
      process.exit(1);
    });

    child.on("exit", (code, signal) => {
      cleanupSignalHandlers();
      if (signal) {
        cleanup();
        try {
          process.kill(process.pid, signal);
        } catch (_) {
          process.exit(1);
        }
        return;
      }
      if (code === AB_EXIT_RESTART) {
        const rapid = Date.now() - startedAt < RAPID_RESTART_MS;
        if (rapid && restarts >= MAX_RAPID_RESTARTS) {
          process.stderr.write(
            `ab: restart loop detected: ${restarts} restarts in a row, each within ${RAPID_RESTART_MS / 1000}s of starting; not restarting again. Fix the problem and run "ab up" again.\n`
          );
          process.exit(1);
          return;
        }
        let next;
        try {
          next = resolveFresh(anchor, pkg);
        } catch (err) {
          process.stderr.write(
            `ab: restart failed: could not re-resolve ${pkg} from ${anchor}: ${resolverError(err)}. Run "ab up" again.\n`
          );
          process.exit(1);
          return;
        }
        spawnChild(next, (rapid ? restarts : 0) + 1);
        return;
      }
      process.exit(code ?? 1);
    });
  };

  spawnChild(binPath, 0);
}

main();
