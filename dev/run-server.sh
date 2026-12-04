#!/usr/bin/env bash
# Start the local continuwuity test homeserver in the foreground (Ctrl-C to stop).
# Output is also appended to dev/data/server.log (setup-users.py reads the bootstrap token from it).
set -euo pipefail
cd "$(dirname "$0")/.."
mkdir -p dev/data
export CONDUWUIT_CONFIG="$PWD/dev/continuwuity.toml"
export CONTINUWUITY_CONFIG="$CONDUWUIT_CONFIG"
nix shell nixpkgs#matrix-continuwuity -c conduwuit -c "$CONTINUWUITY_CONFIG" 2>&1 | tee -a dev/data/server.log
