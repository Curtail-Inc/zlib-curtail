# zlib-curtail

zlib-curtail is an independent reimplementation of the zlib compression library, version 1.3.1, in Rust,
by Curtail. It is not affiliated with or endorsed by zlib's authors, Jean-loup Gailly and Mark Adler.
You can use it in two ways:

- **From C (or any language that links zlib):** as `libz.so.1` on Linux or `libz.1.dylib` on macOS,
  a drop-in replacement for zlib 1.3.1. It has the same functions (and, on Linux, symbol versions and
  SONAME), and works with the same `zlib.h`. You can rebuild programs against it, or on Linux swap it
  in under programs that are already built.
- **From Rust:** as the `zlib-curtail` crate, a safe, idiomatic API for deflate, zlib and gzip streams and
  CRC-32 and Adler-32 checksums.

Both use the same engine. It reads and writes raw deflate (RFC 1951), zlib (RFC 1950) and gzip
(RFC 1952) data. Its compressed output is byte for byte what zlib 1.3.1 produces with the same
settings, at every level and strategy. It decompresses everything zlib does, and reports the same
errors and messages.

zlib-curtail behaves exactly as zlib 1.3.1 wherever 1.3.1's behaviour is documented or stable. Where
1.3.1 crashes, has undefined behaviour or corrupts memory, zlib-curtail refuses safely, and where zlib 1.4
fixed a bug in 1.3.1 within the same interface, zlib-curtail behaves as 1.4 does. Each such case is
listed in [docs/DIFFERENCES.md](docs/DIFFERENCES.md).

The algorithms (checksums, inflate, deflate, Huffman coding, gzip file buffering) are in safe Rust:
the crate forbids `unsafe` code. Only the C interface layer uses `unsafe`, to turn C pointers into
Rust slices and references. Each such use is checked against zlib's documented rules for that
argument.

## Using it from C

### Build and install

You need Rust 1.99 or later (with `rustup`, the toolchain in `rust-toolchain.toml` is installed
automatically), a C compiler, and libclang (used by `bindgen` to read `zlib.h`).

- **Debian or Ubuntu:** `sudo apt-get install build-essential libclang-dev pkg-config`
- **macOS:** the Xcode command line tools (`xcode-select --install`) provide the compiler and libclang.

Then build and install:

```sh
./install.sh /usr/local          # or any prefix; DESTDIR=... is honoured for staged installs
```

This installs the library with the same file names and links as zlib's own install:

