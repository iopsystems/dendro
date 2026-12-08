/*
 * faultshim.c: an LD_PRELOAD library that SIGKILLs the process, or fails a
 * call with EIO, at the Nth write, sync, truncate or name call on an
 * archive's files.
 *
 * It works at the libc boundary, so it applies to any container that writes
 * through libc: SQLite's unix VFS (v5) and std::fs (v6) alike. A call made
 * through a raw syscall(2) is not seen.
 *
 * Linux only (it names files through /proc/self/fd).
 *
 * Environment:
 *   FAULT_PREFIX  path of the archive; a call counts when its descriptor
 *                 names a file whose path starts with this (the archive,
 *                 every sidecar and every temporary name such as
 *                 <path>.dendro-rebase), or equals it when FAULT_FILES=main.
 *   FAULT_FILES   "any" (default) or "main" (the archive file only; in WAL
 *                 mode only a checkpoint writes the main file).
 *   FAULT_OPS     comma list of classes to count: write, sync, trunc, name
 *                 (default all four).
 *                   write: write, pwrite, writev, pwritev
 *                   sync:  fsync, fdatasync of an archive file
 *                   trunc: ftruncate, fallocate (the log line names the
 *                          fallocate mode: PUNCH_HOLE|KEEP_SIZE is a punch,
 *                          0 or KEEP_SIZE alone a preallocation)
 *                   name:  rename, renameat, renameat2, link, linkat,
 *                          unlink, unlinkat where either path starts with
 *                          FAULT_PREFIX, and fsync or fdatasync of the
 *                          directory that holds the archive. With
 *                          FAULT_FILES=main, only calls naming the archive
 *                          itself count, and no directory fsync
 *   FAULT_AT      the 1-based count at which to act; 0 or unset never acts.
 *   FAULT_MODE    kill (default): SIGKILL before the call runs.
 *                 short: at a write, run it with half its length (half the
 *                   bytes of the whole vector for writev and pwritev), then
 *                   SIGKILL, so the file ends in a torn write; at any other
 *                   class, the same as kill.
 *                 eio: fail call N with EIO, without running it.
 *                 eio-from: fail call N and every counted call after it.
 *                 eio-kill: fail call N with EIO, SIGKILL at call N+1.
 *   FAULT_LOG     file to append one line per counted call to (optional).
 *                 The line is "<count> <op> <file suffix> off=<o> len=<n>",
 *                 then the call's detail (fallocate mode, rename target),
 *                 then KILL, SHORT=<bytes written> or EIO when it acted.
 *                 A write's detail is head=<hex of its first bytes, up to
 *                 24> (the first vector entry's, for writev and pwritev),
 *                 so a reader can tell a v6 record's kind (byte 4) and its
 *                 index_offset (bytes 16 to 23) from the log.
 *   FAULT_ARMED   "1" counts from process start; otherwise counting starts
 *                 when the program calls faultshim_arm(1).
 *
 * Build: cc -O2 -shared -fPIC -o faultshim.so faultshim.c -ldl
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/falloc.h>
#include <signal.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/uio.h>
#include <unistd.h>
#include <pthread.h>

enum { M_KILL, M_EIO, M_EIO_FROM, M_EIO_KILL, M_SHORT };
enum { C_WRITE = 1, C_SYNC = 2, C_TRUNC = 4, C_NAME = 8 };
/* What decide() tells the wrapper to do. */
enum { RUN = 0, FAIL_EIO = 1, RUN_SHORT = 3 };

static pthread_mutex_t mu = PTHREAD_MUTEX_INITIALIZER;
static int armed = -1; /* -1: not initialised */
static long count = 0;
static __thread long thread_count = 0; /* calls counted on this thread */
static long fault_at = 0;
static int mode = M_KILL;
static int main_only = 0;
static int ops_mask = C_WRITE | C_SYNC | C_TRUNC | C_NAME;
static char prefix[4096];
static size_t prefix_len = 0;
static char dir[4096]; /* the directory holding the archive */
static int log_fd = -1;

