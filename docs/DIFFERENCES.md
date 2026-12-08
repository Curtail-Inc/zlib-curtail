# zlib-curtail and zlib's behaviour

zlib-curtail behaves exactly as zlib 1.3.1 wherever 1.3.1's behaviour is documented or stable, including
behaviour zlib.h doesn't document that programs rely on. On valid data and valid calls its results are
zlib 1.3.1's, and its compressed output is byte for byte the same.

This page lists the exceptions, and why each one doesn't break a program written for zlib 1.3.1:

- **Memory errors and crashes.** Where zlib 1.3.1 reads or writes memory it shouldn't, crashes, or has
  undefined behaviour, zlib-curtail returns a result instead. No program can rely on what 1.3.1 does there.
- **Bugs fixed in zlib 1.4.** Where zlib 1.4 fixed a bug in 1.3.1 within the same interface, zlib-curtail
  behaves as 1.4 does. It takes none of 1.4's new features: no new functions or mode letters. `gzopen`
  ignores 1.4's `G` and `N` mode letters, as 1.3.1 does, so `N` doesn't make the file non-blocking and
  `G` doesn't refuse a file that isn't gzip.
- **Details outside the interface**, such as how memory is allocated: [C.md](C.md).

It also lists the zlib 1.3.1 behaviour that zlib-curtail keeps although later zlib releases changed it.

## Where zlib-curtail differs from zlib 1.3.1

### Memory errors on invalid compressed data

zlib 1.3.1 has two memory errors that malformed compressed data can trigger. zlib 1.4 fixed both,
and zlib-curtail behaves as 1.4 does. Valid data decodes exactly as before.

