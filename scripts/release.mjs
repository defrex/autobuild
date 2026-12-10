#!/usr/bin/env node

import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";

const SEMVER_RE =
  /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-((?:0|[1-9]\d*|\d*[a-zA-Z-][0-9a-zA-Z-]*)(?:\.(?:0|[1-9]\d*|\d*[a-zA-Z-][0-9a-zA-Z-]*))*))?$/;

const PLATFORM_PACKAGES = [
  "@defrex/autobuild-darwin-arm64",
  "@defrex/autobuild-darwin-x64",
  "@defrex/autobuild-linux-x64",
  "@defrex/autobuild-linux-arm64",
];

function printUsage() {
  process.stdout.write(
    `Usage:\n` +
      `  release.mjs <version> [--dry-run] [--push] [--branch <name>] [--repo-dir <dir>]\n` +
      `  release.mjs --verify-tag <tag> [--repo-dir <dir>]\n` +
      `  release.mjs --print-version [--repo-dir <dir>]\n` +
      `  release.mjs --next-alpha-version [--check-npm] [--repo-dir <dir>]\n` +
      `  release.mjs --stamp-version <version> [--repo-dir <dir>]\n\n` +
      `Options:\n` +
      `  --dry-run                  Preview release changes without modifying files, commits, or tags\n` +
      `  --push                     Execute "git push --atomic origin <branch> v<version>" after tagging\n` +
      `  --branch <name>            Expected release branch (default: main)\n` +
      `  --verify-tag <tag>         Verify <tag> matches Cargo.toml and npm/autobuild/package.json\n` +
      `  --print-version            Print [package].version from Cargo.toml\n` +
      `  --next-alpha-version       Compute next sequential <base>-alpha.<N> version from Cargo.toml and tags\n` +
      `  --check-npm                With --next-alpha-version, also check published npm versions as a floor\n` +
      `  --stamp-version <version>  Update Cargo.toml, Cargo.lock, and npm/autobuild/package.json without committing\n` +
      `  --repo-dir <dir>           Repository directory (default: current working directory)\n` +
      `  -h, --help                 Show this help text\n`
  );
}

function fail(message) {
  process.stderr.write(`Error: ${message}\n`);
  process.exit(1);
}

function parseArgs(argv) {
  const opts = {
    version: null,
    dryRun: false,
    push: false,
    branch: "main",
    verifyTag: null,
    printVersion: false,
    nextAlphaVersion: false,
    checkNpm: false,
    stampVersion: null,
    repoDir: process.cwd(),
  };

  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    switch (arg) {
      case "-h":
      case "--help":
        printUsage();
        process.exit(0);
        break;
      case "--dry-run":
        opts.dryRun = true;
        break;
      case "--push":
        opts.push = true;
        break;
      case "--branch":
        if (i + 1 >= argv.length) fail("--branch requires a value");
        opts.branch = argv[++i];
        break;
      case "--verify-tag":
        if (i + 1 >= argv.length) fail("--verify-tag requires a tag value");
        opts.verifyTag = argv[++i];
        break;
      case "--print-version":
        opts.printVersion = true;
        break;
      case "--next-alpha-version":
        opts.nextAlphaVersion = true;
        break;
      case "--check-npm":
        opts.checkNpm = true;
        break;
      case "--stamp-version":
        if (i + 1 >= argv.length) fail("--stamp-version requires a version value");
        opts.stampVersion = argv[++i];
        break;
      case "--repo-dir":
        if (i + 1 >= argv.length) fail("--repo-dir requires a directory path");
        opts.repoDir = path.resolve(argv[++i]);
        break;
      default:
        if (arg.startsWith("-")) {
          fail(`Unknown option: ${arg}`);
        }
        if (opts.version !== null) {
          fail(`Unexpected positional argument: ${arg}`);
        }
        opts.version = arg;
        break;
    }
  }

  return opts;
}

