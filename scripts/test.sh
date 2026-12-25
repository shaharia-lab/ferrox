#!/usr/bin/env bash
# Runs the whole test suite, as CI does. Used by `make test` and the pre-commit
# hook. Fails if any test fails or cannot be run.
#
# Some tests need PostgreSQL or Redis. They use the servers in DATABASE_URL and
# TEST_REDIS_URL if those are set, else temporary ones in Docker.
set -euo pipefail
cd "$(dirname "$0")/.."

containers=()
stop_containers() {
  if [[ "${#containers[@]}" -gt 0 ]]; then
    docker stop --time 1 "${containers[@]}" >/dev/null
  fi
}
trap stop_containers EXIT

# start NAME PORT DOCKER_ARGS...: sets `container` and its `address`.
start() {
  local name=$1 port=$2
  shift 2
  if ! docker info >/dev/null 2>&1; then
    echo "The tests need $name: start Docker, or set DATABASE_URL and TEST_REDIS_URL." >&2
    exit 1
  fi
  container=$(docker run --detach --rm --publish "127.0.0.1::$port" "$@")
  containers+=("$container")
  address=$(docker port "$container" "$port/tcp")
}

# wait_for NAME COMMAND...: until the command succeeds.
wait_for() {
  local name=$1
  shift
  for _ in $(seq 60); do
    if "$@" >/dev/null 2>&1; then
      return
    fi
    sleep 1
  done
  echo "$name did not start within a minute." >&2
  exit 1
}

# The same images as in CI.
if [[ -z "${DATABASE_URL:-}" ]]; then
  # Without fsync, creating the test databases is faster.
  start PostgreSQL 5432 --env POSTGRES_PASSWORD=testpass postgres:16-alpine -c fsync=off
  export DATABASE_URL="postgres://postgres:testpass@$address/postgres"
  # Over TCP: the server that first sets up the database only has a socket.
  wait_for PostgreSQL docker exec "$container" pg_isready --host 127.0.0.1
fi
if [[ -z "${TEST_REDIS_URL:-}" ]]; then
  start Redis 6379 redis:7-alpine
  export TEST_REDIS_URL="redis://$address"
  wait_for Redis docker exec "$container" redis-cli ping
fi

cargo test --locked --workspace
# Some tests of this crate need features that the gateway does not turn on.
cargo test --locked -p ferrox-providers --all-features
# These are ignored by default, because they need Redis or PostgreSQL.
cargo test --locked -p ferrox -- --ignored redis_backend usage_writer
