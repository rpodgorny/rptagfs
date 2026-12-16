# Coding standards

Judgement-call rules for reviewing diffs — things no guardrail (fmt, clippy,
CI) can enforce. A rule that can be written as a check belongs in the
tooling, not here.

## Shared helpers: keep the consumer list current

When a diff adds a consumer of a shared helper, update the doc comment that
enumerates its consumers in the same change. `FsState::denotation` names the
handlers that resolve through it; routing another handler through it means
extending that list.

## Test names: promise only what the test asserts

A test name must not imply a guarantee the test does not check. A
single-threaded test is not named after a race it does not exercise:
"changes the physical file" states what is asserted; "lands on the physical
file" reads as race coverage.