| | Linux | macOS |
|---|---|---|
| library | `lib/libz.so.1.3.1` | `lib/libz.1.3.1.dylib` |
| name programs record | `libz.so.1` (SONAME) | `PREFIX/lib/libz.1.dylib` (install name) |
| links | `lib/libz.so.1`, `lib/libz.so` | `lib/libz.1.dylib`, `lib/libz.dylib` |
| headers | `include/zlib.h`, `include/zconf.h` (zlib 1.3.1's own) | the same |
| pkg-config | `lib/pkgconfig/zlib.pc` | the same |

The installed library is stripped. Set `STRIP=no` to keep its line-table debug information (about
5 MB more). To build without installing, run `cargo build --release -p libz-curtail`. The library is
`target/release/libz.so` (`libz.dylib` on macOS).

### Compiling and linking

Programs are written exactly as for zlib: include `zlib.h` and link with `-lz`. The
[zlib manual](https://zlib.net/manual.html) documents every function.

```sh
cc -I/usr/local/include app.c -L/usr/local/lib -lz -o app
cc $(pkg-config --cflags zlib) app.c $(pkg-config --libs zlib) -o app
```

With **CMake**, `find_package(ZLIB)` finds it. Point it at the prefix if that isn't a default one:

```sh
cmake -DZLIB_ROOT=/usr/local ..
```

```cmake
find_package(ZLIB REQUIRED)
target_link_libraries(app PRIVATE ZLIB::ZLIB)
```

With **Meson**, `dependency('zlib')` finds it through pkg-config. With **Autotools**,
`PKG_CHECK_MODULES([ZLIB], [zlib])` or `AC_CHECK_LIB([z], [inflate])` does.

### Which zlib a program loads

Linking chooses the library a program is *built* against. On Linux, the dynamic loader chooses the
`libz.so.1` it *runs* with, and most Linux systems already have one: zlib itself. The output is
byte for byte the same either way, so nothing tells you which one you got. Check with `ldd`:

```sh
$ ldd ./app | grep libz
	libz.so.1 => /usr/local/lib/libz.so.1 (0x0000ffff9a9b0000)
```

On Debian and Ubuntu, the loader searches the multiarch directories (`/lib/aarch64-linux-gnu`, ...)
before `/usr/local/lib` on some architectures (64-bit ARM, for one) and after it on others (x86_64).
A program built as above with zlib-curtail in `/usr/local/lib` can therefore still load the system's
zlib. To be sure it loads zlib-curtail, choose one of these:

- **One program:** record the directory in the program with an rpath (CMake does this for libraries
  outside the system directories):
  ```sh
  cc $(pkg-config --cflags zlib) app.c $(pkg-config --libs zlib) -Wl,-rpath,/usr/local/lib -o app
  ```
  or run it with `LD_LIBRARY_PATH=/usr/local/lib ./app`.
- **Every program on the system:** install into the multiarch directory under `/usr/local`, which the
  loader searches before the system's own, and refresh the loader's cache:
  ```sh
  cargo build --release --lib -p libz-curtail   # build as yourself, not as root
  sudo BUILD=no LIBDIR=/usr/local/lib/$(gcc -print-multiarch) ./install.sh /usr/local && sudo ldconfig
  ```
  Programs that link zlib statically are not affected.

On macOS, a program records the library's full install name when it is linked (`otool -L ./app`
shows it), so it loads the zlib-curtail it was built against. Programs built against the system's zlib
keep using it.

### Replacing zlib under existing programs

Linux programs already linked against zlib 1.x load `libz.so.1` at run time, so they can use zlib-curtail
without being rebuilt: run them with `LD_LIBRARY_PATH` set, or install system-wide as above.

See [docs/C.md](docs/C.md) for compatibility details, and [docs/DIFFERENCES.md](docs/DIFFERENCES.md) for
the few places where zlib-curtail behaves differently from zlib 1.3.1.

## Using it from Rust

```toml
[dependencies]
zlib-curtail = { path = "zlib-curtail" }   # or a git dependency on this repository
```

The crates are not on crates.io. `zlib-curtail-core` and `zlib-curtail` need Rust 1.88 or later.

```rust
use zlib_curtail::{Compression, Format};

let compressed = zlib_curtail::compress(b"hello, hello, hello", Compression::BEST, Format::Gzip);
let original = zlib_curtail::decompress(&compressed, Format::Gzip)?;
```

The crate also has streaming encoders and decoders over `std::io::Read` and `std::io::Write`, a
buffer-level `Encoder`/`Decoder` with zlib's flush modes, gzip headers, preset dictionaries and
checksums. See [zlib-curtail/README.md](zlib-curtail/README.md) and the API documentation
(`cargo doc -p zlib-curtail --open`).

## Repository layout

| Path | Crate | |
|---|---|---|
| `zlib-curtail/` | `zlib-curtail` | the Rust API |
| `core/` | `zlib-curtail-core` | the engine: every algorithm, in safe Rust, with no C types |
| `src/`, `build.rs`, `zlib.map` | `libz-curtail` | the C library: zlib's exported functions over the engine |
| `include/` | | zlib 1.3.1's public headers |
| `tests/` | | checks of the installed C library: its exports, and a C program's output against zlib 1.3.1's |
| `docs/` | | architecture, differences from zlib 1.3.1, and the C library's guide |
| `zlib-bugs/` | | programs that reproduce the zlib bugs we reported upstream |

[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) describes how the pieces fit together.

## Testing

On Linux or macOS:

```sh
cargo clippy --workspace --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps
cargo test --workspace                # unit tests and doc tests of every crate
./install.sh "$PREFIX"                # then, against the installed library:
tests/exports.sh "$PREFIX/lib/libz.so"   # exactly zlib 1.3.1's functions (libz.dylib on macOS)
tests/c/run.sh "$PREFIX"              # a C program built with -lz, pkg-config and CMake prints
                                      # what it prints with zlib 1.3.1 (tests/c/expected/)
tests/adler32-vectorised.sh target/release/libz.so   # Adler-32 compiled to vector code
                                      # (libz.dylib on macOS; the unstripped build install.sh made)
```

The engine also runs under Miri: `cargo +nightly miri test -p zlib-curtail-core --lib`.

These tests check zlib-curtail against itself and against zlib 1.3.1's output for a fixed C program. How
it was checked against zlib 1.3.1 with real programs is described in
[How zlib-curtail was made](#how-zlib-curtail-was-made).

## Platforms

| | C library | Rust crates |
|---|---|---|
| Linux (glibc or musl), 64-bit ARM and x86_64 | yes: ELF SONAME `libz.so.1` and zlib's symbol versions | yes |
| macOS, Apple silicon | yes: `libz.1.dylib`; Mach-O has no symbol versions | yes |
| Linux on other 64-bit architectures | not tested; built as on ARM and x86_64 | not tested |
| other Unix systems | no: the build links with GNU ld's options, as on Linux | not tested |

The library needs a 64-bit `off_t`; the build checks it. On Apple platforms a gzip header's
operating system byte is 19, as zlib writes it there; elsewhere it is 3 (Unix).

## How zlib-curtail was made

Curtail ported zlib-curtail from zlib 1.3.1 and verified it with
[ReFactor TRust™](https://curtail.com/products/refactor-trust), its commercial tool for checking that a
rewrite still behaves like the code it replaces. zlib-curtail was checked against zlib 1.3.1 with real
programs, including zlib's own tests, CPython, git, curl and libpng. It also passes the tests in this
repository. Every deliberate difference from zlib 1.3.1 is listed, with its reason, in
[docs/DIFFERENCES.md](docs/DIFFERENCES.md).

ReFactor TRust's behavioural differencing found three bugs in zlib 1.3.1 during the port, and its
contract checks caught two more. zlib-curtail has none of the eleven zlib 1.3.1 bugs the port work
identified. We also found another way to reach CVE-2026-85091 in zlib 1.3.1 and, independently of an
earlier report, a signed overflow in zlib 1.4's `gzseek`. We posted both to the zlib project before
publishing: [zlib-bugs/](zlib-bugs/) has the programs that reproduce them and links to the posts.

## Credits

zlib-curtail reproduces the behaviour of [zlib](https://zlib.net) 1.3.1, by Jean-loup Gailly and Mark
Adler.

## Maintenance

Curtail published zlib-curtail to show that a C library can be ported to Rust with its behaviour checked
call by call. We don't plan to maintain it long term. If you want to adopt it, fork it: the zlib
License allows that without asking. Open an issue to tell us about your fork, and we will link to
it here.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md), and [SECURITY.md](SECURITY.md) to report a vulnerability.
Changes are listed in [CHANGELOG.md](CHANGELOG.md).

## License

The zlib License, the same as zlib's. See [LICENSE](LICENSE).
