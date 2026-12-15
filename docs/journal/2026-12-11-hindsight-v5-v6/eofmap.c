/* eofmap <file>...: for each file, its extents from FS_IOC_FIEMAP (no sync
 * flag, so delayed allocations are reported as they stand), split at the
 * file's size:
 *   RESULT crit=eofmap file=<path> size=<st_size> blocks_bytes=<st_blocks*512>
 *     in_eof=<bytes of extents below size> beyond_eof=<bytes at or past the
 *     size rounded up to the block> delalloc=<bytes flagged DELALLOC>
 *     unwritten=<bytes flagged UNWRITTEN> extents=<n>
 * A missing file prints nothing. On xfs, speculative preallocation past EOF
 * shows as beyond_eof; blocks_bytes - (in_eof + beyond_eof) is a check, and
 * should be 0 apart from metadata blocks. Linux only.
 */
#include <fcntl.h>
#include <linux/fiemap.h>
#include <linux/fs.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <unistd.h>

#define NEXT 256

static int one(const char *path) {
    int fd = open(path, O_RDONLY);
    if (fd < 0)
        return 0;
    struct stat st;
    if (fstat(fd, &st) != 0) {
        close(fd);
        return 0;
    }
    uint64_t blk = (uint64_t)st.st_blksize ? (uint64_t)st.st_blksize : 4096;
    uint64_t eof = ((uint64_t)st.st_size + blk - 1) / blk * blk;
    uint64_t in_eof = 0, beyond = 0, delalloc = 0, unwritten = 0, n = 0;
    size_t sz = sizeof(struct fiemap) + NEXT * sizeof(struct fiemap_extent);
    struct fiemap *fm = malloc(sz);
    uint64_t start = 0;
    int last = 0, rc = 0;
    while (!last) {
        memset(fm, 0, sz);
        fm->fm_start = start;
        fm->fm_length = FIEMAP_MAX_OFFSET - start;
        fm->fm_extent_count = NEXT;
        if (ioctl(fd, FS_IOC_FIEMAP, fm) != 0) {
            rc = 1;
            break;
        }
        if (fm->fm_mapped_extents == 0)
            break;
        for (unsigned i = 0; i < fm->fm_mapped_extents; i++) {
            struct fiemap_extent *e = &fm->fm_extents[i];
            uint64_t lo = e->fe_logical, hi = e->fe_logical + e->fe_length;
            n++;
            if (lo < eof)
                in_eof += (hi < eof ? hi : eof) - lo;
            if (hi > eof)
                beyond += hi - (lo > eof ? lo : eof);
            if (e->fe_flags & FIEMAP_EXTENT_DELALLOC)
                delalloc += e->fe_length;
            if (e->fe_flags & FIEMAP_EXTENT_UNWRITTEN)
                unwritten += e->fe_length;
            if (e->fe_flags & FIEMAP_EXTENT_LAST)
                last = 1;
            start = hi;
        }
    }
    free(fm);
    close(fd);
    printf("RESULT crit=eofmap file=%s size=%llu blocks_bytes=%llu in_eof=%llu beyond_eof=%llu "
           "delalloc=%llu unwritten=%llu extents=%llu ok=%s\n",
           path, (unsigned long long)st.st_size, (unsigned long long)st.st_blocks * 512,
           (unsigned long long)in_eof, (unsigned long long)beyond, (unsigned long long)delalloc,
           (unsigned long long)unwritten, (unsigned long long)n, rc ? "false" : "true");
    return rc;
}

int main(int argc, char **argv) {
    int rc = 0;
    for (int i = 1; i < argc; i++)
        rc |= one(argv[i]);
    return rc;
}
