## What changed and why

## How you checked it

- [ ] `cargo fmt --all --check`
- [ ] `cargo clippy --workspace --all-targets -- -D warnings`
- [ ] `cargo test --workspace`
- [ ] For a decoder or an accounting change: the truth tests, with the numbers below

Truth test numbers (paste the table rows, not a summary):

## Pass marks

- [ ] No pass mark in `docs/DESIGN.md` or in a test was loosened. If one was missed, the real number is stated above.
- [ ] No `unwrap`, `expect`, unchecked indexing or unchecked arithmetic on bytes read from a target process.
- [ ] User-visible changes are in `CHANGELOG.md` under Unreleased.
