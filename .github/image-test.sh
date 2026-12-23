#!/usr/bin/env bash
# Usage: image-test.sh <image>
# Starts the image and checks what building it does not: that the program runs
# without anything around it, can write to its volumes, has the web UI, and
# lists the files of a library. The other tests do not run this static build.
set -euo pipefail

dir=$(mktemp -d)
mkdir "$dir/library"
echo hello > "$dir/library/a.txt"
chmod -R a+rX "$dir"
id=$(docker run -d --health-interval 2s -e ADMIN_PASSWORD=image-test-password \
  -v "$dir/library:/library:ro" -p 127.0.0.1:8080:8080 "$1")
trap 'docker logs "$id"; docker rm -fv "$id" >/dev/null; rm -r "$dir"' EXIT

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

api() {
  curl -fsS -b "$dir/cookies" -c "$dir/cookies" -H 'Content-Type: application/json' \
    "http://127.0.0.1:8080/api/$1" "${@:2}"
}
api auth/login -d '{"username":"admin","password":"image-test-password"}'
api storages -d '{"name":"library","root_path":"/library"}'
api 'files?storage_id=1&path=' | grep '"a.txt"'
api 'storages/1/raw?path=a.txt' | grep hello
