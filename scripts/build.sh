#!/bin/bash
# Builds target/release/sharething for this computer's processor.
set -euo pipefail
cd "$(dirname "$0")/.."
cargo build --release --locked -p sharething
