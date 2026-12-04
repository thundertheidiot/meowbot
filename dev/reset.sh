#!/usr/bin/env bash
# Delete all local test state (dev/data). Refuses to run while the server is listening.
set -euo pipefail
cd "$(dirname "$0")/.."
if (exec 3<>/dev/tcp/127.0.0.1/6167) 2>/dev/null; then
    echo "server is running on 127.0.0.1:6167; stop it first" >&2
    exit 1
fi
rm -rf dev/data
echo "removed dev/data"
