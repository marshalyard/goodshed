#!/usr/bin/env bash
# Checks the container image: builds it, unless one is named, and uses it as the README says.
set -euo pipefail

cd "$(dirname "$0")/.."
image=${1:-}
if [ -z "$image" ]; then
  image=goodshed:test
  docker build -q -t "$image" . >/dev/null
fi

name=goodshed-test-$$
work=$(mktemp -d)
cleanup() {
  docker rm -f "$name" >/dev/null 2>&1 || true
  docker volume rm "$name" >/dev/null 2>&1 || true
  rm -rf "$work"
}
trap cleanup EXIT

fail() {
  echo "FAIL: $1" >&2
  docker logs "$name" >&2 2>&1 || true
  exit 1
}

# shellcheck disable=SC2016 # goodshed replaces it.
echo 'server: { password: "${GOODSHED_PASSWORD}" }' >"$work/config.yaml"
chmod 755 "$work"
chmod 644 "$work"/*

start() {
  docker run -d --name "$name" -p 127.0.0.1::8070 -e GOODSHED_PASSWORD=secret \
    -v "$work:/etc/goodshed:ro" -v "$name:/var/lib/goodshed" --read-only --cap-drop ALL \
    "$image" >/dev/null
  url=http://$(docker port "$name" 8070/tcp | head -1)
  for _ in $(seq 100); do
    curl -sf "$url/readyz" >/dev/null 2>&1 && return
    sleep 0.2
  done
  fail "never became ready"
}

stop() {
  docker stop -t 30 "$name" >/dev/null
  code=$(docker inspect -f '{{.State.ExitCode}}' "$name")
  [ "$code" = 0 ] || fail "exited with $code when stopped"
  docker rm "$name" >/dev/null
}

status() { curl -s -o /dev/null -w '%{http_code}' "$@"; }

user=$(docker inspect -f '{{.Config.User}}' "$image")
case "$user" in "" | 0 | 0:* | root*) fail "runs as root" ;; esac

# Twice, as the second time there is something on the volume.
for _ in 1 2; do
  start
  [ "$(status "$url/v2/")" = 401 ] || fail "answers strangers"
  [ "$(status -u any:secret "$url/v2/")" = 200 ] || fail "refuses the password"
  [ "$(status -u any:secret "$url/v2/shop/none/tags/list")" = 404 ] || fail "finds what is not there"
  stop
done

size=$(docker image inspect -f '{{.Size}}' "$image")
echo "OK: $image, $((size / 1000000)) MB, user $user"