static void init(void) {
    if (armed != -1) return;
    const char *p = getenv("FAULT_PREFIX");
    if (p) {
        strncpy(prefix, p, sizeof prefix - 1);
        prefix_len = strlen(prefix);
        strncpy(dir, prefix, sizeof dir - 1);
        char *slash = strrchr(dir, '/');
        if (slash == dir) dir[1] = 0;
        else if (slash) *slash = 0;
        else dir[0] = 0;
    }
    const char *f = getenv("FAULT_FILES");
    main_only = f && strcmp(f, "main") == 0;
    const char *o = getenv("FAULT_OPS");
    if (o) {
        ops_mask = 0;
        if (strstr(o, "write")) ops_mask |= C_WRITE;
        if (strstr(o, "sync")) ops_mask |= C_SYNC;
        if (strstr(o, "trunc")) ops_mask |= C_TRUNC;
        if (strstr(o, "name")) ops_mask |= C_NAME;
    }
    const char *a = getenv("FAULT_AT");
    fault_at = a ? atol(a) : 0;
    const char *m = getenv("FAULT_MODE");
    if (m && strcmp(m, "eio") == 0) mode = M_EIO;
    else if (m && strcmp(m, "eio-from") == 0) mode = M_EIO_FROM;
    else if (m && strcmp(m, "eio-kill") == 0) mode = M_EIO_KILL;
    else if (m && strcmp(m, "short") == 0) mode = M_SHORT;
    const char *l = getenv("FAULT_LOG");
    if (l) {
        int (*real_open)(const char *, int, ...) = dlsym(RTLD_NEXT, "open");
        log_fd = real_open(l, O_WRONLY | O_CREAT | O_APPEND | O_CLOEXEC, 0644);
    }
    const char *ar = getenv("FAULT_ARMED");
    armed = ar && strcmp(ar, "1") == 0;
}

static void ensure_init(void) {
    pthread_mutex_lock(&mu);
    init();
    pthread_mutex_unlock(&mu);
}

/* Called by the program under test, found with dlsym(RTLD_DEFAULT). */
void faultshim_arm(int on) {
    pthread_mutex_lock(&mu);
    init();
    armed = on;
    pthread_mutex_unlock(&mu);
}

long faultshim_count(void) { return count; }

/* Calls counted on the calling thread since it started. */
long faultshim_thread_count(void) { return thread_count; }

static ssize_t (*real_write_fn)(int, const void *, size_t);

static void log_line(const char *s) {
    if (log_fd < 0) return;
    if (!real_write_fn) real_write_fn = dlsym(RTLD_NEXT, "write");
    real_write_fn(log_fd, s, strlen(s));
}

/* 1 when `path` is one of the archive's files (or, with FAULT_FILES=main,
 * the archive itself). */
static int is_archive_path(const char *path) {
    if (prefix_len == 0 || strncmp(path, prefix, prefix_len) != 0) return 0;
    if (main_only && path[prefix_len] != 0) return 0;
    return 1;
}

static const char *suffix_of(const char *path) {
    const char *s = path + prefix_len;
    return *s ? s : "(main)";
}

static int fd_path(int fd, char *out, size_t cap) {
    char link[64];
    snprintf(link, sizeof link, "/proc/self/fd/%d", fd);
    ssize_t n = readlink(link, out, cap - 1);
    if (n <= 0) return 0;
    out[n] = 0;
    return 1;
}

/* The absolute form of a path given to an *at call. */
static void at_path(int dirfd, const char *p, char *out, size_t cap) {
    if (p[0] == '/') {
        snprintf(out, cap, "%s", p);
        return;
    }
    char base[4096];
    if (dirfd == AT_FDCWD) {
        if (!getcwd(base, sizeof base)) base[0] = 0;
    } else if (!fd_path(dirfd, base, sizeof base)) {
        base[0] = 0;
    }
    snprintf(out, cap, "%s/%s", base, p);
}

/*
 * Count one call, already matched to the archive, and decide what to do.
 * Kills the process itself when due (before the call runs). Returns RUN,
 * FAIL_EIO, or RUN_SHORT. On RUN_SHORT the mutex stays locked: the wrapper
 * runs half the write and calls kill_after_short, so no other thread's
 * call is counted or logged between the half write and the kill. A call
 * another thread counted before this one can still run in that window.
 */
