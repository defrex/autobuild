"use strict";
const path = require("path");
const [anchor, pkg] = process.argv.slice(1);
const entry = require.resolve("@defrex/autobuild/bin/ab.js", { paths: [anchor] });
const bin = require.resolve(pkg + "/bin/ab", { paths: [path.dirname(entry)] });
process.stdout.write(JSON.stringify({ entry: entry, bin: bin }) + "\n");
