decision-dependencies:
    uv run --no-project python scripts/check_decision_dependencies.py

decision-allocations:
    cd rust && cargo test -p decision-checks -p node -p node-runtime --locked

decision-sizes:
    cd rust && cargo test -p ids -p market-data -p money -p node -p node-runtime --locked

decision-instructions:
    cd rust && cargo bench -p decision-checks --bench instructions --locked

decision-wall-clock:
    cd rust && cargo bench -p decision-checks --bench wall_clock --locked
