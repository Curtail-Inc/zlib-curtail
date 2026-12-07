/* zlib-curtail C check: uses zlib's C interface the way a C program does (checksums, deflate at every level
   and strategy in zlib, raw and gzip formats, inflate, the one-shot functions, gz files and error
   messages) and prints one line per result. Every line depends only on zlib 1.3.1's documented behavior
   and deflate's exact output, so a program built against zlib-curtail must print what it prints against
   zlib 1.3.1 on the same platform. tests/c/expected/ holds zlib 1.3.1's output; tests/c/run.sh compares.

   Usage: check [SCRATCH_FILE]   (a gzip file is written there; default zlib-curtail-check.gz) */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <zlib.h>

#define TEXT 65536
#define NOISE 16384
#define RUNS 8192
#define N (TEXT + NOISE + RUNS)

static unsigned char in[N], out[N + N / 2 + 1024], back[N];
static int failed;

static void fail(const char *what) { printf("FAILED %s\n", what); failed = 1; }

/* Text-like data from a small vocabulary, then pseudo-random bytes, then runs: matches of every
   length and distance, literals that don't compress, and long runs. */
static void make_input(void) {
    static const char *words[] = {"zlib", "deflate", "inflate", "window", "match", "literal", "the", "a",
                                  "block", "Huffman", "stream", "of", "and", "length", "distance", "\n"};
    unsigned long x = 12345;
    size_t n = 0;
    while (n < TEXT) {
        x = x * 1103515245UL + 12345UL;
        const char *w = words[(x >> 16) % 16];
        for (size_t i = 0; w[i] && n < TEXT; i++) in[n++] = (unsigned char)w[i];
        if (n < TEXT) in[n++] = ' ';
    }
    while (n < TEXT + NOISE) { x = x * 1103515245UL + 12345UL; in[n++] = (unsigned char)(x >> 16); }
    while (n < N) { in[n] = (unsigned char)("abc"[(n / 300) % 3]); n++; }
}

/* deflate in[0..len) with small output steps, so the stream is suspended and resumed. */
static uLong deflate_all(int level, int bits, int mem, int strategy, size_t len) {
    z_stream s;
    memset(&s, 0, sizeof s);
    if (deflateInit2(&s, level, Z_DEFLATED, bits, mem, strategy) != Z_OK) { fail("deflateInit2"); return 0; }
    s.next_in = in;
    s.avail_in = (uInt)len;
    s.next_out = out;
    int ret;
    do {
        s.avail_out = 997;
        ret = deflate(&s, Z_FINISH);
    } while (ret == Z_OK);
    if (ret != Z_STREAM_END) fail("deflate");
    uLong n = s.total_out;
    if (deflateEnd(&s) != Z_OK) fail("deflateEnd");
    return n;
}

static int inflate_all(int bits, uLong clen, size_t len) {
    z_stream s;
    memset(&s, 0, sizeof s);
    if (inflateInit2(&s, bits) != Z_OK) return 0;
    s.next_in = out;
    s.avail_in = (uInt)clen;
    s.next_out = back;
    int ret;
    do {
        s.avail_out = 1009;
        ret = inflate(&s, Z_NO_FLUSH);
    } while (ret == Z_OK);
    int ok = ret == Z_STREAM_END && s.total_out == len && memcmp(back, in, len) == 0;
    inflateEnd(&s);
    return ok;
}

static void checksums(void) {
    uLong a = adler32(0, Z_NULL, 0), c = crc32(0, Z_NULL, 0);
    uLong a1 = adler32(a, in, TEXT), a2 = adler32(a, in + TEXT, N - TEXT);
    uLong c1 = crc32(c, in, TEXT), c2 = crc32(c, in + TEXT, N - TEXT);
    printf("adler32 %08lx crc32 %08lx\n", adler32(a, in, N), crc32(c, in, N));
    printf("adler32_combine %08lx crc32_combine %08lx crc32_combine_op %08lx\n", adler32_combine(a1, a2, N - TEXT),
           crc32_combine(c1, c2, N - TEXT), crc32_combine_op(c1, c2, crc32_combine_gen(N - TEXT)));
}

