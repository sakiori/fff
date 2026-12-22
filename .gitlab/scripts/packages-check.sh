#!/usr/bin/env bash
# Upstream's format, lint and type checks of packages/ (CUSTOM.md, TypeScript checks).
set -euo pipefail
cd "$(dirname "$0")/../../packages"
export PATH="$PWD/node_modules/.bin:$PATH"

# The upstream commit the fork stands on: the target of the newest sync merge.
upstream=$(git log -1 --topo-order --merges --grep='^Intake-Target: ' --format='%(trailers:key=Intake-Target,valueonly,separator=)')
: "${upstream:?no sync merge found: the check needs the full history}"

failed=0
changed() { git diff -z --relative --name-only --diff-filter=d "$upstream" -- .; }
echo "Format and lint of the files that differ from upstream's ${upstream:0:8}"
changed | xargs -0 -r oxfmt --check --no-error-on-unmatched-pattern || failed=1
changed | xargs -0 -r oxlint --deny-warnings --no-error-on-unmatched-pattern || failed=1

# pi-fff takes the types of upstream's fff-node, which the fork's package replaced, so it is checked
# in a copy beside upstream's.
copy=$(mktemp -d)
trap 'rm -rf "$copy"' EXIT
git archive "$upstream" fff-node | tar -x -C "$copy"
cp -R fff-bun pi-fff "$copy"
ln -s "$PWD/node_modules" "$copy/node_modules"
for config in */tsconfig.json; do
  package=${config%/*} root=$PWD
  [ "$package" != pi-fff ] || root=$copy
  echo "Types of $package"
  (cd "$root/$package" && tsc --noEmit) || failed=1
done
exit "$failed"
