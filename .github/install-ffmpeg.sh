#!/usr/bin/env bash
# Installs ffmpeg for the tests. Now and then the package mirror stops in the
# middle of an answer, so everything that uses the network has a time limit
# and is tried again.
set -euo pipefail
for try in 1 2 3; do
  if sudo timeout -k 5 90 apt-get update -q &&
    sudo timeout -k 5 120 apt-get install -yq --no-install-recommends --download-only ffmpeg; then
    exec sudo apt-get install -yq --no-install-recommends --no-download ffmpeg
  fi
  echo "::warning::fetching ffmpeg failed or took too long (attempt $try of 3)"
done
exit 1
