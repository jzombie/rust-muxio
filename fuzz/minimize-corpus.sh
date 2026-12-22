#!/usr/bin/env bash
# Minimizes fuzz/corpus/<target> in place via libFuzzer merge.
#
# `cargo fuzz cmin` cannot be used for this: it hands libFuzzer
# workspace-absolute corpus paths, and libFuzzer's merge control-file
# parsing splits paths on whitespace -- minimizing fails outright
# ("required directory ... does not exist") whenever the checkout
# path contains a space. Staging the corpus through a space-free
# mktemp directory avoids the issue on any host, including CI.
set -euo pipefail

target="${1:?usage: minimize-corpus.sh <target>}"
host_triple="$(rustc +nightly -vV | sed -n 's/^host: //p')"
binary="fuzz/target/${host_triple}/release/${target}"
corpus="fuzz/corpus/${target}"

if [ ! -x "$binary" ]; then
    cargo +nightly fuzz build --target "$host_triple" "$target"
fi

if [ ! -d "$corpus" ] || [ -z "$(ls -A "$corpus")" ]; then
    echo "minimize-corpus: no corpus files for ${target}; nothing to do"
    exit 0
fi

stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage/in" "$stage/out"
cp -a "$corpus"/. "$stage/in/"
"$binary" -merge=1 "$stage/out" "$stage/in"

rm -rf "$corpus"
mkdir -p "$corpus"
if [ -n "$(ls -A "$stage/out")" ]; then
    cp -a "$stage/out"/. "$corpus"/
fi
echo "minimize-corpus: ${target} minimized in place at ${corpus}"
