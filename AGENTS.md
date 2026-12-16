# rptagfs

`BUGS.md` is a scratch bug tracker — untracked, and it goes away once the
list is clear. Committed code cites durable sources or states its
rationale inline: no scratch files (`BUGS.md`, local notes), no volatile
values (commit SHAs move on amend).

Reviewing a diff: every filename a new comment names should be tracked
(`git ls-files`); an untracked name is a dangling reference.

## Pointers

- **Domain vocabulary** — `GLOSSARY.md`: basename, tag set, ffn and their
  _Avoid_ lists; consult when naming domain concepts in code or comments.
- **Semantics contracts** — `docs/adr/`: the durable rename and
  overwrite-rename decisions; code and comments must not contradict them.
- **Real-mount testing** — `e2e-tests/run.sh`: conformance driven with
  standard tools; mounting may need a user+mount namespace (`unshare -Urm`),
  which the suite self-detects.
