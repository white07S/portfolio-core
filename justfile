decision-dependencies:
    uv run --no-project python scripts/check_decision_dependencies.py

config-reference:
    uv run --no-project --with-requirements scripts/requirements.txt python scripts/check_config_reference.py

decision-allocations:
    cd rust && cargo test -p controls-engine -p data-engine -p decision-checks -p node -p node-runtime -p strategy-engine --locked

decision-sizes:
    cd rust && cargo test -p controls-engine -p data-engine -p ids -p market-data -p money -p node -p node-runtime -p strategy-engine --locked

decision-instructions:
    cd rust && cargo bench -p decision-checks --bench instructions --locked

decision-wall-clock:
    cd rust && cargo bench -p decision-checks --bench wall_clock --locked
