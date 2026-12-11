#!/usr/bin/env node

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const SCRIPT_DIR = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(SCRIPT_DIR, "..");

const SEMVER_RE =
  /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-((?:0|[1-9]\d*|\d*[a-zA-Z-][0-9a-zA-Z-]*)(?:\.(?:0|[1-9]\d*|\d*[a-zA-Z-][0-9a-zA-Z-]*))*))?$/;

const TARGETS = [
  {
    target: "aarch64-apple-darwin",
    pkgName: "@defrex/autobuild-darwin-arm64",
    subdir: "autobuild-darwin-arm64",
    os: ["darwin"],
    cpu: ["arm64"],
    label: "macOS (Apple Silicon / arm64)",
  },
  {
    target: "x86_64-apple-darwin",
    pkgName: "@defrex/autobuild-darwin-x64",
    subdir: "autobuild-darwin-x64",
    os: ["darwin"],
    cpu: ["x64"],
    label: "macOS (Intel / x64)",
  },
  {
    target: "x86_64-unknown-linux-musl",
    pkgName: "@defrex/autobuild-linux-x64",
    subdir: "autobuild-linux-x64",
    os: ["linux"],
    cpu: ["x64"],
    label: "Linux (x64 static musl)",
  },
  {
    target: "aarch64-unknown-linux-musl",
    pkgName: "@defrex/autobuild-linux-arm64",
    subdir: "autobuild-linux-arm64",
    os: ["linux"],
    cpu: ["arm64"],
    label: "Linux (arm64 static musl)",
  },
];

// Companion adapters ship beside `ab` in every platform package; `ab`
// resolves each as a sibling of its own executable.
//   - ab-tickets-github: GitHub Issues ticket adapter
//   - ab-tickets-linear: Linear ticket adapter
//   - ab-forge-github:   GitHub forge (pull request) adapter
const COMPANION_BINS = ["ab-tickets-github", "ab-tickets-linear", "ab-forge-github"];

const TARGET_BY_TRIPLE = new Map(TARGETS.map((entry) => [entry.target, entry]));

const HOST_TARGET_MAP = {
  "darwin-arm64": "aarch64-apple-darwin",
  "darwin-x64": "x86_64-apple-darwin",
  "linux-x64": "x86_64-unknown-linux-musl",
  "linux-arm64": "aarch64-unknown-linux-musl",
};

function printUsage() {
  process.stdout.write(
    `Usage: stage-npm-packages.mjs --version <semver> [options]\n\n` +
      `Options:\n` +
      `  --version <semver>          Exact SemVer 2.0.0 version without leading 'v' or '+build' (required)\n` +
      `  --out-dir <dir>             Output directory (default: dist/npm)\n` +
      `  --artifacts-dir <dir>       Directory containing <target>/ab and <target>/<companion> binaries\n` +
      `  --binary <target>=<path>    Explicit \`ab\` path for a Rust target (repeatable)\n` +
      `  --host-binary <path>        \`ab\` path mapped to the current host platform/arch\n` +
      `  --dry-run                   Local test mode: stub missing targets (private: true) and symlink node_modules\n` +
      `  -h, --help                  Show this help text\n` +
      `\n` +
      `Every \`ab\` is staged with its sibling companion adapters (${COMPANION_BINS.join(", ")}),\n` +
      `each the file of that name in the same directory as \`ab\`. Strict mode fails if any\n` +
      `companion is missing; --dry-run stages a placeholder instead.\n`
  );
}

function fail(message) {
  process.stderr.write(`Error: ${message}\n`);
  process.exit(1);
}