| | zlib 1.3.1 | zlib-curtail |
|---|---|---|
| A zlib header asks for a window larger than 32 KiB, on a stream opened with `windowBits` 0 | Refuses the header (`Z_DATA_ERROR`, "invalid window size") but keeps the size. After `inflateReset`, the next stream uses a window of up to 8 MiB, and `inflateGetDictionary` can write that much into a buffer zlib.h says needs only 32,768 bytes. | Refuses the header without keeping the size. The window, and what `inflateGetDictionary` writes, stay within 32 KiB. |
| `inflateBack` meets a distance that reaches before the start of the output, after its fast decoder starts again partway through the first window's worth of output (at a later block, say), whether the input arrives in one piece or several | Can accept the distance and copy bytes of the caller's window that were never written into the output, then return `Z_STREAM_END`. | Refuses the distance: `Z_DATA_ERROR`, "invalid distance too far back". A distance longer than the window, which zlib 1.3.1 takes as one into the output already written (the distance less the window's size), is taken as zlib 1.3.1 takes it. |

### Calls zlib 1.3.1 crashes on, or that are undefined there

zlib-curtail returns a result for these instead of crashing or reading invalid memory. The results are
the closest match to zlib's documented conventions. A program can't depend on zlib 1.3.1's
behaviour here, because there isn't any: it crashes, or what it does depends on leftover memory.

| Call | zlib 1.3.1 | zlib-curtail |
|---|---|---|
| `gzread`, `gzfread`, `gzwrite`, `gzfwrite` with a `NULL` buffer and a nonzero length that fits in an `int`, `gzputs` with a `NULL` string | Crashes | Returns 0 |
| `inflateSetDictionary` on a raw stream with a `NULL` dictionary and a nonzero length | Crashes | Takes it as an empty dictionary: `Z_OK` |
| `gzopen(path, NULL)` | Crashes | Returns `NULL` |
| `gzseek` on a file being written, by an offset that overflows `off_t` when added to a seek still pending from an earlier call | Undefined (signed overflow) | Returns -1 |
| `gzseek` to a position that cannot be reached from `gztell` of -1 (after `gzungetc` at the start) without overflowing `off_t` | Undefined (signed overflow) | Returns -1 |
| Reading or writing through `gzopen` or `gzdopen` at a position so near the largest `off_t` that the count of bytes read or written passes it (reachable by `gzseek` on a device whose `lseek` does not move) | Undefined (signed overflow) | Fails with `Z_DATA_ERROR` "position overflow", and the position stays at the last one that fits. `gzwrite`, `gzfwrite`, `gzputs` and `gzprintf` refuse the whole call and write nothing (`gzprintf` returns `Z_DATA_ERROR`). `gzgets` drops the chunk that crosses the limit. Only `gzread` and `gzputc` stop at the limit: `gzread` returns the bytes up to it, then -1 on the next call. The end of the input at the limit is not an error |
| `gzoffset64` on a file being read, when `lseek`'s result minus the unused input overflows (`lseek` returned a large negative value) | Undefined (signed overflow) | Returns -1 |
| Writing to a new gzip file after `gzseek` forward, with no data written yet | Takes the zeros the seek should add from uninitialized memory, so the file holds leftover heap bytes where it should hold zeros | Writes zeros |
| `gzopen` for writing, then reading the `next` field of the returned `gzFile` (the `gzgetc` macro's field) | Uninitialized | `NULL` (with `have` 0) |
| `gzwrite` fails, then the program frees its buffer and calls `gzclose`, or `gzclearerr` and `gzwrite` | Can read the freed buffer (use after free) | Keeps its own copy of the data it holds |
| `deflatePrime` called again and again before any output is taken | Accepts every call and writes past its pending buffer | Accepts as many bits as the buffer holds, then returns `Z_BUF_ERROR` |
| `deflatePrime` called again and again after `deflate` has buffered symbols (such as `deflate` with `Z_NO_FLUSH`) | Accepts every call, and the bits overwrite the buffered symbols; the next flush reads past a table (zlib 1.4 has the same overwrite) | Accepts bits only up to where the buffered symbols start, then returns `Z_BUF_ERROR` |
| `deflatePrime` after `deflate` has left part of its output pending | Writes the bits at the start of its pending buffer instead of after the pending output, so the output can include bytes never written for this stream: leftover heap memory | Same placement, so the output is corrupt in the same way, but the bytes never written are zeros, so the output doesn't depend on leftover memory |
| `inflatePrime` of whole bytes, then `inflate` returns through its fast decoder having read fewer bytes than were primed | Moves `next_in` back before the start of the caller's input, and the next call reads the memory there | Stops `next_in` at the start of the caller's input |
| `inflateGetHeader` with a `NULL` header on a stream that can read gzip | Crashes | `Z_OK`; no header is filled in |
| `inflateBack` with a `NULL` `in` or `out` function | Crashes | `Z_STREAM_ERROR` |
| `inflateBack` on a stream set up by `inflateInit` instead of `inflateBackInit` | Undefined: uses that stream's state as if `inflateBackInit` had set it up | `Z_STREAM_ERROR` |
| `adler32` or `adler32_z` with a `NULL` buffer and a length of 1 | Crashes | Returns 1, as for any `NULL` buffer |
| `compress`, `compress2`, `uncompress` or `uncompress2` with a `NULL` `destLen`, or `uncompress2` with a `NULL` `sourceLen` | Crashes (zlib 1.4 too) | `Z_STREAM_ERROR` |

## zlib 1.3.1 bugs that zlib 1.4 fixed

zlib-curtail behaves as zlib 1.4 does in each of these. Each corrects 1.3.1 within its interface: a wrong
count, a result lost or left stale, a call that never returns, or a state that wasn't safe to use.

**inflate and deflate**

- After `Z_NEED_DICT`, `total_in` counts the header bytes `inflate` consumed.
- `inflateReset` restores the wrapper and window size the stream was opened with, so a check
  skipped after `inflateSync` is made again, and with `windowBits` 0 the next header sets the window.
- `inflateSync` before any header has been read uses a 32 KiB window.
- `inflateInit`, the resets and a successful `inflateSync` set `data_type` to 0.
- `deflateResetKeep` in the middle of a stream keeps the window but drops the input not yet
  compressed and any match in progress, so the old stream's input doesn't reach the new one.
  The strings the hash chains hold for the last two positions of the kept window were made with
  the dropped input, so they are taken out and made again from the input that follows. zlib 1.4
  keeps them, and a later match through one of them can decode to different bytes with
  `Z_STREAM_END` (upstream zlib pull request 1401, still open). The output after a reset that
  dropped input is that pull request's. With no input dropped it is byte for byte zlib 1.4's.
- `deflateReset` and `deflateResetKeep` return the gzip header to the default, as zlib.h says.
- `deflateSetDictionary` on a raw stream that has taken in input not yet compressed returns
  `Z_STREAM_ERROR`, as zlib.h promises. In 1.3.1 it returned `Z_OK` and could drop that input.
- A raw deflate stream whose output exactly fills the buffer on `Z_FINISH` returns `Z_STREAM_END`, as
  zlib.h promises. In 1.3.1 it returned `Z_OK`, and the next call returned `Z_STREAM_END`.
- `deflateBound` still counts the stream's wrapper after the trailer is written: 1.3.1 counted 6 bytes
  for any wrapper there, too few for gzip. Without a stream it allows 18 bytes for the wrapper, as for
  gzip, instead of 6.
- `deflateBound` and `compressBound` stop at the largest `uLong` instead of wrapping around to a small
  value for lengths near it.
- A failed `deflateCopy` or `inflateCopy` leaves the destination's `state` `NULL`, so ending it is
  safe.
- `crc32_combine`, `crc32_combine64` and `crc32_combine_gen` with a negative length, and
  `crc32_combine_op` with an operator of 0, return 0 instead of never returning.
- Memory is freed with the stream's `zfree` and `opaque` as they are at the call that frees it.
- `uncompress` and `uncompress2` report `Z_DATA_ERROR` when the stream stops with all of the input used,
  so it is incomplete, and `Z_BUF_ERROR` when it stops with input left, so `dest` is too small. 1.3.1
  reported `Z_BUF_ERROR` for an incomplete stream that had filled `dest`, and `Z_DATA_ERROR` for a valid
  stream with output when `*destLen` was 0. With `*destLen` 0, the input used ends at the first byte
  of output.

**gz functions**

- Data decompressed before an error is returned first: `gzread`, `gzgets` and `gzgetc` return it,
  `gzungetc` can still push a byte back, and the error comes with the next call. In 1.3.1 the data was
  lost. Input read from the file in the same call as a failed read is still dropped, as in 1.3.1 and 1.4.
- A non-blocking descriptor that isn't ready (`EAGAIN`) gives `Z_ERRNO` that the caller can retry.
  `gzwrite`, `gzfwrite` and `gzputs` return the bytes taken before the stall. `gzprintf` returns
  `Z_BUF_ERROR` ("stalled write on gzprintf") when the stall leaves no room. `gzread` reports a stall
  that produced nothing as -1, not as the end of the file. In 1.3.1 a stall was a fatal error.
- A `gzflush(file, Z_FINISH)` that stalls and is retried with `Z_FINISH` keeps the stream. The retry
  itself writes nothing: the next flush or `gzclose` writes the member, then an empty member that the
  retry starts. Without the retry the stream is lost. Both are as in 1.4.
- A failed write drops the caller's bytes, and `gzclose` doesn't try them again.
- A gzip file is recognised by four header bytes, so a file of 1 to 3 bytes is read as plain data.
- After the first gzip member, data that fails before decoding anything is trailing garbage and ends
  the file. A member cut short is "unexpected end of file".
- A `gzseek` that fails changes nothing, so a seek still pending from an earlier call is kept.
  Once a read reaches the end of the file, `gztell` doesn't count the rest of a skip past it.
  A `gzseek` that succeeds sets the position again, so after a read past the end, `gztell` agrees with
  what `gzseek` returned and a second `SEEK_CUR` adds to the first, as in 1.3.1. zlib 1.4 loses the
  first seek's skip there (upstream zlib pull request 1407, still open).
- `gzdirect` on a file with a pending seek applies the seek instead of discarding it.
- `gzgets` with a length of 1 returns an empty string instead of `NULL`.
- `gzdopen` with any negative descriptor returns `NULL`. In 1.3.1 a descriptor below -1 opened (and for
  writing, created) a file named `<fd:N>`.

## zlib 1.3.1 behaviour zlib-curtail keeps

Later zlib releases changed these too, but programs may depend on 1.3.1's behaviour, and none of them
reads or writes memory it shouldn't. If you need a later zlib's behaviour, check for it in your
program.

- A flush with nothing written since a `gzflush(file, Z_FINISH)` starts no new gzip member (unless the
  finish stalled: see the non-blocking bullets above). zlib 1.4 starts one for any flush: `gzclose` or a
  second `Z_FINISH` adds an empty member, and `Z_SYNC_FLUSH`, `Z_FULL_FLUSH` or `Z_PARTIAL_FLUSH`
  starts a member with an empty flush block, so the data written next has different bytes.
- The `e` mode (close on exec) has no effect in `gzdopen`, because the descriptor is the caller's. zlib
  1.4 sets close-on-exec on it.

## Other differences

[C.md](C.md) lists the differences that aren't about results: zlib-curtail's own allocation pattern and
internal state, `panic = "abort"`, the macOS export list, the library's size, and what isn't
included.