static int count_call(int cls, const char *op, const char *what, long long off, long long len,
                      const char *detail) {
    pthread_mutex_lock(&mu);
    init();
    if (!armed || !(ops_mask & cls)) {
        pthread_mutex_unlock(&mu);
        return RUN;
    }
    long c = ++count;
    thread_count++;
    int act = RUN; /* 2: kill now */
    if (fault_at > 0) {
        if ((mode == M_KILL || mode == M_SHORT) && c == fault_at)
            act = (mode == M_SHORT && cls == C_WRITE) ? RUN_SHORT : 2;
        if (mode == M_EIO && c == fault_at) act = FAIL_EIO;
        if (mode == M_EIO_FROM && c >= fault_at) act = FAIL_EIO;
        if (mode == M_EIO_KILL && c == fault_at) act = FAIL_EIO;
        if (mode == M_EIO_KILL && c == fault_at + 1) act = 2;
    }
    char line[8400];
    if (act == RUN_SHORT) {
        /* The SHORT tag, with the bytes written, is logged by the wrapper
         * after the half write has run. */
        snprintf(line, sizeof line, "%ld %s %s off=%lld len=%lld%s%s", c, op, what, off, len,
                 detail ? " " : "", detail ? detail : "");
    } else {
        snprintf(line, sizeof line, "%ld %s %s off=%lld len=%lld%s%s%s\n", c, op, what, off, len,
                 detail ? " " : "", detail ? detail : "",
                 act == 2 ? " KILL" : act == FAIL_EIO ? " EIO" : "");
    }
    log_line(line);
    if (act == RUN_SHORT) return act; /* mutex held until the kill */
    pthread_mutex_unlock(&mu);
    if (act == 2) {
        kill(getpid(), SIGKILL);
        for (;;) pause();
    }
    return act;
}

static void kill_after_short(long long written) {
    char tail[64];
    snprintf(tail, sizeof tail, " SHORT=%lld\n", written);
    log_line(tail);
    kill(getpid(), SIGKILL);
    for (;;) pause();
}

/* A call on a descriptor: write, sync or truncate class. fsync of the
 * archive's directory is the name class. */
static int decide(int fd, int cls, const char *op, long long off, long long len,
                  const char *detail) {
    ensure_init();
    if (prefix_len == 0) return RUN;
    char path[4096];
    if (!fd_path(fd, path, sizeof path)) return RUN;
    if (cls == C_SYNC && !main_only && dir[0] && strcmp(path, dir) == 0) {
        return count_call(C_NAME, op, "(dir)", off, len, detail);
    }
    if (!is_archive_path(path)) return RUN;
    return count_call(cls, op, suffix_of(path), off, len, detail);
}

/* A name call: counts when either path is one of the archive's (with
 * FAULT_FILES=main, the archive itself). */
static int decide_name(const char *op, const char *a, const char *b) {
    ensure_init();
    if (prefix_len == 0) return RUN;
    int ma = a && is_archive_path(a);
    int mb = b && is_archive_path(b);
    if (!ma && !mb) return RUN;
    char detail[4200];
    detail[0] = 0;
    if (b) snprintf(detail, sizeof detail, "to=%s", mb ? suffix_of(b) : b);
    return count_call(C_NAME, op, ma ? suffix_of(a) : a, -1, -1, b ? detail : NULL);
}

static const char *falloc_mode(int m, char *buf, size_t cap) {
    snprintf(buf, cap, "mode=0x%x%s%s%s%s", m,
             (m & FALLOC_FL_PUNCH_HOLE) ? "(PUNCH_HOLE" : (m ? "(" : "(PREALLOCATE"),
             (m & FALLOC_FL_KEEP_SIZE) ? ((m & FALLOC_FL_PUNCH_HOLE) ? "|KEEP_SIZE" : "KEEP_SIZE") : "",
             (m & ~(FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE)) ? "|OTHER" : "", ")");
    return buf;
}

#define REAL(name) static __typeof__(name) *real_##name; if (!real_##name) real_##name = dlsym(RTLD_NEXT, #name)

/* The first half of a vector's bytes, as a new vector in `out` of `cap`
 * entries. IOV_CAP is Linux's IOV_MAX, the most entries writev accepts. */
#define IOV_CAP 1024
static int halve_iov(const struct iovec *iov, int cnt, struct iovec *out, int cap) {
    long long total = 0;
    for (int i = 0; i < cnt; i++) total += (long long)iov[i].iov_len;
    long long want = total / 2;
    int k = 0;
    for (int i = 0; i < cnt && want > 0 && k < cap; i++) {
        size_t take = iov[i].iov_len < (size_t)want ? iov[i].iov_len : (size_t)want;
        out[k].iov_base = iov[i].iov_base;
        out[k].iov_len = take;
        want -= (long long)take;
        k++;
    }
    return k;
}