function parseArgs(argv) {
  const opts = {
    version: null,
    outDir: "dist/npm",
    artifactsDir: null,
    explicitBinaries: [],
    hostBinary: null,
    dryRun: false,
  };

  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    switch (arg) {
      case "-h":
      case "--help":
        printUsage();
        process.exit(0);
        break;
      case "--version":
        if (i + 1 >= argv.length) fail("--version requires a value");
        opts.version = argv[++i];
        break;
      case "--out-dir":
        if (i + 1 >= argv.length) fail("--out-dir requires a value");
        opts.outDir = argv[++i];
        break;
      case "--artifacts-dir":
        if (i + 1 >= argv.length) fail("--artifacts-dir requires a value");
        opts.artifactsDir = argv[++i];
        break;
      case "--binary": {
        if (i + 1 >= argv.length) fail("--binary requires <target>=<path>");
        const raw = argv[++i];
        const eqIdx = raw.indexOf("=");
        if (eqIdx <= 0 || eqIdx === raw.length - 1) {
          fail(`Invalid --binary argument "${raw}"; expected <target>=<path>`);
        }
        const target = raw.slice(0, eqIdx);
        const binPath = raw.slice(eqIdx + 1);
        if (!TARGET_BY_TRIPLE.has(target)) {
          fail(
            `Unknown target "${target}". Valid targets: ${TARGETS.map((t) => t.target).join(", ")}`
          );
        }
        opts.explicitBinaries.push({ target, binPath });
        break;
      }
      case "--host-binary":
        if (i + 1 >= argv.length) fail("--host-binary requires a path");
        opts.hostBinary = argv[++i];
        break;
      case "--dry-run":
        opts.dryRun = true;
        break;
      default:
        fail(`Unknown argument: ${arg}`);
    }
  }

  return opts;
}

function assertRegularFile(filePath, label) {
  let stat;
  try {
    stat = fs.statSync(filePath);
  } catch (_) {
    fail(`${label} does not exist: ${filePath}`);
  }
  if (!stat.isFile()) {
    fail(`${label} is not a regular file: ${filePath}`);
  }
}

function resolveBinaries(opts) {
  const binaries = new Map();

  if (opts.artifactsDir !== null) {
    const artifactsRoot = path.resolve(opts.artifactsDir);
    let stat;
    try {
      stat = fs.statSync(artifactsRoot);
    } catch (_) {
      fail(`--artifacts-dir does not exist: ${artifactsRoot}`);
    }
    if (!stat.isDirectory()) {
      fail(`--artifacts-dir is not a directory: ${artifactsRoot}`);
    }
    for (const entry of TARGETS) {
      const candidate = path.join(artifactsRoot, entry.target, "ab");
      if (fs.existsSync(candidate)) {
        assertRegularFile(candidate, `Artifact binary for ${entry.target}`);
        binaries.set(entry.target, candidate);
      }
    }
  }

  if (opts.hostBinary !== null) {
    const hostKey = `${process.platform}-${process.arch}`;
    const hostTarget = HOST_TARGET_MAP[hostKey];
    if (!hostTarget) {
      fail(
        `Current host "${hostKey}" is not one of the supported targets: ${Object.keys(HOST_TARGET_MAP).join(", ")}`
      );
    }
    const resolved = path.resolve(opts.hostBinary);
    assertRegularFile(resolved, `Host binary for ${hostTarget}`);
    binaries.set(hostTarget, resolved);
  }

  for (const { target, binPath } of opts.explicitBinaries) {
    const resolved = path.resolve(binPath);
    assertRegularFile(resolved, `Binary for ${target}`);
    binaries.set(target, resolved);
  }

  return binaries;
}

/**
 * The companion adapter binaries beside each resolved `ab`, when present:
 * a map of target -> (map of companion bin name -> path).
 */
function resolveCompanions(binaries) {
  const companions = new Map();
  for (const [target, abPath] of binaries) {
    const found = new Map();
    for (const bin of COMPANION_BINS) {
      const candidate = path.join(path.dirname(abPath), bin);
      if (fs.existsSync(candidate)) {
        assertRegularFile(candidate, `Companion ${bin} for ${target}`);
        found.set(bin, candidate);
      }
    }
    companions.set(target, found);
  }
  return companions;
}

function writeJson(filePath, data) {
  fs.writeFileSync(filePath, `${JSON.stringify(data, null, 2)}\n`, "utf8");
}

function makePlatformReadme(entry) {
  return (
    `# \`${entry.pkgName}\`\n\n` +
    `Prebuilt Autobuild 2.0 native binaries for ${entry.label} (\`${entry.target}\`): ` +
    `\`bin/ab\` and its companion adapters \`bin/ab-tickets-github\` (GitHub Issues tickets), ` +
    `\`bin/ab-tickets-linear\` (Linear tickets) and \`bin/ab-forge-github\` (GitHub forge / pull requests).\n\n` +
    `This package is an internal optional dependency of [\`@defrex/autobuild\`](https://github.com/defrex/autobuild). ` +
    `Install \`@defrex/autobuild\` instead of installing this package directly.\n`
  );
}

