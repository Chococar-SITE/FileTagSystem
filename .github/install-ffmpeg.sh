#!/usr/bin/env bash
# Installs ffmpeg for the tests. Usually 10 to 30 seconds, but now and then a
# connection to the package mirror gives only some 40 kB/s: 20 minutes. So
# connect anew after a while. What has arrived is kept, and the last attempt
# may take as long as the job.
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
fetch() {
  sudo timeout -k 5 "$1" apt-get update -q &&
    sudo timeout -k 5 "$1" apt-get install -yq --no-install-recommends --download-only ffmpeg
}
fetch 90 || fetch 90 || fetch 0
sudo apt-get install -yq --no-install-recommends --no-download ffmpeg
