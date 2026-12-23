#!/usr/bin/env bash
# Usage: image-test.sh <image> [without-ffmpeg]
# Starts the image and checks what building it does not: that the program runs
# without anything around it, can write to its volumes, has the web UI, lists
# the files of a library, and converts a video with the image's own ffmpeg. The
# other tests do not run this static build.
set -euo pipefail

dir=$(mktemp -d)
mkdir "$dir/library"
echo hello > "$dir/library/a.txt"
chmod -R a+rX "$dir"
id=$(docker run -d --health-interval 2s -e ADMIN_PASSWORD=image-test-password \
  -e TRANSCODE=cpu \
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

if [ "${2:-}" = without-ffmpeg ]; then exit; fi

# There is no GPU here, but ffmpeg must know them (§9.9).
docker exec "$id" ffmpeg -hide_banner -encoders > "$dir/encoders"
for e in h264_nvenc h264_qsv h264_vaapi libx264 aac; do grep -w "$e" "$dir/encoders"; done
docker exec "$id" ffmpeg -hide_banner -filters > "$dir/filters"
grep -w zscale "$dir/filters"
# Its licence goes where the program goes.
docker exec "$id" test -s /usr/share/doc/ffmpeg/copyright
# The server finds ffmpeg and ffprobe, and they work for its user.
docker exec "$id" ffmpeg -v error -f lavfi -i testsrc=d=1 -f lavfi -i sine=d=1 \
  -c:v mpeg4 -c:a ac3 -f matroska - > "$dir/library/b.mkv"
api 'storages/1/video?path=b.mkv' > "$dir/b.mp4"
docker exec -i "$id" ffprobe -v error -show_entries stream=codec_name -of csv=p=0 - \
  < "$dir/b.mp4" > "$dir/codecs"
diff <(printf 'h264\naac\n') "$dir/codecs"
