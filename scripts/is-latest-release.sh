#!/usr/bin/env bash
# Prints "true" if a release tag is the highest stable version, "false" if not.
#
#   git ls-remote --tags --refs origin | scripts/is-latest-release.sh v0.7.0
#
# The release workflow moves the image's `latest` tag only on "true", so a
# pre-release, a patch to an older minor line or a rerun of an old release
# leaves it alone. Reads one tag or `git ls-remote` line per line on stdin.
set -euo pipefail

tag="${1:?usage: is-latest-release.sh <tag> < tags}"

newest="$(sed -E 's#^.*refs/tags/##' \
  | { grep -E '^v[0-9]+\.[0-9]+\.[0-9]+$' || true; } \
  | sort -V | tail -n 1)"

if [ -n "$newest" ] && [ "$tag" = "$newest" ]; then
  echo true
else
  echo false
fi