/* "head=<hex>" of the first bytes of a write, up to 24. */
static const char *head_of(const void *buf, size_t n, char *out, size_t cap) {
    const unsigned char *b = buf;
    size_t k = n < 24 ? n : 24;
    size_t at = (size_t)snprintf(out, cap, "head=");
    for (size_t i = 0; i < k && at + 3 < cap; i++) at += (size_t)snprintf(out + at, cap - at, "%02x", b[i]);
    return out;
}

static long long iov_total(const struct iovec *iov, int cnt) {
    long long total = 0;
    for (int i = 0; i < cnt; i++) total += (long long)iov[i].iov_len;
    return total;
}

ssize_t write(int fd, const void *buf, size_t n) {
    REAL(write);
    char hd[64];
    int d = decide(fd, C_WRITE, "write", -1, (long long)n, head_of(buf, n, hd, sizeof hd));
    if (d == FAIL_EIO) { errno = EIO; return -1; }
    if (d == RUN_SHORT) kill_after_short(real_write(fd, buf, n / 2));
    return real_write(fd, buf, n);
}

ssize_t pwrite(int fd, const void *buf, size_t n, off_t off) {
    REAL(pwrite);
    char hd[64];
    int d = decide(fd, C_WRITE, "pwrite", (long long)off, (long long)n, head_of(buf, n, hd, sizeof hd));
    if (d == FAIL_EIO) { errno = EIO; return -1; }
    if (d == RUN_SHORT) kill_after_short(real_pwrite(fd, buf, n / 2, off));
    return real_pwrite(fd, buf, n, off);
}

ssize_t pwrite64(int fd, const void *buf, size_t n, off64_t off) {
    REAL(pwrite64);
    char hd[64];
    int d = decide(fd, C_WRITE, "pwrite", (long long)off, (long long)n, head_of(buf, n, hd, sizeof hd));
    if (d == FAIL_EIO) { errno = EIO; return -1; }
    if (d == RUN_SHORT) kill_after_short(real_pwrite64(fd, buf, n / 2, off));
    return real_pwrite64(fd, buf, n, off);
}

/* For writev and pwritev, len= in the log is the vector's total bytes. */
ssize_t writev(int fd, const struct iovec *iov, int cnt) {
    REAL(writev);
    char hd[64];
    int d = decide(fd, C_WRITE, "writev", -1, iov_total(iov, cnt),
                   head_of(cnt ? iov[0].iov_base : "", cnt ? iov[0].iov_len : 0, hd, sizeof hd));
    if (d == FAIL_EIO) { errno = EIO; return -1; }
    if (d == RUN_SHORT) {
        static struct iovec half[IOV_CAP]; /* used under the mutex */
        int k = halve_iov(iov, cnt, half, IOV_CAP);
        kill_after_short(k ? real_writev(fd, half, k) : 0);
    }
    return real_writev(fd, iov, cnt);
}

ssize_t pwritev(int fd, const struct iovec *iov, int cnt, off_t off) {
    REAL(pwritev);
    char hd[64];
    int d = decide(fd, C_WRITE, "pwritev", (long long)off, iov_total(iov, cnt),
                   head_of(cnt ? iov[0].iov_base : "", cnt ? iov[0].iov_len : 0, hd, sizeof hd));
    if (d == FAIL_EIO) { errno = EIO; return -1; }
    if (d == RUN_SHORT) {
        static struct iovec half[IOV_CAP]; /* used under the mutex */
        int k = halve_iov(iov, cnt, half, IOV_CAP);
        kill_after_short(k ? real_pwritev(fd, half, k, off) : 0);
    }
    return real_pwritev(fd, iov, cnt, off);
}

ssize_t pwritev64(int fd, const struct iovec *iov, int cnt, off64_t off) {
    REAL(pwritev64);
    char hd[64];
    int d = decide(fd, C_WRITE, "pwritev", (long long)off, iov_total(iov, cnt),
                   head_of(cnt ? iov[0].iov_base : "", cnt ? iov[0].iov_len : 0, hd, sizeof hd));
    if (d == FAIL_EIO) { errno = EIO; return -1; }
    if (d == RUN_SHORT) {
        static struct iovec half[IOV_CAP]; /* used under the mutex */
        int k = halve_iov(iov, cnt, half, IOV_CAP);
        kill_after_short(k ? real_pwritev64(fd, half, k, off) : 0);
    }
    return real_pwritev64(fd, iov, cnt, off);
}

