# Contributing to OptScale Kompressor

Issues and pull requests are welcome.

## Before you start

Run `make check`. It is exactly what CI gates on — lint, the full test suite,
the corpus replay against its recorded baseline, and the documentation check —
and it is the fastest way to find out whether a change is viable.

```bash
make check
```

## The rules a change has to respect

This project trades flexibility for a guarantee, so a few things are not
negotiable:

1. **Determinism.** The same input must compress to the same bytes on any
   machine, in any later run. The engine crate has no I/O, no clock and no
   randomness; iteration order must not reach the output. A compressor must
   never read the conversation around the payload it is given.
2. **The four invariants.** Never larger, every shrink accounted for,
   deterministic, fail open. They are enforced centrally and checked over the
   whole corpus — a change that violates one fails `make bench`, which is the
   intended outcome.
3. **Measure, then claim.** Comments and docs in this repository carry numbers.
   If you change behaviour, replace the number with the one you measured and say
   how. A plausible claim with no measurement behind it is worse than silence.

## Module layout

- **A file that grows becomes a directory of the same name.** Its `mod.rs` says
  what the parts are and re-exports what moved into them, so no `use` outside
  the directory changes.
- **Visibility widens by one step.** An item two halves share is `pub(super)`;
  `pub(crate)` is for a caller outside the directory, and `pub` for another
  crate. The `unreachable_pub` lint holds this.
- **Dependencies inside a directory go one way.** What two siblings both need
  lives in `mod.rs` or in a file both import.
- **Unit tests sit beside the code**, in `bar_tests.rs` for `bar.rs`:

  ```rust
  #[cfg(test)]
  #[path = "bar_tests.rs"]
  mod tests;
  ```

- **Sizes have limits**: 800 lines of production code to a file, 1,200 to a test
  file, 150 to a function. `make size-check` enforces them, and `make lint` runs
  it. An exception is recorded by name, with its reason, in
  `scripts/dev/module-size.json`; it may shrink and not grow.
  `scripts/dev/module-size.py --update` re-records after it shrinks.

A change that moves code moves it unedited, and a change to what the code does
comes separately. For the proxy, `make replay-diff` shows that nothing the
provider receives has changed.

## Things that move a gate

`make bench-save` re-records `fixtures/baseline.json`, and `make golden`
re-records the compression vectors. Both change what the tests compare against,
so both prompt before they run. Moving either is a deliberate act: say in the
pull request what moved and why it should.

Adding payloads to `fixtures/corpus.jsonl.gz` also moves the baseline. The
corpus is meant to track what real agent traffic contains, including the
payloads the engine declines — a corpus of things that compress well is a
flattering benchmark, not a gate.

## Documentation

`scripts/docs/check.py` runs as part of `make check`. It verifies that every
documented command and HTTP endpoint exists, that the configuration reference in
`docs/DESIGN.md` is byte-identical to `kompressor check-config --config /dev/null`,
that every `§` cross-reference resolves, and that relative links point at files
that exist. Documentation drift fails the build on purpose.

Diagrams live in `docs/charts/` as `*.drawio.png` — one file each, a PNG that
renders anywhere with its drawio XML embedded in it. Open one in drawio, edit,
save: the picture and the diagram update together, and there is no export step
to forget. `make diagrams` only re-renders them all at the same scale, which is
worth running if you saved one at a different zoom.

## Commits and sign-off

Commits need a Developer Certificate of Origin sign-off:

```bash
git commit -s
```

That adds a `Signed-off-by` line certifying you have the right to submit the
work under this project's licence. See https://developercertificate.org.

## Code of conduct

Everyone taking part in this project — issues, pull requests, reviews and
discussions — is expected to follow the
[Code of Conduct](CODE_OF_CONDUCT.md). Report unacceptable behaviour to
info@hystax.com.

## Security

Please report security issues privately as described in [SECURITY.md](SECURITY.md),
not in public issues. That address is a different one, and deliberately so: a
vulnerability goes to security@hystax.com.

## Licence

Contributions are accepted under the MIT licence, the same as the rest of the
repository.
