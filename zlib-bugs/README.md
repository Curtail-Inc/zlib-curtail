# zlib bugs reported upstream

Small C programs that show bugs in zlib that zlib-curtail doesn't have. Each one builds against any zlib
and says in its first comment what to build it with and what it shows. We reported both to the zlib
project before publishing zlib-curtail.

| Program | zlib | What it shows | Reported |
|---|---|---|---|
| [gzclose-stale.c](gzclose-stale.c) | 1.3.1 | `gzclose` after a failed `gzwrite` reads the caller's freed buffer, a second path to CVE-2026-85091 that needs no `gzclearerr`. Fixed in 1.4. | [madler/zlib#1292](https://github.com/madler/zlib/issues/1292#issuecomment-7499399454) |
| [gzseek-overflow.c](gzseek-overflow.c) | 1.4 | `gzseek` after `gzungetc` at the start of a file overflows a signed `off_t`. Found independently; first reported in [madler/zlib#1361](https://github.com/madler/zlib/pull/1361). | [madler/zlib#1361](https://github.com/madler/zlib/pull/1361#issuecomment-7499399760) |

Build one against a zlib built with sanitizers, for example:

```sh
cc -fsanitize=address,undefined -I/path/to/zlib gzclose-stale.c /path/to/zlib/libz.a -o gzclose-stale
./gzclose-stale /tmp/out.gz
```
