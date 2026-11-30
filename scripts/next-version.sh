#!/usr/bin/env bash
# Prints the version the next release gets, without the leading v.
#
#   - No release yet: the workspace version in Cargo.toml.
#   - Otherwise: the latest vX.Y.Z tag bumped by $1 (patch, the default, minor or major).
#   - Cargo.toml's version is a floor: set it to 1.0.0 and the next release is 1.0.0.
#
# Needs the repository's tags (actions/checkout with fetch-depth: 0).
# Usage: scripts/next-version.sh [patch|minor|major]
set -euo pipefail

bump="${1:-patch}"
semver='^[0-9]+\.[0-9]+\.[0-9]+$'

floor="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | sed -n 1p)"
[[ "$floor" =~ $semver ]] || { echo "Cargo.toml version '$floor' is not X.Y.Z" >&2; exit 1; }

latest="$(git tag --list 'v[0-9]*' --sort=-v:refname | sed 's/^v//' | grep -E "$semver" | sed -n 1p || true)"
if [ -z "$latest" ]; then
  echo "$floor"
  exit 0
fi

IFS=. read -r major minor patch <<< "$latest"
case "$bump" in
  patch) patch=$((patch + 1)) ;;
  minor) minor=$((minor + 1)); patch=0 ;;
  major) major=$((major + 1)); minor=0; patch=0 ;;
  *) echo "unknown bump '$bump' (patch, minor or major)" >&2; exit 1 ;;
esac
next="$major.$minor.$patch"

# The higher of the bumped tag and the floor.
printf '%s\n%s\n' "$next" "$floor" | sort -V | sed -n 2p
