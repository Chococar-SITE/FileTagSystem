#!/usr/bin/env bash
# Installs what builds the web UI: trunk, and the two programs it runs,
# wasm-bindgen and wasm-opt. Each is a release file of its project, fetched by
# version and compared with the SHA-256 written here before it is unpacked: a
# release file can be replaced under the same name, and what these programs
# write is what every browser runs.
#
# trunk would fetch the other two by itself, unchecked. It does not when they
# are on PATH and it is told `trunk build --offline`; then a wrong version stops
# the build.
#
# To update one: its version and the hashes for both machines, together.
# wasm-bindgen and binaryen publish theirs next to each file (.sha256sum,
# .sha256); for trunk, download the file and run sha256sum. WASM_BINDGEN is the
# version of the wasm-bindgen crate in Cargo.lock, so a PR that updates the
# crate has to update it here as well.
#
#   install-trunk.sh [directory]    (default: /usr/local/bin)
set -euo pipefail

TRUNK=v0.22.2
WASM_BINDGEN=0.2.130
BINARYEN=version_131 # wasm-opt: the version this trunk fetches when left to itself

case "$(uname -m)" in
  x86_64)
    trunk_file="trunk-x86_64-unknown-linux-gnu.tar.gz"
    trunk_sum=26fca8a9952e46cd7d8b8b9a2e2c1786c090fc14b8e10b6678ab4d0f9f1a385f
    bindgen_dir="wasm-bindgen-$WASM_BINDGEN-x86_64-unknown-linux-musl"
    bindgen_sum=9687f3bb551b9f66f37ed32a40d7913a00f7962db653054e56857bc306c3227f
    binaryen_file="binaryen-$BINARYEN-x86_64-linux.tar.gz"
    binaryen_sum=b5bf1f0eaf17c63ee588ff7a5954dc8f6ce2c26989051c66f24dfe9ece3e46db
    ;;
  aarch64)
    trunk_file="trunk-aarch64-unknown-linux-gnu.tar.gz"
    trunk_sum=be7b50f2d24e9cfbaea5551be2abf3fbabac10412113213a8efe94448e514414
    bindgen_dir="wasm-bindgen-$WASM_BINDGEN-aarch64-unknown-linux-gnu"
    bindgen_sum=cc8dd8e90aa9111758168d30c63a14b7f0276997d9d60d3e160a1fb5e7d3b919
    binaryen_file="binaryen-$BINARYEN-aarch64-linux.tar.gz"
    binaryen_sum=ba991f677edd9a21d2bc96c0144bc8ac5b112d4d98a3eb266e075e22e557df2a
    ;;
  *)
    echo "install-trunk.sh: no checked release of trunk for $(uname -m)" >&2
    exit 1
    ;;
esac

# In a checkout, say so now and not at the end of a build.
if [ -f Cargo.lock ]; then
  locked=$(awk '$0 == "name = \"wasm-bindgen\"" { getline; gsub(/[^0-9.]/, ""); print }' Cargo.lock)
  if [ "$locked" != "$WASM_BINDGEN" ]; then
    echo "install-trunk.sh: Cargo.lock has wasm-bindgen $locked, this script $WASM_BINDGEN:" \
      "update WASM_BINDGEN and its hashes" >&2
    exit 1
  fi
fi

dest=${1:-/usr/local/bin}
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# fetch URL SHA256: leaves the checked file's path in $file, or stops.
fetch() {
  file="$tmp/${1##*/}"
  curl -sSfL --retry 3 -o "$file" "$1"
  echo "$2  $file" | sha256sum -c -
}

fetch "https://github.com/trunk-rs/trunk/releases/download/$TRUNK/$trunk_file" "$trunk_sum"
tar -xzf "$file" -C "$tmp" trunk
fetch "https://github.com/rustwasm/wasm-bindgen/releases/download/$WASM_BINDGEN/$bindgen_dir.tar.gz" "$bindgen_sum"
tar -xzf "$file" -C "$tmp" "$bindgen_dir/wasm-bindgen"
fetch "https://github.com/WebAssembly/binaryen/releases/download/$BINARYEN/$binaryen_file" "$binaryen_sum"
tar -xzf "$file" -C "$tmp" "binaryen-$BINARYEN/bin/wasm-opt"

as_root=()
[ -w "$dest" ] || as_root=(sudo)
"${as_root[@]}" install -m 755 \
  "$tmp/trunk" "$tmp/$bindgen_dir/wasm-bindgen" "$tmp/binaryen-$BINARYEN/bin/wasm-opt" "$dest/"