static void deflates(void) {
    static const int bits[] = {15, -15, 31, 9};
    for (int level = -1; level <= 9; level++)
        for (int strategy = 0; strategy <= Z_FIXED; strategy++)
            for (int b = 0; b < 4; b++) {
                uLong n = deflate_all(level, bits[b], 8, strategy, N);
                printf("deflate level %d strategy %d bits %d: %lu bytes crc %08lx %s\n", level, strategy, bits[b], n,
                       crc32(0, out, (uInt)n), inflate_all(bits[b] == 9 ? 15 : bits[b], n, N) ? "ok" : "BAD");
            }
    for (int mem = 1; mem <= 9; mem++) {
        uLong n = deflate_all(6, 15, mem, Z_DEFAULT_STRATEGY, N);
        printf("deflate memLevel %d: %lu bytes crc %08lx\n", mem, n, crc32(0, out, (uInt)n));
    }
}

/* Flushes, a dictionary, deflateParams mid-stream, a gzip header and deflatePrime. */
static void stream_features(void) {
    z_stream s;
    static const unsigned char dict[] = "deflate inflate window match literal Huffman stream";
    memset(&s, 0, sizeof s);
    deflateInit2(&s, 6, Z_DEFLATED, 15, 8, Z_DEFAULT_STRATEGY);
    deflateSetDictionary(&s, dict, sizeof dict - 1);
    uLong dictid = s.adler;
    s.next_out = out;
    s.avail_out = sizeof out;
    static const int flushes[] = {Z_NO_FLUSH, Z_SYNC_FLUSH, Z_FULL_FLUSH, Z_PARTIAL_FLUSH, Z_BLOCK};
    for (int i = 0; i < 5; i++) {
        s.next_in = in + i * 4096;
        s.avail_in = 4096;
        if (i == 3) deflateParams(&s, 1, Z_FILTERED);
        deflate(&s, flushes[i]);
    }
    s.next_in = in + 5 * 4096;
    s.avail_in = 4096;
    int ret = deflate(&s, Z_FINISH);
    uLong n = s.total_out;
    deflateEnd(&s);
    printf("flushes+dictionary+params: ret %d %lu bytes crc %08lx dictid %08lx\n", ret, n, crc32(0, out, (uInt)n),
           dictid);

    memset(&s, 0, sizeof s);
    inflateInit(&s);
    s.next_in = out;
    s.avail_in = (uInt)n;
    s.next_out = back;
    s.avail_out = sizeof back;
    ret = inflate(&s, Z_NO_FLUSH);
    int need = ret == Z_NEED_DICT && s.adler == dictid;
    inflateSetDictionary(&s, dict, sizeof dict - 1);
    ret = inflate(&s, Z_FINISH);
    printf("inflate with dictionary: need %d ret %d %s\n", need, ret,
           s.total_out == 6 * 4096 && !memcmp(back, in, 6 * 4096) ? "ok" : "BAD");
    inflateEnd(&s);

    gz_header h;
    memset(&h, 0, sizeof h);
    h.text = 1;
    h.time = 1700000000;
    h.os = 3;
    h.name = (Bytef *)"check.txt";
    h.comment = (Bytef *)"zlib-curtail";
    h.hcrc = 1;
    memset(&s, 0, sizeof s);
    deflateInit2(&s, 9, Z_DEFLATED, 31, 9, Z_DEFAULT_STRATEGY);
    deflateSetHeader(&s, &h);
    deflatePrime(&s, 0, 0);
    s.next_in = in;
    s.avail_in = TEXT;
    s.next_out = out;
    s.avail_out = sizeof out;
    uLong bound = deflateBound(&s, TEXT);
    ret = deflate(&s, Z_FINISH);
    n = s.total_out;
    deflateEnd(&s);
    printf("gzip header: ret %d %lu bytes crc %08lx bound %lu\n", ret, n, crc32(0, out, (uInt)n), bound);

    unsigned char name[32], comment[32];
    gz_header g;
    memset(&g, 0, sizeof g);
    g.name = name;
    g.name_max = sizeof name;
    g.comment = comment;
    g.comm_max = sizeof comment;
    memset(&s, 0, sizeof s);
    inflateInit2(&s, 47);
    inflateGetHeader(&s, &g);
    s.next_in = out;
    s.avail_in = (uInt)n;
    s.next_out = back;
    s.avail_out = sizeof back;
    ret = inflate(&s, Z_FINISH);
    printf("gzip header read: ret %d text %d time %lu os %d name %s comment %s hcrc %d done %d\n", ret, g.text,
           (unsigned long)g.time, g.os, name, comment, g.hcrc, g.done);
    inflateEnd(&s);
}

