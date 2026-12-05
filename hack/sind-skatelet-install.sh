#!/bin/bash
set -euo pipefail

if [ "$(arch)" = "x86_64" ]; then
  binary=target/debug/skatelet
  if [ ! -f $binary ]; then
    set -x
    cargo build --bin skatelet --locked
    set +x
  fi
else
  target=x86_64-unknown-linux-gnu
  binary=target/$target/debug/skatelet
  if [ ! -f $binary ]; then
    set -x
    # build.rs runs in the cross container, which has no npm: install and compile here
    [ -d node_modules ] || npm ci --ignore-scripts
    npm run --silent build
    cross build --bin skatelet --locked --target "$target"
    set +x
  fi
fi
for f in $(seq 2); do
    docker cp "$binary" "sind-node-$f":/usr/local/bin/skatelet
done
