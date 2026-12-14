#!/bin/sh
# namako-gate scenario check runner (nydus-cis).
#
# Clerc legs run with cwd = the run-local naia tree, and the cargo shim
# refuses manifests outside that cwd — so the sibling namako gate cannot
# be invoked by manifest path from the leg argv. This script cds to the
# run-local root (naia's parent, where sibling checkouts sit) and runs
# both namako gates from there. Adapters are invoked through the gate's
# whitespace-split adapter command (cargo run), so no pool target path
# is assumed.
set -eu
cd "$(dirname "$0")/../../.."
mkdir -p naia/target/namako-gate

cargo run --locked -q --manifest-path namako/cli/Cargo.toml -- gate \
  -s naia/test/specs \
  -a "cargo run -q --manifest-path naia/test/npa/Cargo.toml --" \
  --artifacts-dir naia/target/namako-gate/specs \
  --auto-cert

cargo run --locked -q --manifest-path namako/cli/Cargo.toml -- gate \
  -s naia/test/bevy_specs \
  -a "cargo run -q --manifest-path naia/test/bevy_npa/Cargo.toml --" \
  --artifacts-dir naia/target/namako-gate/bevy_specs \
  --auto-cert
