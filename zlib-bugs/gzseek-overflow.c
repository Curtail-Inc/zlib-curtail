/* gzseek after gzungetc at the start of a file overflows a signed z_off64_t.
 *
 * gzungetc() at the start makes the position -1, so gztell() returns -1. gzseek64() with SEEK_CUR
 * then checks `offset > GZ_OFF_MAX - pos` with pos = -1, and GZ_OFF_MAX + 1 overflows: undefined
 * behaviour (the check was added in zlib 1.4; 1.3.1 doesn't have it). Build with -fsanitize=undefined
 * to see it reported. zlib-curtail checks the arithmetic and returns 0, the position -1 + 1.
 *
 * Usage: gzseek-overflow FILE   (FILE is created) */
#include <stdio.h>
#include <zlib.h>

int main(int argc, char **argv) {
    if (argc != 2) {
        fprintf(stderr, "usage: %s FILE\n", argv[0]);
        return 2;
    }
    gzFile f = gzopen(argv[1], "wb");
    if (f == NULL || gzputs(f, "hello\n") < 0 || gzclose(f) != Z_OK) {
        fprintf(stderr, "could not write %s\n", argv[1]);
        return 2;
    }
    f = gzopen(argv[1], "rb");
    if (f == NULL) {
        perror("gzopen");
        return 2;
    }
    int c = gzungetc('x', f);
    printf("zlib %s: gzungetc -> %d, gztell -> %lld\n", zlibVersion(), c, (long long)gztell(f));
    fflush(stdout);
    long long s = gzseek(f, 1, SEEK_CUR);
    printf("gzseek(file, 1, SEEK_CUR) -> %lld\n", s);
    gzclose(f);
    return 0;
}
