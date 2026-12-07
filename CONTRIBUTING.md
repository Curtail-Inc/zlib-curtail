# Contributing to zlib-curtail

Thank you for helping. Bug reports, fixes and improvements are welcome.

## Reporting a problem

Open an issue with what you ran, what you expected and what happened. For a difference from zlib,
include the smallest input and sequence of calls that shows it, and what zlib 1.3.1 does with them.
Report security problems privately, as [SECURITY.md](SECURITY.md) describes.

## The rules a change must keep

- **zlib-curtail behaves as zlib 1.3.1 does.** Its compressed output is byte for byte zlib's for the same
  input, settings and calls, and it returns zlib's results and messages. A change that is faster or
  smaller but changes an output byte is a bug. Where zlib's behavior is surprising, zlib-curtail keeps it.
  The exceptions are memory errors and crashes, and bugs that zlib 1.4 fixed within the same
  interface, where zlib-curtail follows 1.4; [docs/DIFFERENCES.md](docs/DIFFERENCES.md) lists each one.
- **The engine is safe Rust.** `core/` forbids `unsafe` code. `unsafe` belongs only in the C
  interface (`src/`), where C pointers become slices and references, and every `unsafe` block has a
  `// SAFETY:` comment that says why it is sound.
- **The C interface stays thin.** It checks the caller's arguments, calls the engine, and writes back
  the fields zlib documents. Algorithms go in `core/`.
- **No new dependencies** in `core/` and `zlib-curtail/`. The C library uses only `libc`, and `bindgen` to
  read `zlib.h` at build time.
- **Rust versions.** `zlib-curtail-core` and `zlib-curtail` build with Rust 1.88 (their `rust-version`); the C
  library needs 1.99. Raising either is a change to note in [CHANGELOG.md](CHANGELOG.md).

## Checking a change

Run the checks under "Testing" in the [README](README.md): clippy and rustdoc without warnings, every
crate's tests, and the installed C library checked against zlib 1.3.1 (`tests/exports.sh`,
`tests/c/run.sh`). Add a unit test for the behavior you change, next to the code in `core/`.

A change to compression or decompression must keep zlib-curtail's output identical to zlib 1.3.1's, byte
for byte: compare the two on your inputs, at every level and strategy you touch, and add a unit test
for each case. Also run the engine's tests under Miri: `cargo +nightly miri test -p zlib-curtail-core --lib`.

## Releasing

- **Crates.io.** `zlib-curtail-core` (the engine) and `zlib-curtail` (the Rust API) are meant for crates.io,
  published in that order. `libz-curtail` is the C library, released as source with `install.sh`, not as
  a crate. Until the project's public repository exists, every crate keeps `publish = false`; then
  that line comes out, `homepage` and `documentation` are added (`repository` is set) to the manifests, and
  `cargo publish --dry-run -p zlib-curtail-core -p zlib-curtail` must pass before publishing.
- **Versions.** `zlib-curtail` and `zlib-curtail-core` follow semantic versioning (0.5.0 now) and are released
  together, with the same version. The C library (`libz-curtail`) carries the version of the zlib release
  it reproduces (1.3.1), from `[workspace.package]`: `zlibVersion()`, the SONAME and the install
  file names depend on it.
- **Rust versions.** `rust-version` is 1.88 for `zlib-curtail-core` and `zlib-curtail` and 1.99 for `libz-curtail`.
  Releases are built with the toolchain in `rust-toolchain.toml`.

## License

zlib-curtail is under the zlib License (see [LICENSE](LICENSE)). By contributing, you agree that your
contribution is licensed under it too.
