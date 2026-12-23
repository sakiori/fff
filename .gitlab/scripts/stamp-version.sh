#!/bin/sh
# Stamps the version of a build into the fff-mcp package of crates/fff-mcp/Cargo.toml and
# Cargo.lock in the working tree only, so the binary reports it: the fork's version, which
# .cutwater/versions.toml holds for fff-mcp, with the upstream release as build metadata, which is
# the version Cargo.toml comes with: 1.3.0+fff-0.11.0. The stamp is never committed.
#
#   .gitlab/scripts/stamp-version.sh
set -eu
cd "$(dirname "$0")/../.."

manifest=crates/fff-mcp/Cargo.toml
committed=$(sed -n '/^\[package\]/,/^\[/s/^version = "\(.*\)"$/\1/p' "$manifest")
released=$(sed -n 's/^fff-mcp = { version = "\([^"]*\)".*/\1/p' .cutwater/versions.toml)
# Nothing but a plain version reaches the sed replacement.
plain() { # <version> <file>
  printf '%s\n' "$1" | grep -Eqx '[0-9]+\.[0-9]+\.[0-9]+' ||
    { echo "$2 holds the version '${1:-(none)}' of fff-mcp, not a plain X.Y.Z" >&2; exit 1; }
}
plain "$committed" "$manifest"
plain "$released" .cutwater/versions.toml
version="$released+fff-$committed"

# The package's version line in the manifest, and the line after `name = "fff-mcp"` in
# Cargo.lock. Each file must change in exactly one line.
sed "/^\[package\]/,/^\[/s/^version = \"$committed\"$/version = \"$version\"/" "$manifest" > "$manifest.stamped"
sed "/^name = \"fff-mcp\"$/{n;s/^version = \"$committed\"$/version = \"$version\"/;}" Cargo.lock > Cargo.lock.stamped
for file in "$manifest" Cargo.lock; do
  if [ "$(diff "$file" "$file.stamped" | grep -c '^>')" != 1 ]; then
    rm -f "$manifest.stamped" Cargo.lock.stamped
    echo "$file does not hold the version $committed of fff-mcp exactly once" >&2
    exit 1
  fi
done
mv "$manifest.stamped" "$manifest"
mv Cargo.lock.stamped Cargo.lock
echo "stamped version $version"