function readCargoPackageVersion(cargoTomlPath) {
  let content;
  try {
    content = fs.readFileSync(cargoTomlPath, "utf8");
  } catch (err) {
    fail(`Could not read ${cargoTomlPath}: ${err.message}`);
  }

  const lines = content.split(/\r?\n/);
  let inPackage = false;
  for (const line of lines) {
    const trimmed = line.trim();
    if (trimmed.startsWith("[") && !trimmed.startsWith("[[")) {
      const header = trimmed.replace(/\s*#.*$/, "").trim();
      inPackage = header === "[package]";
      continue;
    }
    if (trimmed.startsWith("[[")) {
      inPackage = false;
      continue;
    }
    if (inPackage) {
      const match = line.match(/^\s*version\s*=\s*"([^"]+)"\s*(?:#.*)?$/);
      if (match) {
        return match[1];
      }
    }
  }

  fail(`Could not find [package].version in ${cargoTomlPath}`);
}

function updateCargoPackageVersion(cargoTomlPath, newVersion) {
  const content = fs.readFileSync(cargoTomlPath, "utf8");
  const eol = content.includes("\r\n") ? "\r\n" : "\n";
  const lines = content.split(/\r?\n/);
  let inPackage = false;
  let updated = false;

  for (let i = 0; i < lines.length; i++) {
    const trimmed = lines[i].trim();
    if (trimmed.startsWith("[") && !trimmed.startsWith("[[")) {
      const header = trimmed.replace(/\s*#.*$/, "").trim();
      inPackage = header === "[package]";
      continue;
    }
    if (trimmed.startsWith("[[")) {
      inPackage = false;
      continue;
    }
    if (inPackage && !updated) {
      const match = lines[i].match(/^(\s*version\s*=\s*")([^"]+)("\s*(?:#.*)?)$/);
      if (match) {
        lines[i] = `${match[1]}${newVersion}${match[3]}`;
        updated = true;
      }
    }
  }

  if (!updated) {
    fail(`Could not update [package].version in ${cargoTomlPath}`);
  }

  fs.writeFileSync(cargoTomlPath, lines.join(eol), "utf8");
}

function readWrapperManifest(pkgJsonPath) {
  try {
    return JSON.parse(fs.readFileSync(pkgJsonPath, "utf8"));
  } catch (err) {
    fail(`Could not read ${pkgJsonPath}: ${err.message}`);
  }
}

function updateWrapperManifest(pkgJsonPath, newVersion) {
  const pkg = readWrapperManifest(pkgJsonPath);
  pkg.version = newVersion;
  if (!pkg.optionalDependencies || typeof pkg.optionalDependencies !== "object") {
    pkg.optionalDependencies = {};
  }
  for (const dep of PLATFORM_PACKAGES) {
    pkg.optionalDependencies[dep] = newVersion;
  }
  fs.writeFileSync(pkgJsonPath, `${JSON.stringify(pkg, null, 2)}\n`, "utf8");
}

function runGit(repoDir, args, { allowFailure = false } = {}) {
  try {
    const stdout = execFileSync("git", args, {
      cwd: repoDir,
      encoding: "utf8",
      stdio: ["ignore", "pipe", "pipe"],
    });
    return { status: 0, stdout, stderr: "" };
  } catch (err) {
    if (allowFailure) {
      return {
        status: typeof err.status === "number" ? err.status : 1,
        stdout: err.stdout ? String(err.stdout) : "",
        stderr: err.stderr ? String(err.stderr) : "",
      };
    }
    const detail = (err.stderr || err.stdout || err.message || "").toString().trim();
    fail(`git ${args.join(" ")} failed: ${detail}`);
  }
}

function runCargoUpdateWorkspace(repoDir) {
  try {
    execFileSync("cargo", ["update", "--workspace", "--offline"], {
      cwd: repoDir,
      encoding: "utf8",
      stdio: ["ignore", "pipe", "pipe"],
    });
    return;
  } catch (offlineErr) {
    try {
      execFileSync("cargo", ["update", "--workspace"], {
        cwd: repoDir,
        encoding: "utf8",
        stdio: ["ignore", "pipe", "pipe"],
      });
      return;
    } catch (onlineErr) {
      const detail = (
        onlineErr.stderr ||
        onlineErr.stdout ||
        offlineErr.stderr ||
        onlineErr.message ||
        ""
      )
        .toString()
        .trim();
      const restore = runGit(
        repoDir,
        ["checkout", "--", "Cargo.toml", "Cargo.lock", "npm/autobuild/package.json"],
        { allowFailure: true }
      );
      const restoreNote =
        restore.status === 0
          ? "Restored Cargo.toml, Cargo.lock, and npm/autobuild/package.json."
          : "Run `git checkout -- Cargo.toml Cargo.lock npm/autobuild/package.json` to restore modified manifests.";
      fail(`cargo update --workspace failed: ${detail}\n${restoreNote}`);
    }
  }
}

function handlePrintVersion(repoDir) {
  const cargoTomlPath = path.join(repoDir, "Cargo.toml");
  const version = readCargoPackageVersion(cargoTomlPath);
  process.stdout.write(`${version}\n`);
}

function escapeRegExp(str) {
  return str.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

function computeAlphaBase(cargoVersion) {
  const match = cargoVersion.match(SEMVER_RE);
  if (!match) {
    fail(`Cargo.toml [package].version "${cargoVersion}" is not valid SemVer 2.0.0`);
  }
  const major = Number.parseInt(match[1], 10);
  const minor = Number.parseInt(match[2], 10);
  const patch = Number.parseInt(match[3], 10);
  const prerelease = match[4];
  // Pre-release Cargo.toml (e.g. 2.0.0-beta.3) targets that same core version (2.0.0-alpha.N).
  // Stable Cargo.toml (e.g. 2.0.0) advances to the next patch (2.0.1-alpha.N) so subsequent
  // alphas sort strictly greater than the already-shipped stable release in SemVer.
  return prerelease ? `${major}.${minor}.${patch}` : `${major}.${minor}.${patch + 1}`;
}

function handleNextAlphaVersion(repoDir, checkNpm) {
  const cargoTomlPath = path.join(repoDir, "Cargo.toml");
  const cargoVersion = readCargoPackageVersion(cargoTomlPath);
  const targetBase = computeAlphaBase(cargoVersion);
  const alphaTagRe = new RegExp(`^v${escapeRegExp(targetBase)}-alpha\\.(\\d+)$`);
  const alphaVerRe = new RegExp(`^${escapeRegExp(targetBase)}-alpha\\.(\\d+)$`);

  let maxNum = 0;

  const tagResult = runGit(repoDir, ["tag", "-l", `v${targetBase}-alpha.*`]);
  for (const line of tagResult.stdout.split(/\r?\n/)) {
    const trimmed = line.trim();
    const m = trimmed.match(alphaTagRe);
    if (m) {
      const n = Number.parseInt(m[1], 10);
      if (Number.isSafeInteger(n) && n > maxNum) {
        maxNum = n;
      }
    }
  }

  if (checkNpm) {
    try {
      const out = execFileSync(
        "npm",
        ["view", "@defrex/autobuild", "versions", "--json", "--registry=https://registry.npmjs.org"],
        {
          cwd: repoDir,
          encoding: "utf8",
          stdio: ["ignore", "pipe", "pipe"],
        }
      ).trim();
      if (out) {
        const parsed = JSON.parse(out);
        const versions = Array.isArray(parsed) ? parsed : [parsed];
        for (const ver of versions) {
          if (typeof ver !== "string") continue;
          const m = ver.match(alphaVerRe);
          if (m) {
            const n = Number.parseInt(m[1], 10);
            if (Number.isSafeInteger(n) && n > maxNum) {
              maxNum = n;
            }
          }
        }
      }
    } catch (err) {
      const detail = (err.stderr || err.message || "").toString().trim();
      process.stderr.write(
        `Warning: could not query npm versions for @defrex/autobuild (falling back to git tags): ${detail}\n`
      );
    }
  }

  process.stdout.write(`${targetBase}-alpha.${maxNum + 1}\n`);
}

function handleStampVersion(repoDir, version) {
  if (!SEMVER_RE.test(version)) {
    fail(
      `Invalid SemVer 2.0.0 version "${version}" (expected MAJOR.MINOR.PATCH[-PRERELEASE], without leading 'v' or '+build')`
    );
  }
  const cargoTomlPath = path.join(repoDir, "Cargo.toml");
  const pkgJsonPath = path.join(repoDir, "npm", "autobuild", "package.json");
  updateCargoPackageVersion(cargoTomlPath, version);
  runCargoUpdateWorkspace(repoDir);
  updateWrapperManifest(pkgJsonPath, version);
  process.stdout.write(
    `Stamped Cargo.toml, Cargo.lock, and npm/autobuild/package.json to ${version}\n`
  );
}

function handleVerifyTag(repoDir, tag) {
  if (!tag.startsWith("v")) {
    fail(`Invalid release tag "${tag}": tag must start with "v" (e.g. v2.0.0-alpha.1)`);
  }
  const tagVersion = tag.slice(1);
  if (!SEMVER_RE.test(tagVersion)) {
    fail(
      `Invalid SemVer 2.0.0 release tag "${tag}": expected vMAJOR.MINOR.PATCH[-PRERELEASE] without '+build'`
    );
  }

  const cargoTomlPath = path.join(repoDir, "Cargo.toml");
  const pkgJsonPath = path.join(repoDir, "npm", "autobuild", "package.json");
  const cargoVersion = readCargoPackageVersion(cargoTomlPath);
  const pkg = readWrapperManifest(pkgJsonPath);

  const mismatches = [];
  if (tag !== `v${cargoVersion}`) {
    mismatches.push(`tag "${tag}" does not match Cargo.toml [package].version "${cargoVersion}"`);
  }
  if (pkg.version !== cargoVersion) {
    mismatches.push(
      `npm/autobuild/package.json version "${pkg.version}" does not match Cargo.toml "${cargoVersion}"`
    );
  }
  const optDeps = pkg.optionalDependencies || {};
  for (const dep of PLATFORM_PACKAGES) {
    if (optDeps[dep] !== cargoVersion) {
      mismatches.push(
        `npm/autobuild/package.json optionalDependencies["${dep}"] is "${optDeps[dep] ?? "<missing>"}", expected "${cargoVersion}"`
      );
    }
  }

  if (mismatches.length > 0) {
    fail(`Release tag verification failed:\n  - ${mismatches.join("\n  - ")}`);
  }

  process.stdout.write(`Verified tag ${tag} matches Cargo.toml and npm/autobuild/package.json\n`);
}

function checkRemoteSync(repoDir, branch, shouldFetch) {
  if (shouldFetch) {
    runGit(repoDir, ["fetch", "--quiet", "origin", branch], { allowFailure: true });
  }
  const remoteRef = `refs/remotes/origin/${branch}`;
  const hasRemote = runGit(repoDir, ["rev-parse", "-q", "--verify", remoteRef], {
    allowFailure: true,
  });
  if (hasRemote.status !== 0) {
    return;
  }
  const behind = runGit(repoDir, ["rev-list", "--count", `HEAD..${remoteRef}`], {
    allowFailure: true,
  });
  if (behind.status === 0) {
    const count = Number.parseInt(behind.stdout.trim(), 10);
    if (Number.isFinite(count) && count > 0) {
      process.stderr.write(
        `Warning: local branch "${branch}" is behind origin/${branch} by ${count} commit(s). Pull or rebase before pushing.\n`
      );
    }
  }
}

function handleCutRelease(opts) {
  const { version, dryRun, push, branch, repoDir } = opts;
  if (!SEMVER_RE.test(version)) {
    fail(
      `Invalid SemVer 2.0.0 version "${version}" (expected MAJOR.MINOR.PATCH[-PRERELEASE], without leading 'v' or '+build')`
    );
  }

  const tag = `v${version}`;
  const cargoTomlPath = path.join(repoDir, "Cargo.toml");
  const pkgJsonPath = path.join(repoDir, "npm", "autobuild", "package.json");

  const statusResult = runGit(repoDir, ["status", "--porcelain"]);
  if (statusResult.stdout.trim().length > 0) {
    fail("Git working tree is not clean. Commit or stash changes before cutting a release.");
  }

  const currentBranch = runGit(repoDir, ["rev-parse", "--abbrev-ref", "HEAD"]).stdout.trim();
  if (currentBranch === "HEAD") {
    fail(`Detached HEAD detected; check out "${branch}" before cutting a release.`);
  }
  if (currentBranch !== branch) {
    fail(
      `Current branch is "${currentBranch}", expected "${branch}". Switch branches or pass --branch.`
    );
  }

  const existingTag = runGit(repoDir, ["rev-parse", "-q", "--verify", `refs/tags/${tag}`], {
    allowFailure: true,
  });
  if (existingTag.status === 0) {
    fail(`Tag "${tag}" already exists.`);
  }

  checkRemoteSync(repoDir, branch, push && !dryRun);

  const currentVersion = readCargoPackageVersion(cargoTomlPath);
  const pushCmd = `git push --atomic origin ${branch} ${tag}`;

  if (dryRun) {
    process.stdout.write(
      `[dry-run] Release plan for ${tag}\n` +
        `  Current version: ${currentVersion}\n` +
        `  Target version:  ${version}\n` +
        `  Branch:          ${branch}\n` +
        `  Files to update: Cargo.toml, Cargo.lock, npm/autobuild/package.json\n` +
        `  Commit action:   ${
          currentVersion === version
            ? "skip empty commit if manifests already match"
            : `git commit -m "release: ${tag}"`
        }\n` +
        `  Tag action:      git tag -a ${tag} -m "Release ${tag}"\n` +
        `  Push command:    ${pushCmd}\n`
    );
    return;
  }

  updateCargoPackageVersion(cargoTomlPath, version);
  runCargoUpdateWorkspace(repoDir);
  updateWrapperManifest(pkgJsonPath, version);

  runGit(repoDir, ["add", "--", "Cargo.toml", "Cargo.lock", "npm/autobuild/package.json"]);

  const diffCheck = runGit(repoDir, ["diff", "--cached", "--quiet"], { allowFailure: true });
  if (diffCheck.status === 1) {
    runGit(repoDir, ["commit", "-m", `release: ${tag}`]);
    process.stdout.write(`Committed release: ${tag}\n`);
  } else if (diffCheck.status === 0) {
    process.stdout.write(`Manifests already at ${version}; skipped empty release commit.\n`);
  } else {
    fail(`Unexpected exit status from git diff --cached --quiet: ${diffCheck.status}`);
  }

  runGit(repoDir, ["tag", "-a", tag, "-m", `Release ${tag}`]);
  process.stdout.write(`Created annotated tag ${tag}\n`);

  if (push) {
    runGit(repoDir, ["push", "--atomic", "origin", branch, tag]);
    process.stdout.write(`Pushed ${branch} and ${tag} atomically to origin.\n`);
  } else {
    process.stdout.write(`Next step to publish:\n  ${pushCmd}\n`);
  }
}

function main() {
  const opts = parseArgs(process.argv.slice(2));

  const modeCount =
    (opts.printVersion ? 1 : 0) +
    (opts.verifyTag !== null ? 1 : 0) +
    (opts.nextAlphaVersion ? 1 : 0) +
    (opts.stampVersion !== null ? 1 : 0) +
    (opts.version !== null ? 1 : 0);

  if (modeCount === 0) {
    printUsage();
    process.exit(1);
  }
  if (modeCount > 1) {
    fail(
      "Specify only one mode: <version>, --verify-tag <tag>, --print-version, --next-alpha-version, or --stamp-version <version>"
    );
  }

  if (opts.printVersion) {
    handlePrintVersion(opts.repoDir);
  } else if (opts.verifyTag !== null) {
    handleVerifyTag(opts.repoDir, opts.verifyTag);
  } else if (opts.nextAlphaVersion) {
    handleNextAlphaVersion(opts.repoDir, opts.checkNpm);
  } else if (opts.stampVersion !== null) {
    handleStampVersion(opts.repoDir, opts.stampVersion);
  } else {
    handleCutRelease(opts);
  }
}

main();
