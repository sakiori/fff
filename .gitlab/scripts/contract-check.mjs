// Fails when the release that the changesets lead to is smaller than the change of
// @sakiori/fff-node's contract since the last release. A repository check of cutwater
// (.cutwater/config.toml; CUSTOM.md, npm versions), which writes the units and the planned releases
// to its standard input.
import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { pathToFileURL } from "node:url";

const UNIT = "@sakiori/fff-node";
const REPORT = "packages/fff-node/etc/fff-node.api.md";
const MANIFEST = "packages/fff-node/package.json";
const VERSIONS = ".cutwater/versions.toml";
const FIELDS = ["exports", "engines", "os", "cpu"];
const RANK = { patch: 1, minor: 2, major: 3 };

class Failure extends Error {}

function fail(message) {
  throw new Failure(message);
}

// The declarations of an API report, each member prefixed with the declarations containing it.
export function declarations(report) {
  const block = /^```ts\n([\s\S]*?)^```$/m.exec(report.replace(/\r\n/g, "\n"));
  if (!block) fail("The API report holds no TypeScript block.");
  const lines = block[1].split("\n").filter((line) => line.trim() !== "" && !line.trim().startsWith("//"));
  const keys = new Set();
  for (const statement of statements(lines)) {
    if (/^(import|export \{\s*\};?$)/.test(statement[0].trim())) continue;
    expand(statement, "", keys);
  }
  return [...keys].sort();
}

export function compare(previous, next) {
  const before = new Set(declarations(previous.report));
  const after = new Set(declarations(next.report));
  return {
    removed: [...before].filter((key) => !after.has(key)),
    added: [...after].filter((key) => !before.has(key)),
    fields: FIELDS.filter(
      (field) => JSON.stringify(previous.manifest[field] ?? null) !== JSON.stringify(next.manifest[field] ?? null),
    ),
  };
}

export function needed(diff) {
  if (diff.removed.length > 0) return "major";
  return diff.added.length > 0 || diff.fields.length > 0 ? "minor" : null;
}

// Null when the release covers the contract's change, otherwise why not and what to do.
export function verdict({ previous, bump, diff }) {
  const need = needed(diff);
  if ((RANK[bump] ?? 0) >= (RANK[need] ?? 0)) return null;
  const lines = [];
  if (diff.removed.length > 0) {
    lines.push(`The contract of ${UNIT} lacks declarations of ${previous}'s, removed or changed:`);
    lines.push(...diff.removed.map((key) => `  - ${key}`));
  }
  if (diff.added.length > 0) {
    lines.push(`The contract of ${UNIT} adds declarations to ${previous}'s:`);
    lines.push(...diff.added.map((key) => `  + ${key}`));
  }
  if (diff.fields.length > 0) lines.push(`The manifest's ${diff.fields.join(", ")} differ from ${previous}'s.`);
  lines.push(
    `That needs ${need === "major" ? "a major" : "at least a minor"} release, but the changesets lead to ${bump ? `a ${bump} one` : "none"}.`,
    `Add a changeset that says what changes for the package's users: cutwater add --unit ${UNIT}:${need} --message "…".`,
  );
  return lines.join("\n");
}

// The change from one plain version to a higher one.
export function bumpOf(current, next) {
  const [a, b] = [current, next].map((version) => version.split("."));
  if (a[0] !== b[0]) return "major";
  return a[1] !== b[1] ? "minor" : "patch";
}

export function main({ input, cwd = process.cwd(), log = console.log }) {
  const git = (...args) => execFileSync("git", args, { cwd, encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] }).trim();
  const attempt = (...args) => {
    try {
      return git(...args);
    } catch {
      return "";
    }
  };

  // In `goal` the manifest holds the next version already, so the planned release names the last one.
  const release = input.plan.releases.find((planned) => planned.unit === UNIT);
  const version = release ? release.current : input.units.find((unit) => unit.name === UNIT)?.released;
  if (!version) fail(`cutwater names no released version of ${UNIT}.`);
  const bump = release ? bumpOf(version, release.next) : null;

  // The last release's commit: its tag's, or, until the release's own pipeline has tagged it, the
  // commit that wrote its version into the manifest. That is the oldest one the search finds: in the
  // merge request of the next release, the newest takes the version out again.
  const previous = `v${version}`;
  const tag = `refs/tags/${previous}`;
  if (!attempt("rev-parse", "--verify", "--quiet", tag)) attempt("fetch", "--quiet", "--no-tags", "origin", `${tag}:${tag}`);
  const commit =
    attempt("rev-parse", "--verify", "--quiet", `${tag}^{commit}`) ||
    attempt("log", "--format=%H", `-S"${UNIT}" = { version = "${version}", tag =`, "--", VERSIONS).split("\n").at(-1);
  if (!commit) fail(`The clone holds neither the tag ${previous} nor the commit that released it; it needs the full history.`);

  const diff = compare(
    { report: git("show", `${commit}:${REPORT}`), manifest: JSON.parse(git("show", `${commit}:${MANIFEST}`)) },
    { report: readFileSync(`${cwd}/${REPORT}`, "utf8"), manifest: JSON.parse(readFileSync(`${cwd}/${MANIFEST}`, "utf8")) },
  );
  const problem = verdict({ previous, bump, diff });
  if (problem) fail(problem);
  const need = needed(diff);
  log(
    need
      ? `The contract changed since ${previous} by a ${need} change; the changesets lead to a ${bump} release, which covers it.`
      : `The contract is the one ${previous} released.`,
  );
}

if (import.meta.url === pathToFileURL(process.argv[1] ?? "").href) {
  try {
    main({ input: JSON.parse(readFileSync(0, "utf8")) });
  } catch (error) {
    console.error(error instanceof Failure ? error.message : error);
    process.exitCode = 1;
  }
}

// Groups lines into statements that end where their brackets balance.
function statements(lines) {
  const out = [];
  let current = [];
  let depth = 0;
  for (const line of lines) {
    current.push(line);
    for (const change of brackets(line)) depth += change;
    if (depth <= 0) {
      out.push(current);
      current = [];
      depth = 0;
    }
  }
  if (current.length > 0) out.push(current);
  return out;
}

// A block `<header> {` … `}<rest>` that its first brace encloses is a container: its own key, and
// its statements keyed under it. Anything else, a union of object types among them, is one key.
function expand(lines, prefix, keys) {
  const first = lines[0].trim();
  const last = lines.at(-1).trim();
  if (lines.length > 1 && first.endsWith("{") && last.startsWith("}") && encloses(lines)) {
    const key = `${prefix}${normalize(first)} ${normalize(last)}`;
    keys.add(key);
    for (const statement of statements(lines.slice(1, -1))) expand(statement, `${key} > `, keys);
    return;
  }
  keys.add(prefix + normalize(lines.join(" ")));
}

function encloses(lines) {
  let depth = 0;
  for (const [index, line] of lines.entries()) {
    for (const change of brackets(line)) {
      depth += change;
      if (depth === 0 && index < lines.length - 1) return false;
    }
  }
  return true;
}

// +1 or -1 for each bracket outside string literals.
function brackets(line) {
  const changes = [];
  let quote = null;
  for (let i = 0; i < line.length; i++) {
    const char = line[i];
    if (quote) {
      if (char === "\\") i++;
      else if (char === quote) quote = null;
    } else if (char === '"' || char === "'" || char === "`") quote = char;
    else if ("{([".includes(char)) changes.push(1);
    else if ("})]".includes(char)) changes.push(-1);
  }
  return changes;
}

function normalize(text) {
  return text.replace(/\s+/g, " ").trim();
}
