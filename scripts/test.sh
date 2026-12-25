#!/usr/bin/env bash
# Runs the whole test suite, as CI does. Used by `make test` and the pre-commit
# hook. Fails if any test fails or cannot be run.
#
# The control plane tests need PostgreSQL. They use the server in DATABASE_URL
# if that is set, else a temporary one in Docker.
set -euo pipefail
cd "$(dirname "$0")/.."

if [ -z "${DATABASE_URL:-}" ]; then
  if ! docker info >/dev/null 2>&1; then
    echo "The tests need PostgreSQL: start Docker, or set DATABASE_URL to a superuser connection." >&2
    exit 1
  fi
  # The same image as in CI. Without fsync, creating the test databases is faster.
  postgres=$(docker run --detach --rm --publish 127.0.0.1::5432 \
    --env POSTGRES_PASSWORD=testpass postgres:16-alpine -c fsync=off)
  trap 'docker stop --time 1 "$postgres" >/dev/null' EXIT
  # Over TCP: the server that first sets up the database only has a socket.
  for attempt in $(seq 60); do
    docker exec "$postgres" pg_isready --quiet --host 127.0.0.1 && break
    if [ "$attempt" -eq 60 ]; then
      echo "PostgreSQL did not start within a minute." >&2
      exit 1
    fi
    sleep 1
  done
  address=$(docker port "$postgres" 5432/tcp)
  export DATABASE_URL="postgres://postgres:testpass@$address/postgres"
fi

cargo test --locked --workspace
# Some tests of this crate need features that the gateway does not turn on.
cargo test --locked -p ferrox-providers --all-features
