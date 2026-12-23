import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, beforeEach, describe, test } from "node:test";
import { bumpOf, compare, declarations, main, needed, verdict } from "../contract-check.mjs";

const root = mkdtempSync(join(tmpdir(), "contract-check-test-"));
after(() => rmSync(root, { recursive: true, force: true }));

const MANIFEST = { name: "@sakiori/fff-node", exports: { ".": "./dist/index.js" }, engines: { node: ">=22" }, os: ["linux"], cpu: ["x64"] };

describe("declarations", () => {
  test("keys members under their declarations and drops comments and imports", () => {
    const keys = declarations(
      report(`
import { Buffer } from 'node:buffer';

// @public
export interface Options {
    // (undocumented)
    limit?: number;
    nested: {
        depth: number;
    };
}

// @public
export type Location = {
    line: number;
} | {
    col: number;
};

// @public
export function open(path: string): Options;
`),
    );
    assert.deepEqual(keys, [
      "export function open(path: string): Options;",
      "export interface Options { }",
      "export interface Options { } > limit?: number;",
      "export interface Options { } > nested: { };",
      "export interface Options { } > nested: { }; > depth: number;",
      "export type Location = { line: number; } | { col: number; };",
    ]);
  });

  test("reads a report with CRLF line ends", () => {
    assert.deepEqual(declarations(report("export function a(): void;\n").replace(/\n/g, "\r\n")), ["export function a(): void;"]);
  });
});

describe("compare", () => {
  const before = contract("export interface A {\n    x: string;\n}\n\nexport interface B {\n}\n");

  test("an equal contract needs nothing", () => {
    assert.equal(needed(compare(before, contract("export interface A {\n    x: string;\n}\n\nexport interface B {\n}\n"))), null);
  });

  test("an added member needs a minor change", () => {
    const diff = compare(before, contract("export interface A {\n    x: string;\n    y?: number;\n}\n\nexport interface B {\n}\n"));
    assert.deepEqual(diff.added, ["export interface A { } > y?: number;"]);
    assert.deepEqual(diff.removed, []);
    assert.equal(needed(diff), "minor");
  });

  test("a member moved to another interface counts as removed", () => {
    const diff = compare(before, contract("export interface A {\n}\n\nexport interface B {\n    x: string;\n}\n"));
    assert.deepEqual(diff.removed, ["export interface A { } > x: string;"]);
    assert.equal(needed(diff), "major");
  });

  test("a changed member counts as removed", () => {
    const diff = compare(before, contract("export interface A {\n    x: number;\n}\n\nexport interface B {\n}\n"));
    assert.deepEqual(diff.removed, ["export interface A { } > x: string;"]);
    assert.equal(needed(diff), "major");
  });

  test("a changed manifest field needs a minor change", () => {
    const next = contract("export interface A {\n    x: string;\n}\n\nexport interface B {\n}\n", { engines: { node: ">=24" } });
    const diff = compare(before, next);
    assert.deepEqual(diff.fields, ["engines"]);
    assert.equal(needed(diff), "minor");
    assert.deepEqual(compare(before, contract(before.text, { name: "other", version: "9.9.9" })).fields, []);
  });
});