function makePlaceholderBinary(target, name = "ab") {
  return (
    `#!/bin/sh\n` +
    `echo "Error: autobuild --dry-run placeholder ${name} binary for ${target} (not a real build)" >&2\n` +
    `exit 1\n`
  );
}

function main() {
  const opts = parseArgs(process.argv.slice(2));

  if (!opts.version) {
    fail("--version is required");
  }
  if (!SEMVER_RE.test(opts.version)) {
    fail(
      `Invalid SemVer 2.0.0 version "${opts.version}" (expected MAJOR.MINOR.PATCH[-PRERELEASE], without leading 'v' or '+build')`
    );
  }

  const licenseSrc = path.join(REPO_ROOT, "LICENSE");
  const wrapperTemplateDir = path.join(REPO_ROOT, "npm", "autobuild");
  const wrapperPkgTemplate = path.join(wrapperTemplateDir, "package.json");
  const wrapperBinSrc = path.join(wrapperTemplateDir, "bin", "ab.js");
  const wrapperReadmeSrc = path.join(wrapperTemplateDir, "README.md");

  assertRegularFile(licenseSrc, "Root LICENSE");
  assertRegularFile(wrapperPkgTemplate, "Wrapper package.json template");
  assertRegularFile(wrapperBinSrc, "Wrapper bin/ab.js");
  assertRegularFile(wrapperReadmeSrc, "Wrapper README.md");

  const binaries = resolveBinaries(opts);
  const missingTargets = TARGETS.filter((entry) => !binaries.has(entry.target)).map(
    (entry) => entry.target
  );

  if (!opts.dryRun && missingTargets.length > 0) {
    fail(
      `Missing required target binaries in strict mode: ${missingTargets.join(", ")}. ` +
        `Provide all 4 targets via --artifacts-dir / --binary, or pass --dry-run for local verification.`
    );
  }

  const companions = resolveCompanions(binaries);
  const missingCompanions = [];
  for (const target of binaries.keys()) {
    const found = companions.get(target);
    for (const bin of COMPANION_BINS) {
      if (!found.has(bin)) missingCompanions.push({ bin, target });
    }
  }
  const describeMissing = (missing) =>
    missing.map(({ bin, target }) => `${bin} (${target})`).join(", ");
  if (!opts.dryRun && missingCompanions.length > 0) {
    fail(
      `Missing companion binaries next to ab in strict mode: ${describeMissing(missingCompanions)}. ` +
        `Place ${COMPANION_BINS.join(", ")} in the same directory as each ab binary, or pass --dry-run for local verification.`
    );
  }

  const outDir = path.resolve(opts.outDir);
  if (fs.existsSync(path.join(outDir, "package.json"))) {
    fail(
      `Refusing to stage into ${outDir}: directory contains a package.json (pass a dedicated staging directory via --out-dir).`
    );
  }
  fs.mkdirSync(outDir, { recursive: true });

  // Clean any previously staged package directories or dry-run node_modules links.
  fs.rmSync(path.join(outDir, "autobuild"), { recursive: true, force: true });
  fs.rmSync(path.join(outDir, "node_modules"), { recursive: true, force: true });
  for (const entry of TARGETS) {
    fs.rmSync(path.join(outDir, entry.subdir), { recursive: true, force: true });
  }

  // Stage wrapper package (@defrex/autobuild)
  const wrapperPkg = JSON.parse(fs.readFileSync(wrapperPkgTemplate, "utf8"));
  if (wrapperPkg.scripts && Object.keys(wrapperPkg.scripts).length > 0) {
    fail("npm/autobuild/package.json must not define any scripts (especially postinstall)");
  }
  wrapperPkg.version = opts.version;
  wrapperPkg.optionalDependencies = {};
  for (const entry of TARGETS) {
    wrapperPkg.optionalDependencies[entry.pkgName] = opts.version;
  }

  const wrapperOutDir = path.join(outDir, "autobuild");
  const wrapperOutBinDir = path.join(wrapperOutDir, "bin");
  fs.mkdirSync(wrapperOutBinDir, { recursive: true });
  writeJson(path.join(wrapperOutDir, "package.json"), wrapperPkg);
  const wrapperOutBin = path.join(wrapperOutBinDir, "ab.js");
  fs.copyFileSync(wrapperBinSrc, wrapperOutBin);
  fs.chmodSync(wrapperOutBin, 0o755);
  fs.copyFileSync(wrapperReadmeSrc, path.join(wrapperOutDir, "README.md"));
  fs.copyFileSync(licenseSrc, path.join(wrapperOutDir, "LICENSE"));

  // Stage all 4 platform packages
  for (const entry of TARGETS) {
    const pkgOutDir = path.join(outDir, entry.subdir);
    const pkgOutBinDir = path.join(pkgOutDir, "bin");
    fs.mkdirSync(pkgOutBinDir, { recursive: true });

    const realBinary = binaries.get(entry.target);
    const isPlaceholder = !realBinary;
    const binDest = path.join(pkgOutBinDir, "ab");

    if (realBinary) {
      fs.copyFileSync(realBinary, binDest);
    } else {
      fs.writeFileSync(binDest, makePlaceholderBinary(entry.target), "utf8");
    }
    fs.chmodSync(binDest, 0o755);

    const found = companions.get(entry.target) ?? new Map();
    let hasPlaceholderCompanion = false;
    for (const bin of COMPANION_BINS) {
      const companion = found.get(bin);
      const companionDest = path.join(pkgOutBinDir, bin);
      if (companion) {
        fs.copyFileSync(companion, companionDest);
      } else {
        fs.writeFileSync(companionDest, makePlaceholderBinary(entry.target, bin), "utf8");
        hasPlaceholderCompanion = true;
      }
      fs.chmodSync(companionDest, 0o755);
    }

    const platformPkg = {
      name: entry.pkgName,
      version: opts.version,
      description: `Prebuilt Autobuild 2.0 binaries (ab, ${COMPANION_BINS.join(", ")}) for ${entry.label}`,
      license: "Apache-2.0",
      repository: {
        type: "git",
        url: "https://github.com/defrex/autobuild.git",
      },
      homepage: "https://github.com/defrex/autobuild",
      os: entry.os,
      cpu: entry.cpu,
      preferUnplugged: true,
      files: ["bin/ab", ...COMPANION_BINS.map((bin) => `bin/${bin}`), "LICENSE", "README.md"],
      publishConfig: {
        access: "public",
      },
    };
    if (isPlaceholder || hasPlaceholderCompanion) {
      platformPkg.private = true;
    }

    writeJson(path.join(pkgOutDir, "package.json"), platformPkg);
    fs.copyFileSync(licenseSrc, path.join(pkgOutDir, "LICENSE"));
    fs.writeFileSync(path.join(pkgOutDir, "README.md"), makePlatformReadme(entry), "utf8");
  }

  // In --dry-run mode, create sibling node_modules/@defrex/<subdir> symlinks
  // outside every package directory so `node <out-dir>/autobuild/bin/ab.js`
  // immediately resolves the staged platform package without polluting `npm pack`.
  if (opts.dryRun) {
    const scopeDir = path.join(outDir, "node_modules", "@defrex");
    fs.mkdirSync(scopeDir, { recursive: true });
    for (const entry of TARGETS) {
      const linkPath = path.join(scopeDir, entry.subdir);
      const linkTarget = path.join("..", "..", entry.subdir);
      fs.symlinkSync(linkTarget, linkPath, "dir");
    }
  }

  const modeLabel = opts.dryRun ? "dry-run" : "strict";
  process.stdout.write(
    `Staged 5 npm packages for @defrex/autobuild@${opts.version} (${modeLabel} mode) in ${outDir}\n`
  );
  if (opts.dryRun && missingTargets.length > 0) {
    process.stdout.write(
      `Placeholder packages (marked "private": true): ${missingTargets.join(", ")}\n`
    );
  }
  if (opts.dryRun && missingCompanions.length > 0) {
    process.stdout.write(
      `Placeholder companions (marked "private": true): ${describeMissing(missingCompanions)}\n`
    );
  }
}

main();
