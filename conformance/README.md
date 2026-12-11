# CEL Conformance Tests

This crate provides a test harness for running the official CEL conformance tests from the [cel-conformance](https://github.com/cel-expr/cel-conformance) repository against the cel-rust implementation. The core protos the tests import (`checked`, `eval`, `value`) come from [cel-spec](https://github.com/cel-expr/cel-spec).

## Running the Tests

To run all conformance tests:

```bash
cargo test -p conformance 
```

## Updating conformance tests

The targeted versions are defined in Cargo.toml `[package.metadata.generate]`: `cel_conformance_version`
for the tests and test protos, `cel_spec_version` for the core protos (v0.27.0 or later, since earlier
releases still carry the test protos). To change a version, edit the value and run

```bash
cargo run -p conformance --features skip-version-check --bin generate
cargo fmt -p conformance
```

to regenerate test code. If the new version removed or renamed tests, `generate` lists the
`src/bin/ignored.txt` entries that no longer match any test and stops. Check the list, then delete
those lines, or run the same command again with `-- --remove-unmatched` to delete them and finish.
Then run the tests to see if there are any new failures. If there are,
either fix code to allow them to pass, or mark them ignored for tracking. To update the list of
ignored tests,

```bash
cargo test -p conformance | cargo run -p conformance --bin update_ignored
```

and regenerate again (followed by `cargo fmt -p conformance`). The update merges into
`src/bin/ignored.txt`: new failures are appended, tests marked `should panic` that now pass are
removed, and existing entries and `#` comments are kept. It writes nothing unless the log is
complete. To rebuild the list from scratch, empty `src/bin/ignored.txt`, regenerate, run the
update above, and regenerate again.
