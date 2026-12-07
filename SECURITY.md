# Security

zlib-curtail decompresses untrusted data in many programs, so we take its security seriously.

## Reporting a vulnerability

Please report a vulnerability privately, through GitHub's private vulnerability reporting: on the
repository's **Security** tab, choose **Report a vulnerability**. Only you and the maintainers can see
the report. Do not report it in a public issue, pull request or discussion.

Include what you can of:

- the version or commit you tested, and your platform;
- whether it affects the C library (`libz.so.1` / `libz.1.dylib`), the Rust crates, or both;
- the input and the sequence of calls that trigger it, and what happens (a crash, an abort, wrong
  output, excessive memory or time);
- whether zlib 1.3.1 behaves the same way on that input, if you know.

While Curtail maintains zlib-curtail (see [Maintenance](README.md#maintenance)), we will acknowledge the
report, keep you informed while we work on a fix, and credit you in the release notes unless you'd
rather not be named.

## What counts

The engine is safe Rust, so a memory-safety bug can only come from the C interface (`src/`). Any
memory-safety bug in it is a vulnerability. So is a way for input data to crash the library
(including a Rust panic, which aborts the process), or to make it use memory or time far beyond
what zlib 1.3.1 uses on the same data. Output that differs from zlib's is a bug to report as an
ordinary issue.

Undefined behavior that zlib.h itself leaves undefined, such as passing an invalid pointer or a
buffer shorter than its stated length, is not a vulnerability in zlib-curtail.

## Supported versions

Fixes are made to the latest release. Once Curtail stops maintaining zlib-curtail, the repository will be
archived and no further fixes will be made here; look for a maintained fork instead.