int fsync(int fd) {
    REAL(fsync);
    if (decide(fd, C_SYNC, "fsync", -1, -1, NULL)) { errno = EIO; return -1; }
    return real_fsync(fd);
}

int fdatasync(int fd) {
    REAL(fdatasync);
    if (decide(fd, C_SYNC, "fdatasync", -1, -1, NULL)) { errno = EIO; return -1; }
    return real_fdatasync(fd);
}

int ftruncate(int fd, off_t len) {
    REAL(ftruncate);
    if (decide(fd, C_TRUNC, "ftruncate", -1, (long long)len, NULL)) { errno = EIO; return -1; }
    return real_ftruncate(fd, len);
}

int ftruncate64(int fd, off64_t len) {
    REAL(ftruncate64);
    if (decide(fd, C_TRUNC, "ftruncate", -1, (long long)len, NULL)) { errno = EIO; return -1; }
    return real_ftruncate64(fd, len);
}

int fallocate(int fd, int m, off_t off, off_t len) {
    REAL(fallocate);
    char md[64];
    if (decide(fd, C_TRUNC, "fallocate", (long long)off, (long long)len, falloc_mode(m, md, sizeof md))) {
        errno = EIO;
        return -1;
    }
    return real_fallocate(fd, m, off, len);
}

int fallocate64(int fd, int m, off64_t off, off64_t len) {
    REAL(fallocate64);
    char md[64];
    if (decide(fd, C_TRUNC, "fallocate", (long long)off, (long long)len, falloc_mode(m, md, sizeof md))) {
        errno = EIO;
        return -1;
    }
    return real_fallocate64(fd, m, off, len);
}

int rename(const char *from, const char *to) {
    REAL(rename);
    char a[4096], b[4096];
    at_path(AT_FDCWD, from, a, sizeof a);
    at_path(AT_FDCWD, to, b, sizeof b);
    if (decide_name("rename", a, b)) { errno = EIO; return -1; }
    return real_rename(from, to);
}

int renameat(int fd1, const char *from, int fd2, const char *to) {
    REAL(renameat);
    char a[4096], b[4096];
    at_path(fd1, from, a, sizeof a);
    at_path(fd2, to, b, sizeof b);
    if (decide_name("renameat", a, b)) { errno = EIO; return -1; }
    return real_renameat(fd1, from, fd2, to);
}

int renameat2(int fd1, const char *from, int fd2, const char *to, unsigned int flags) {
    REAL(renameat2);
    char a[4096], b[4096];
    at_path(fd1, from, a, sizeof a);
    at_path(fd2, to, b, sizeof b);
    if (decide_name("renameat2", a, b)) { errno = EIO; return -1; }
    return real_renameat2(fd1, from, fd2, to, flags);
}

int link(const char *from, const char *to) {
    REAL(link);
    char a[4096], b[4096];
    at_path(AT_FDCWD, from, a, sizeof a);
    at_path(AT_FDCWD, to, b, sizeof b);
    if (decide_name("link", a, b)) { errno = EIO; return -1; }
    return real_link(from, to);
}

int linkat(int fd1, const char *from, int fd2, const char *to, int flags) {
    REAL(linkat);
    char a[4096], b[4096];
    at_path(fd1, from, a, sizeof a);
    at_path(fd2, to, b, sizeof b);
    if (decide_name("linkat", a, b)) { errno = EIO; return -1; }
    return real_linkat(fd1, from, fd2, to, flags);
}

int unlink(const char *p) {
    REAL(unlink);
    char a[4096];
    at_path(AT_FDCWD, p, a, sizeof a);
    if (decide_name("unlink", a, NULL)) { errno = EIO; return -1; }
    return real_unlink(p);
}

int unlinkat(int fd, const char *p, int flags) {
    REAL(unlinkat);
    char a[4096];
    at_path(fd, p, a, sizeof a);
    if (decide_name("unlinkat", a, NULL)) { errno = EIO; return -1; }
    return real_unlinkat(fd, p, flags);
}
