#!/bin/sh
# Queue one URL on a local MeTube and print what it answers, then the history.
# usage: dev/metube/try-add.sh [URL] [BASE]   (BASE defaults to http://127.0.0.1:8081)
set -eu
url="${1:-https://www.youtube.com/watch?v=jNQXAC9IVRw}"
base="${2:-http://127.0.0.1:8081}"
body=$(printf '{"url":"%s","download_type":"audio","quality":"best","format":"mp3","auto_start":true}' "$url")
curl -s -X POST "$base/add" -H 'Content-Type: application/json' -d "$body"
echo
curl -s "$base/history"
echo
