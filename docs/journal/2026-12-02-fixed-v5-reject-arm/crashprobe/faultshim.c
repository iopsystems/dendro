/*
 * faultshim.c: an LD_PRELOAD library that SIGKILLs the process, or fails a
 * call with EIO, at the Nth write, sync or truncate on an archive's files.
 *
 * It works at the libc boundary, so it applies to any container that writes
 * through libc: SQLite's unix VFS (v5) and std::fs (a v6 prototype) alike.
 *
 * Linux only (it names files through /proc/self/fd).
 *
 * Environment:
 *   FAULT_PREFIX  path of the archive; a call counts when its descriptor
 *                 names a file whose path starts with this (the archive and
 *                 every sidecar), or equals it when FAULT_FILES=main.
 *   FAULT_FILES   "any" (default) or "main" (the archive file only; in WAL
 *                 mode only a checkpoint writes the main file).
 *   FAULT_OPS     comma list of classes to count: write, sync, trunc
 *                 (default all three).
 *   FAULT_AT      the 1-based count at which to act; 0 or unset never acts.
 *   FAULT_MODE    kill (default): SIGKILL before the call runs.
 *                 eio: fail call N with EIO, without running it.
 *                 eio-from: fail call N and every counted call after it.
 *                 eio-kill: fail call N with EIO, SIGKILL at call N+1.
 *   FAULT_LOG     file to append one line per counted call to (optional).
 *   FAULT_ARMED   "1" counts from process start; otherwise counting starts
 *                 when the program calls faultshim_arm(1).
 *
 * Build: cc -O2 -shared -fPIC -o faultshim.so faultshim.c -ldl
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/types.h>
#include <sys/uio.h>
#include <unistd.h>
#include <pthread.h>

static pthread_mutex_t mu = PTHREAD_MUTEX_INITIALIZER;
static int armed = -1; /* -1: not initialised */
static long count = 0;
static long fault_at = 0;
static int mode = 0; /* 0 kill, 1 eio, 2 eio-from, 3 eio-kill */
static int main_only = 0;
static int ops_mask = 7; /* 1 write, 2 sync, 4 trunc */
static char prefix[4096];
static size_t prefix_len = 0;
static int log_fd = -1;

static void init(void) {
    if (armed != -1) return;
    const char *p = getenv("FAULT_PREFIX");
    if (p) {
        strncpy(prefix, p, sizeof prefix - 1);
        prefix_len = strlen(prefix);
    }
    const char *f = getenv("FAULT_FILES");
    main_only = f && strcmp(f, "main") == 0;
    const char *o = getenv("FAULT_OPS");
    if (o) {
        ops_mask = 0;
        if (strstr(o, "write")) ops_mask |= 1;
        if (strstr(o, "sync")) ops_mask |= 2;
        if (strstr(o, "trunc")) ops_mask |= 4;
    }
    const char *a = getenv("FAULT_AT");
    fault_at = a ? atol(a) : 0;
    const char *m = getenv("FAULT_MODE");
    if (m && strcmp(m, "eio") == 0) mode = 1;
    else if (m && strcmp(m, "eio-from") == 0) mode = 2;
    else if (m && strcmp(m, "eio-kill") == 0) mode = 3;
    const char *l = getenv("FAULT_LOG");
    if (l) {
        int (*real_open)(const char *, int, ...) = dlsym(RTLD_NEXT, "open");
        log_fd = real_open(l, O_WRONLY | O_CREAT | O_APPEND | O_CLOEXEC, 0644);
    }
    const char *ar = getenv("FAULT_ARMED");
    armed = ar && strcmp(ar, "1") == 0;
}

/* Called by the program under test, found with dlsym(RTLD_DEFAULT). */
void faultshim_arm(int on) {
    pthread_mutex_lock(&mu);
    init();
    armed = on;
    pthread_mutex_unlock(&mu);
}

long faultshim_count(void) { return count; }

static ssize_t (*real_write_fn)(int, const void *, size_t);

static void log_line(const char *s) {
    if (log_fd < 0) return;
    if (!real_write_fn) real_write_fn = dlsym(RTLD_NEXT, "write");
    real_write_fn(log_fd, s, strlen(s));
}

