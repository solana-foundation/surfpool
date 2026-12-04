#!/usr/bin/env bash
set -euo pipefail

# Usage: test-image.sh IMAGE [processed|confirmed|finalized]
context=$(cd "$(dirname "$0")" && pwd)
probe=$(docker build -q -f "$context/smoke.Dockerfile" "$context")
server=$(docker run -d --platform linux/amd64 "${1:?supply the Surfpool gRPC image}")
cleanup() {
    if [[ $? != 0 ]]; then docker logs --tail 100 "$server" >&2; fi
    docker rm -f "$server" >/dev/null
}
trap cleanup EXIT
docker run --rm --network "container:$server" "$probe" --commitment "${2:-confirmed}"
