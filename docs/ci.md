# CI setup

The first push intentionally omits `.github/workflows/ci.yml` because the
GitHub App used for publishing may not have workflow-file permission. Add this
file manually in GitHub, or in a later push with workflow permission:

```yaml
name: CI

on:
  push:
  pull_request:

jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - uses: dtolnay/rust-toolchain@stable
        with:
          components: rustfmt, clippy
      - run: cargo fmt --all -- --check
      - run: cargo clippy --all-targets -- -D warnings
      - run: cargo test --locked
      - run: bash -n install.sh scripts/test-install.sh
      - run: ./scripts/test-install.sh
```
