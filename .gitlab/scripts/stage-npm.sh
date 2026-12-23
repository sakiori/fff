#!/usr/bin/env bash
# Stages @sakiori/fff-node and its platform packages for packing: LICENSE in each, in every platform
# package the native files the builds left in native/, and in the Node package its compiled dist/
# and, as optional dependencies, the platform packages at exactly the release, so an install brings
# only the matching one. The committed manifest leaves those out: a release's packages are not on
# npm yet when its commit lands, and npm ci would fail on them. Every target must report one build
# identity, so the Node package of a release joins the service of the release's fff-mcp archives.
#
#   .gitlab/scripts/stage-npm.sh
set -euo pipefail
cd "$(dirname "$0")/../.."

# <target> <package> <os> <cpu> <libc or ->
PLATFORMS=(
  "aarch64-apple-darwin fff-bin-darwin-arm64 darwin arm64 -"
  "x86_64-apple-darwin fff-bin-darwin-x64 darwin x64 -"
  "aarch64-unknown-linux-gnu fff-bin-linux-arm64-gnu linux arm64 glibc"
  "aarch64-unknown-linux-musl fff-bin-linux-arm64-musl linux arm64 musl"
  "x86_64-unknown-linux-gnu fff-bin-linux-x64-gnu linux x64 glibc"
  "x86_64-unknown-linux-musl fff-bin-linux-x64-musl linux x64 musl"
)

fail() {
  echo "$*" >&2
  exit 1
}

identity=""
for entry in "${PLATFORMS[@]}"; do
  read -r target _ <<<"$entry"
  [[ -s "native/$target.build-id" ]] || fail "the build of $target left no build identity"
  id=$(cat "native/$target.build-id")
  [[ -z "$identity" || "$id" == "$identity" ]] ||
    fail "the build of $target has the build identity $id, another target's $identity"
  identity=$id
done
echo "every target has the build identity $identity"

# npm ci checks the workspace against its lockfile, so it runs before the manifest changes.
(cd packages && npm ci --workspace fff-node --ignore-scripts --no-audit --no-fund)
make sync-js-api-check

for entry in "${PLATFORMS[@]}"; do
  read -r _ platform _ <<<"$entry"
  node scripts/stage-node-platform.mjs "native/$platform" "packages/$platform"
  cp LICENSE "packages/$platform/LICENSE"
done
version=$(node -p 'require("./packages/fff-node/package.json").version')
node scripts/set-npm-version.mjs packages/fff-node "$version"
(cd packages/fff-node && npm run build)
cp LICENSE packages/fff-node/LICENSE

# The manifests as npm packs them: each package for its own platform, and the Node package with
# every platform package at its own version.
# shellcheck disable=SC2016 # JavaScript template literals
node -e '
  const { readFileSync } = require("node:fs");
  const [version, ...platforms] = process.argv.slice(1);
  const manifest = (name) => JSON.parse(readFileSync(`packages/${name}/package.json`, "utf8"));
  const sorted = (deps) => JSON.stringify(Object.entries(deps ?? {}).sort());
  const problems = [];
  const expected = {};
  for (const entry of platforms) {
    const [, name, os, cpu, libc] = entry.split(" ");
    expected[`@sakiori/${name}`] = version;
    const staged = manifest(name);
    const want = {
      name: `@sakiori/${name}`,
      version,
      os: [os],
      cpu: [cpu],
      libc: libc === "-" ? undefined : [libc],
    };
    for (const [field, value] of Object.entries(want)) {
      if (JSON.stringify(staged[field]) !== JSON.stringify(value)) {
        problems.push(`packages/${name} declares ${field} ${JSON.stringify(staged[field])}, not ${JSON.stringify(value)}`);
      }
    }
  }
  const node = manifest("fff-node");
  if (sorted(node.optionalDependencies) !== sorted(expected)) {
    problems.push(`@sakiori/fff-node has the optional dependencies ${sorted(node.optionalDependencies)}, not ${sorted(expected)}`);
  }
  const required = Object.keys(node.dependencies ?? {}).filter((name) => name.startsWith("@sakiori/"));
  if (required.length > 0) problems.push(`@sakiori/fff-node requires ${required.join(", ")}`);
  if (problems.length > 0) {
    console.error(problems.join("\n"));
    process.exit(1);
  }
' "$version" "${PLATFORMS[@]}"
echo "staged @sakiori/fff-node $version and its platform packages"
