# Replay fixture

A stream holds inputs and the results one library gave for them. A node may resume it
only under a library that gives the same results. `node-app` writes its **replay
revision** (`REPLAY_REVISION` in `src/config/chain.rs`) into each stream's manifest and
refuses a stream that has another one, or none. This fixture holds one revision to its
word. `src/config/replay_tests.rs` replays it.

| File | Contents |
|---|---|
| `config.json` | the configuration document |
| `manifest.json` | the manifest it gives, with the replay revision |
| `turns.jsonl` | one encoded turn per line: the input, the exact outputs and the footer |
| `deliveries.json` | the sequence and destination of each output owed a delivery |
| `snapshot.json` | the state after the fourth turn |
| `state.json` | the state after the last turn |

## When to raise the revision

Raise it whenever the same manifest and input can change state, output bytes, order,
disposition or delivery selection, or an old snapshot would no longer mean the same.
Keep it for compatible changes. A failing fixture means one of these happened: fix the
change, or raise the revision, record the fixture again and tell users in the changelog
that they need a new stream. Never record the fixture again under the same revision to
make a failure pass.

The fixture covers one data-only run. A change it does not exercise can still need a new
revision.

## Record it again

After raising the revision, run this from the Rust workspace. It steps the inputs in
`turns.jsonl` through the current library and overwrites the other files and the turns.
Then check the difference.

```sh
REPLAY_FIXTURE_WRITE=1 cargo test --locked -p node-app --lib replay_tests::
```
