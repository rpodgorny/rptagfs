run *args:
  cargo run --release -- {{args}}

test:
  cargo test

nextest:
  cargo nextest run

check:
  cargo fmt --check
  cargo clippy --all-targets -- -D warnings
  @just test

fmt:
  cargo fmt

clippy:
  cargo clippy --all-targets -- -D warnings

audit:
  cargo audit

e2e-tests:
  cargo build
  ./e2e-tests/run.sh
