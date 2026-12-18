tracked-files:
    python3 -m unittest discover -s scripts -p test_tracked_files.py
    python3 scripts/check_tracked_files.py

decision-dependencies:
    uv run --no-project python scripts/check_decision_dependencies.py

# Build the documentation site into docs-site/out and check its links. Needs Node 22.15 or later.
docs:
    cd docs-site && npm ci --no-fund && npm run build

config-reference:
    uv run --no-project --with-requirements scripts/requirements.txt python scripts/check_config_reference.py

decision-allocations:
    cd rust && cargo test -p controls-engine -p data-engine -p decision-checks -p execution-engine -p node -p node-runtime -p strategy-engine --locked

decision-sizes:
    cd rust && cargo test -p controls-engine -p data-engine -p execution-engine -p ids -p market-data -p money -p node -p node-runtime -p strategy-engine --locked

decision-instructions:
    cd rust && cargo bench -p decision-checks --bench instructions --locked

decision-wall-clock:
    cd rust && cargo bench -p decision-checks --bench wall_clock --locked

# The contract tests that need PostgreSQL (journal-postgres, projections-postgres), PostgreSQL plus
# NATS with JetStream (outbox, and adapter-acceptance's end-to-end run) and NATS with JetStream
# alone (facts-nats), against throwaway containers on local ports 55433, 54222 and 54223. Needs Docker.
# Keep the image digests in step with .github/workflows/ci.yml.
database-tests:
    #!/usr/bin/env bash
    set -euo pipefail
    pg=""; nats=""; restricted=""
    trap 'docker stop $pg $nats $restricted >/dev/null 2>&1 || true' EXIT
    pg=$(docker run -d --rm -p 127.0.0.1:55433:5432 -e POSTGRES_PASSWORD=test postgres:17@sha256:97fb53376be3e4fb1a8a61421daa69dcc3bf2fa39bda3259f5245f9a455af1a9)
    image=nats:2@sha256:6de28a10aa577754e6075e0471b4c9c700d62effc23ad62574f7302646210493
    nats=$(docker run -d --rm -p 127.0.0.1:54222:4222 "$image" -js)
    restricted=$(docker run -d --rm -p 127.0.0.1:54223:4222 -v "$PWD/rust/crates/facts-nats/tests/users.conf:/users.conf:ro" "$image" -c /users.conf)
    for _ in $(seq 60); do docker exec "$pg" pg_isready -U postgres >/dev/null 2>&1 && break; sleep 1; done
    docker exec "$pg" pg_isready -U postgres >/dev/null
    export FACTS_TEST_RESTRICTED_NATS_URL=nats://127.0.0.1:54223
    echo "FACTS_TEST_RESTRICTED_NATS_URL=$FACTS_TEST_RESTRICTED_NATS_URL"
    JOURNAL_TEST_DATABASE_URL=postgres://postgres:test@127.0.0.1:55433/postgres \
    OUTBOX_TEST_DATABASE_URL=postgres://postgres:test@127.0.0.1:55433/postgres \
    PROJECTIONS_TEST_DATABASE_URL=postgres://postgres:test@127.0.0.1:55433/postgres \
    OUTBOX_TEST_NATS_URL=127.0.0.1:54222 \
    FACTS_TEST_NATS_URL=nats://127.0.0.1:54222 \
    ACCEPTANCE_TEST_DATABASE_URL=postgres://postgres:test@127.0.0.1:55433/postgres \
    ACCEPTANCE_TEST_NATS_URL=nats://127.0.0.1:54222 \
    cargo test --manifest-path rust/Cargo.toml -p journal-postgres -p outbox -p projections-postgres -p facts-nats -p adapter-acceptance --locked -- --ignored --test-threads=1