static void oneshot(void) {
    uLongf n = sizeof out, m = sizeof back;
    int r1 = compress2(out, &n, in, N, 9);
    int r2 = uncompress(back, &m, out, n);
    printf("compress2 %d %lu bytes crc %08lx uncompress %d %s bound %lu\n", r1, (unsigned long)n,
           crc32(0, out, (uInt)n), r2, m == N && !memcmp(back, in, N) ? "ok" : "BAD", compressBound(N));
    uLong srclen = n - 10;
    m = sizeof back;
    printf("uncompress2 truncated: %d consumed %lu\n", uncompress2(back, &m, out, &srclen), srclen);
}

static void errors(void) {
    static unsigned char bad[] = {0x78, 0x9c, 0xff, 0xff, 0xff, 0xff};
    z_stream s;
    memset(&s, 0, sizeof s);
    inflateInit(&s);
    s.next_in = bad;
    s.avail_in = sizeof bad;
    s.next_out = back;
    s.avail_out = sizeof back;
    int ret = inflate(&s, Z_NO_FLUSH);
    printf("inflate bad data: %d %s\n", ret, s.msg ? s.msg : "(no msg)");
    inflateEnd(&s);
    printf("deflateInit2 bad level: %d\n", deflateInit2(&s, 10, Z_DEFLATED, 15, 8, 0));
    printf("zError: %s / %s / %s\n", zError(Z_DATA_ERROR), zError(Z_BUF_ERROR), zError(Z_VERSION_ERROR));
}

/* gzerror's message without the file name it starts with, which differs from run to run. */
static const char *gz_message(gzFile f, int *err) {
    const char *msg = gzerror(f, err);
    const char *after = strstr(msg, ": ");
    return after ? after + 2 : msg;
}

static void gzfiles(const char *path) {
    gzFile f = gzopen(path, "wb9");
    if (!f) { fail("gzopen w"); return; }
    gzprintf(f, "zlib-curtail %s %d\n", "check", 42);
    gzputs(f, "second line\n");
    gzputc(f, 'x');
    gzwrite(f, in, N);
    gzsetparams(f, 1, Z_HUFFMAN_ONLY);
    gzwrite(f, in, TEXT);
    long tell = (long)gztell(f);
    printf("gzwrite: tell %ld close %d\n", tell, gzclose(f));

    FILE *raw = fopen(path, "rb");
    size_t n = raw ? fread(out, 1, sizeof out, raw) : 0;
    if (raw) fclose(raw);
    printf("gz file: %lu bytes crc %08lx\n", (unsigned long)n, crc32(0, out, (uInt)n));

    f = gzopen(path, "rb");
    if (!f) { fail("gzopen r"); return; }
    char line[64];
    gzgets(f, line, sizeof line);
    printf("gzgets: %s", line);
    gzgets(f, line, sizeof line);
    printf("gzgets: %s", line);
    int c = gzgetc(f);
    gzungetc(c, f);
    int r = gzread(f, back, 1);
    int k = gzread(f, back, N);
    printf("gzgetc %c gzread %d %d %s\n", c, r, k, k == N && !memcmp(back, in, N) ? "ok" : "BAD");
    long seek = (long)gzseek(f, 100, SEEK_CUR);
    tell = (long)gztell(f);
    printf("gzseek %ld gztell %ld gzeof %d\n", seek, tell, gzeof(f));
    gzrewind(f);
    k = gzread(f, back, 10);
    int direct = gzdirect(f);
    printf("gzrewind read %d: %.10s direct %d close %d\n", k, (char *)back, direct, gzclose(f));

    f = gzopen(path, "rb");
    gzbuffer(f, 64);
    long total = 0;
    while ((k = gzread(f, back, 4093)) > 0) total += k;
    int err = 0;
    printf("gzbuffer 64 total %ld error %s", total, gzerror(f, &err));
    printf(" (%d) close %d\n", err, gzclose(f));

    /* A length that doesn't fit in an int is refused before the buffer is used, even a NULL one. */
    f = gzopen(path, "wb");
    k = gzwrite(f, NULL, 1u << 31);
    printf("gzwrite NULL 2^31: %d error %s", k, gz_message(f, &err));
    printf(" (%d) close %d\n", err, gzclose(f));
    f = gzopen(path, "rb");
    k = gzread(f, NULL, 1u << 31);
    printf("gzread NULL 2^31: %d error %s", k, gz_message(f, &err));
    printf(" (%d) close %d\n", err, gzclose(f));
    remove(path);
}

int main(int argc, char **argv) {
    make_input();
    printf("zlibVersion %s ZLIB_VERSION %s\n", zlibVersion(), ZLIB_VERSION);
    checksums();
    deflates();
    stream_features();
    oneshot();
    errors();
    gzfiles(argc > 1 ? argv[1] : "zlib-curtail-check.gz");
    return failed;
}