/* 0: run the call; 1: fail with EIO. Kills the process itself when due. */
static int decide(int fd, int cls, const char *op, long long off, long long len) {
    pthread_mutex_lock(&mu);
    init();
    pthread_mutex_unlock(&mu);
    if (prefix_len == 0) return 0;
    char link[64], path[4096];
    snprintf(link, sizeof link, "/proc/self/fd/%d", fd);
    ssize_t n = readlink(link, path, sizeof path - 1);
    if (n <= 0) return 0;
    path[n] = 0;
    if (strncmp(path, prefix, prefix_len) != 0) return 0;
    if (main_only && path[prefix_len] != 0) return 0;
    pthread_mutex_lock(&mu);
    init();
    if (!armed || !(ops_mask & cls)) {
        pthread_mutex_unlock(&mu);
        return 0;
    }
    long c = ++count;
    const char *suffix = path + prefix_len;
    if (!*suffix) suffix = "(main)";
    int act = 0;
    if (fault_at > 0) {
        if (mode == 0 && c == fault_at) act = 2;
        if (mode == 1 && c == fault_at) act = 1;
        if (mode == 2 && c >= fault_at) act = 1;
        if (mode == 3 && c == fault_at) act = 1;
        if (mode == 3 && c == fault_at + 1) act = 2;
    }
    char line[256];
    snprintf(line, sizeof line, "%ld %s %s off=%lld len=%lld%s\n", c, op, suffix, off, len,
             act == 2 ? " KILL" : act == 1 ? " EIO" : "");
    log_line(line);
    pthread_mutex_unlock(&mu);
    if (act == 2) {
        kill(getpid(), SIGKILL);
        for (;;) pause();
    }
    return act;
}

#define REAL(name) static __typeof__(name) *real_##name; if (!real_##name) real_##name = dlsym(RTLD_NEXT, #name)

ssize_t write(int fd, const void *buf, size_t n) {
    REAL(write);
    if (decide(fd, 1, "write", -1, (long long)n)) { errno = EIO; return -1; }
    return real_write(fd, buf, n);
}

ssize_t pwrite(int fd, const void *buf, size_t n, off_t off) {
    REAL(pwrite);
    if (decide(fd, 1, "pwrite", (long long)off, (long long)n)) { errno = EIO; return -1; }
    return real_pwrite(fd, buf, n, off);
}

ssize_t pwrite64(int fd, const void *buf, size_t n, off64_t off) {
    REAL(pwrite64);
    if (decide(fd, 1, "pwrite", (long long)off, (long long)n)) { errno = EIO; return -1; }
    return real_pwrite64(fd, buf, n, off);
}

ssize_t writev(int fd, const struct iovec *iov, int cnt) {
    REAL(writev);
    if (decide(fd, 1, "writev", -1, cnt)) { errno = EIO; return -1; }
    return real_writev(fd, iov, cnt);
}

ssize_t pwritev(int fd, const struct iovec *iov, int cnt, off_t off) {
    REAL(pwritev);
    if (decide(fd, 1, "pwritev", (long long)off, cnt)) { errno = EIO; return -1; }
    return real_pwritev(fd, iov, cnt, off);
}

int fsync(int fd) {
    REAL(fsync);
    if (decide(fd, 2, "fsync", -1, -1)) { errno = EIO; return -1; }
    return real_fsync(fd);
}

int fdatasync(int fd) {
    REAL(fdatasync);
    if (decide(fd, 2, "fdatasync", -1, -1)) { errno = EIO; return -1; }
    return real_fdatasync(fd);
}

int ftruncate(int fd, off_t len) {
    REAL(ftruncate);
    if (decide(fd, 4, "ftruncate", -1, (long long)len)) { errno = EIO; return -1; }
    return real_ftruncate(fd, len);
}

int ftruncate64(int fd, off64_t len) {
    REAL(ftruncate64);
    if (decide(fd, 4, "ftruncate", -1, (long long)len)) { errno = EIO; return -1; }
    return real_ftruncate64(fd, len);
}

int fallocate(int fd, int m, off_t off, off_t len) {
    REAL(fallocate);
    if (decide(fd, 4, "fallocate", (long long)off, (long long)len)) { errno = EIO; return -1; }
    return real_fallocate(fd, m, off, len);
}

int fallocate64(int fd, int m, off64_t off, off64_t len) {
    REAL(fallocate64);
    if (decide(fd, 4, "fallocate", (long long)off, (long long)len)) { errno = EIO; return -1; }
    return real_fallocate64(fd, m, off, len);
}
