#!/usr/bin/env node
"use strict";

const { spawn } = require("child_process");

const PLATFORM_PACKAGES = {
  "darwin-arm64": "@defrex/autobuild-darwin-arm64",
  "darwin-x64": "@defrex/autobuild-darwin-x64",
  "linux-x64": "@defrex/autobuild-linux-x64",
  "linux-arm64": "@defrex/autobuild-linux-arm64",
};

const RELEASES_URL = "https://github.com/defrex/autobuild/releases";
const FORWARDED_SIGNALS = ["SIGINT", "SIGTERM", "SIGHUP"];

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

  const child = spawn(binPath, process.argv.slice(2), {
    stdio: "inherit",
  });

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

  const cleanupSignalHandlers = () => {
    for (const [signal, handler] of signalHandlers.entries()) {
      process.removeListener(signal, handler);
    }
    signalHandlers.clear();
  };

  child.on("error", (err) => {
    cleanupSignalHandlers();
    process.stderr.write(
      `Error: Failed to execute Autobuild binary at "${binPath}": ${err.message}\n`
    );
    process.exit(1);
  });

  child.on("exit", (code, signal) => {
    cleanupSignalHandlers();
    if (signal) {
      try {
        process.kill(process.pid, signal);
      } catch (_) {
        process.exit(1);
      }
      return;
    }
    process.exit(code ?? 1);
  });
}

main();
