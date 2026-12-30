#!/bin/bash
# Tests the Rust version against the real macOS app's networking and storage. Runs on a Mac.
#
# Usage: scripts/interop-test.sh PATH_TO_SHARE_THING_CHECKOUT
set -euo pipefail
cd "$(dirname "$0")/.."
mac=${1:?Usage: scripts/interop-test.sh PATH_TO_SHARE_THING_CHECKOUT}

cargo build --release --example headless -p sharething-core
copy="$mac/Tests/ShareThingCoreTests/InteropTests.swift"
cp interop/InteropTests.swift "$copy"
trap 'rm -f "$copy"' EXIT
export HEADLESS="$PWD/target/release/examples/headless"
cd "$mac"
swift test --filter InteropTests
