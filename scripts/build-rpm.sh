#!/bin/bash
# Builds a package for this version of Fedora and this processor, in dist.
set -euo pipefail
cd "$(dirname "$0")/.."
scripts/build.sh
version=$(target/release/sharething --version | cut -d ' ' -f 2)
rpmbuild -bb --quiet --define "_topdir $PWD/target/rpm" --define "_rpmdir $PWD/dist" \
  --define "_rpmfilename %%{NAME}-%%{VERSION}-%%{RELEASE}.%%{ARCH}.rpm" \
  --define "checkout $PWD" --define "app_version $version" data/sharething.spec
ls dist/sharething-"$version"-*.rpm
