#!/usr/bin/env bash
# Usage: image-test.sh <image>
# Starts the image and checks what building it does not: that the program runs
# without anything around it, can write to its volumes, and has the web UI.
set -euo pipefail

id=$(docker run -d --health-interval 2s -e ADMIN_PASSWORD=image-test-password \
  -p 127.0.0.1:8080:8080 "$1")
trap 'docker logs "$id"; docker rm -fv "$id" >/dev/null' EXIT

health=
for _ in {1..60}; do
  health=$(docker inspect -f '{{.State.Health.Status}}' "$id")
  [ "$health" = healthy ] && break
  sleep 1
done
if [ "$health" != healthy ]; then
  echo "::error::The image does not start: $health"
  exit 1
fi
curl -fsS http://127.0.0.1:8080/ | grep filetag-web
