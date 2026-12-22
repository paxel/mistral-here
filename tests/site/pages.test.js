// Tests for what the authored pages under site/ say: they keep up with the code they document.
import { test } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../..");

/** The text of a file in the repository. */
const read = (/** @type {string} */ rel) => fs.readFileSync(path.join(ROOT, rel), "utf8");

/** The string literals of a `const NAME: &[&str] = &[...]` list in a Rust file. */
function rustList(/** @type {string} */ source, /** @type {string} */ name) {
  const start = source.indexOf(`const ${name}: &[&str] = &[`);
  assert.notEqual(start, -1, `${name} is in the source`);
  const body = source.slice(start, source.indexOf("];", start));
  return [...body.matchAll(/"([^"]+)"/g)].map((m) => m[1] ?? "");
}

void test("the flags page names every mistral_here flag", () => {
  const cli = read("src/cli.rs");
  const flags = [...rustList(cli, "VALUE_FLAGS"), ...rustList(cli, "BOOL_FLAGS")];
  assert.ok(flags.length > 40, `the flag lists were read (${String(flags.length)})`);
  const page = read("site/reference/flags.html");
  // A flag is followed by the end of its code span or by its value, never by more of a name:
  // --net must not pass on --net-allow.
  const missing = flags.filter((flag) => !new RegExp(`<code>${flag}(</code>| )`).test(page));
  assert.deepEqual(missing, []);
});

void test("the toolchains page has a row for every shipped toolchain", () => {
  const registry = read("src/toolchain.rs");
  const names = [...registry.matchAll(/^ {8}name: "([^"]+)",$/gm)].map((m) => m[1] ?? "");
  assert.ok(names.length > 15, `the toolchains were read (${String(names.length)})`);
  const page = read("site/guide/toolchains.html");
  const missing = names.filter((name) => !page.includes(`<tr><td><code>${name}</code>`));
  assert.deepEqual(missing, []);
});

void test("the configuration page names every key of config.toml", () => {
  const config = read("src/config.rs");
  /** The `pub` fields of one struct, under their serde names. */
  const fields = (/** @type {string} */ name) => {
    const start = config.indexOf(`pub struct ${name} {`);
    assert.notEqual(start, -1, `${name} is in the source`);
    const body = config.slice(start, config.indexOf("\n}", start));
    return [...body.matchAll(/(?:#\[serde\(rename = "([^"]+)"\)\]\s*)?pub ([a-z_0-9]+):/g)].map(
      (m) => m[1] ?? m[2] ?? "",
    );
  };
  // node and uv are kept only so that configurations from before toolchains still load.
  const obsolete = new Set(["node", "uv"]);
  const keys = [
    ...fields("ConfigFile").filter(
      (key) => !obsolete.has(key) && key !== "caches" && key !== "tls",
    ),
    ...fields("CachesFile"),
    ...fields("TlsFile"),
    ...fields("MountSpec"),
  ];
  assert.ok(keys.length > 30, `the keys were read (${String(keys.length)})`);
  const page = read("site/reference/configuration.html");
  const missing = keys.filter((key) => !page.includes(`<code>${key}</code>`));
  assert.deepEqual(missing, []);
});

void test("every page starts with front matter and a lede", () => {
  /** @type {string[]} */
  const pages = [];
  const walk = (/** @type {string} */ dir) => {
    for (const entry of fs.readdirSync(path.join(ROOT, dir), { withFileTypes: true })) {
      const rel = `${dir}/${entry.name}`;
      if (entry.isDirectory() && entry.name !== "assets") walk(rel);
      else if (entry.name.endsWith(".html")) pages.push(rel);
    }
  };
  walk("site");
  assert.ok(pages.length > 20, `the pages were found (${String(pages.length)})`);
  for (const rel of pages) {
    const lines = read(rel).split("\n");
    assert.match(lines[0] ?? "", /^<!-- page: title="[^"]+".* summary="[^"]+" -->$/, rel);
    assert.equal(lines[1], '<p class="lede">', `${rel} opens with a lede`);
  }
});
