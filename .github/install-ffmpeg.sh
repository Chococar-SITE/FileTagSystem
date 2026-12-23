#!/usr/bin/env bash
# Installs ffmpeg for the tests. Usually 10 to 30 seconds, but now and then the
# package mirror next to the runner gives only some 40 kB/s, 20 minutes in all,
# also to a new connection. So go to Ubuntu's own servers after a while. What
# has arrived is kept, and the last attempt may take as long as the job.
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
MIRRORS=${MIRRORS:-/etc/apt/apt-mirrors.txt} # in order of preference
fetch() {
  sudo timeout -k 5 "$1" apt-get update -q &&
    sudo timeout -k 5 "$1" apt-get install -yq --no-install-recommends --download-only ffmpeg
}
if ! fetch 60; then
  echo "::warning::the package mirror is too slow, trying another"
  grep -qF '//archive.ubuntu.com' "$MIRRORS" && sudo sed -i '/\.archive\.ubuntu\.com/d' "$MIRRORS"
  fetch 120 || fetch 0
fi
sudo apt-get install -yq --no-install-recommends --no-download ffmpeg