describe("verdict", () => {
  const added = { removed: [], added: ["export function more(): void;"], fields: [] };
  const removed = { removed: ["export function gone(): void;"], added: [], fields: [] };

  test("a change the release covers passes", () => {
    assert.equal(verdict({ previous: "v1.2.0", bump: "minor", diff: added }), null);
    assert.equal(verdict({ previous: "v1.2.0", bump: "major", diff: removed }), null);
    assert.equal(verdict({ previous: "v1.2.0", bump: null, diff: { removed: [], added: [], fields: [] } }), null);
  });

  test("an addition under a patch asks for a minor changeset", () => {
    const message = verdict({ previous: "v1.2.0", bump: "patch", diff: added });
    assert.match(message, /adds declarations to v1\.2\.0's:\n {2}\+ export function more\(\): void;/);
    assert.match(message, /needs at least a minor release, but the changesets lead to a patch one/);
    assert.match(message, /cutwater add --unit @sakiori\/fff-node:minor/);
  });

  test("an addition without a release says so", () => {
    assert.match(verdict({ previous: "v1.2.0", bump: null, diff: added }), /the changesets lead to none/);
  });

  test("a removal asks for a major changeset", () => {
    const message = verdict({ previous: "v1.2.0", bump: "minor", diff: removed });
    assert.match(message, /lacks declarations of v1\.2\.0's, removed or changed:\n {2}- export function gone\(\): void;/);
    assert.match(message, /needs a major release, but the changesets lead to a minor one/);
    assert.match(message, /cutwater add --unit @sakiori\/fff-node:major/);
  });
});

test("bumpOf names the part that rises", () => {
  assert.equal(bumpOf("1.1.1", "1.1.2"), "patch");
  assert.equal(bumpOf("1.1.1", "1.2.0"), "minor");
  assert.equal(bumpOf("1.9.1", "2.0.0"), "major");
});

describe("main", () => {
  let dir;

  // A repository whose v1.0.0 has a report with one function.
  beforeEach(() => {
    dir = mkdtempSync(join(root, "repo-"));
    git("init", "--quiet", "--initial-branch=main");
    release("1.0.0", "export function a(): void;\n");
    git("tag", "v1.0.0");
  });

  function git(...args) {
    return execFileSync("git", args, { cwd: dir, encoding: "utf8", env: { ...process.env, ...IDENTITY } }).trim();
  }
  function write(path, text) {
    mkdirSync(join(dir, path, ".."), { recursive: true });
    writeFileSync(join(dir, path), text);
  }
  function commit(message) {
    git("add", "-A");
    git("commit", "--quiet", "-m", message);
  }
  function release(version, declared) {
    write("packages/fff-node/etc/fff-node.api.md", report(declared));
    write("packages/fff-node/package.json", JSON.stringify(MANIFEST));
    write(".cutwater/versions.toml", `[units]\n"@sakiori/fff-node" = { version = "${version}", tag = "v${version}" }\n`);
    commit("Release");
  }
  // Runs the check with the input cutwater writes for a unit released at `current`, and `next`,
  // where the changesets lead to a release.
  function check(current, next) {
    const lines = [];
    const unit = "@sakiori/fff-node";
    const releases = next ? [{ unit: "fff-mcp", current, next }, { unit, adapter: "npm", current, next }] : [];
    main({ input: { step: "check", units: [{ name: unit, released: current }], plan: { releases } }, cwd: dir, log: (line) => lines.push(line) });
    return lines.join("\n");
  }

  test("a change the release covers passes, and a smaller release fails", () => {
    write("packages/fff-node/etc/fff-node.api.md", report("export function a(): void;\n\nexport function b(): void;\n"));
    assert.match(check("1.0.0", "1.1.0"), /by a minor change; the changesets lead to a minor release/);
    assert.throws(() => check("1.0.0", "1.0.1"), /lead to a patch one/);
    assert.throws(() => check("1.0.0"), /lead to none/);
  });

  test("a declaration added and removed again before a release needs nothing", () => {
    write("packages/fff-node/etc/fff-node.api.md", report("export function a(): void;\n\nexport function b(): void;\n"));
    commit("b");
    write("packages/fff-node/etc/fff-node.api.md", report("export function a(): void;\n"));
    assert.match(check("1.0.0"), /is the one v1\.0\.0 released/);
  });

  test("a release that is not tagged yet is compared at the commit that made it", () => {
    release("1.1.0", "export function a(): void;\n\nexport function b(): void;\n");
    write("README", "later\n");
    commit("docs: later");
    assert.match(check("1.1.0"), /is the one v1\.1\.0 released/);
    write("packages/fff-node/etc/fff-node.api.md", report("export function a(): void;\n"));
    assert.throws(() => check("1.1.0", "1.1.1"), /lacks declarations of v1\.1\.0's/);
    // The merge request of the next release has taken the version out of the manifest again.
    release("1.1.1", "export function a(): void;\n");
    assert.throws(() => check("1.1.0", "1.1.1"), /lacks declarations of v1\.1\.0's/);
  });

  test("a tag the clone lacks is fetched from origin", () => {
    const clone = join(root, "clone");
    git("clone", "--quiet", "--no-tags", dir, clone);
    dir = clone;
    assert.match(check("1.0.0"), /is the one v1\.0\.0 released/);
    assert.equal(git("tag"), "v1.0.0");
  });

  test("a release that the clone knows nothing of is refused", () => {
    assert.throws(() => check("1.3.0"), /neither the tag v1\.3\.0 nor the commit/);
  });
});

const IDENTITY = {
  GIT_AUTHOR_NAME: "test",
  GIT_AUTHOR_EMAIL: "test@invalid",
  GIT_COMMITTER_NAME: "test",
  GIT_COMMITTER_EMAIL: "test@invalid",
  GIT_CONFIG_GLOBAL: "/dev/null",
  GIT_CONFIG_NOSYSTEM: "1",
};

function report(body) {
  return `## API Report File for "@sakiori/fff-node"\n\n\`\`\`ts\n\n${body}\n\`\`\`\n`;
}

function contract(body, manifest = {}) {
  return { text: body, report: report(body), manifest: { ...MANIFEST, ...manifest } };
}
