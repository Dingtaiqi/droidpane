#!/usr/bin/env bash
# Linux host. Uses Java classes compiled from the same source as classes.dex.
set -euo pipefail
cd "$(dirname "$0")/.."
export CARGO_BUILD_JOBS=2
test -f target/android/classes.jar || bash droidlink-android/build.sh
cargo run --offline --locked --example jvm_interop -p droidlink-proto
cargo run --offline --locked --release --example files_interop -p droidlink-proto
