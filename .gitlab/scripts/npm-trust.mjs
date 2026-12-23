// Asks npm, for every package of a release, whether it trusts this pipeline to publish it: npm's
// trusted publishing exchanges the job's ID token for a token of one package, which npm publish
// does by itself in a release. Here the token is thrown away, so nothing is published, and every
// package that a release would stop at is named (CUSTOM.md, npm versions).
//
//   node .gitlab/scripts/npm-trust.mjs   (with NPM_ID_TOKEN, an ID token for npm)
import { readdirSync, readFileSync } from "node:fs";
import { pathToFileURL } from "node:url";

const REGISTRY = "https://registry.npmjs.org";

// The fork's packages below packages/; upstream's, which share the directory, have another scope.
export function packageNames(root = "packages") {
  return readdirSync(root)
    .filter((entry) => entry === "fff-node" || entry.startsWith("fff-bin-"))
    .map((entry) => JSON.parse(readFileSync(`${root}/${entry}/package.json`, "utf8")).name)
    .filter((name) => name.startsWith("@sakiori/"))
    .sort();
}

// The packages that npm gives no token for, each with npm's answer; never the token.
export async function refused(names, idToken, registry = REGISTRY) {
  const problems = [];
  for (const name of names) {
    const url = `${registry}/-/npm/v1/oidc/token/exchange/package/${name.replace("/", "%2f")}`;
    const response = await fetch(url, { method: "POST", headers: { authorization: `Bearer ${idToken}`, accept: "application/json" } });
    const body = await response.text();
    let answer = {};
    try {
      answer = JSON.parse(body) ?? {};
    } catch {}
    if (response.ok && answer.token) continue;
    problems.push(`${name}: npm answered ${response.status}: ${answer.message ?? answer.error ?? "no token and no message"}`);
  }
  return problems;
}

if (import.meta.url === pathToFileURL(process.argv[1] ?? "").href) {
  const idToken = process.env.NPM_ID_TOKEN;
  if (!idToken) throw new Error("NPM_ID_TOKEN is not set: the job has no ID token for npm");
  const names = packageNames();
  const problems = await refused(names, idToken);
  for (const name of names) {
    if (!problems.some((problem) => problem.startsWith(`${name}: `))) console.log(`${name}: npm trusts this pipeline`);
  }
  if (problems.length > 0) {
    console.error(problems.join("\n"));
    console.error("npm trusts namespace sakiori-oss, project fff, CI file .gitlab-ci.yml and environment npm, as each package's settings on npmjs.com name them (CUSTOM.md, New npm packages).");
    process.exit(1);
  }
}
