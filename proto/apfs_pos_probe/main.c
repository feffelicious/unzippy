#define _DARWIN_C_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

#ifndef RENAME_EXCL
#define RENAME_EXCL 0x00000004
#endif

#if defined(__APPLE__)
#include <sys/attr.h>
extern int renameatx_np(int fromfd, const char *from, int tofd, const char *to, unsigned int flags);
#endif

static uint64_t now_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

static int cmp_double(const void *a, const void *b) {
    double da = *(const double *)a;
    double db = *(const double *)b;
    return (da > db) - (da < db);
}

static int write_all_seq(int fd, const uint8_t *buf, size_t len) {
    size_t off = 0;
    while (off < len) {
        ssize_t n = write(fd, buf + off, len - off);
        if (n <= 0) {
            if (n < 0 && errno == EINTR) continue;
            return -1;
        }
        off += (size_t)n;
    }
    return 0;
}

static int pwrite_all(int fd, const uint8_t *buf, size_t len, off_t offset) {
    size_t off = 0;
    while (off < len) {
        ssize_t n = pwrite(fd, buf + off, len - off, offset + (off_t)off);
        if (n <= 0) {
            if (n < 0 && errno == EINTR) continue;
            return -1;
        }
        off += (size_t)n;
    }
    return 0;
}

typedef struct {
    int fd;
    const uint8_t *pattern;
    size_t chunk_bytes;
    size_t total_chunks;
    size_t stride;
    size_t start_idx;
    int err;
} writer_arg_t;

static void *pwrite_worker(void *arg) {
    writer_arg_t *w = (writer_arg_t *)arg;
    for (size_t i = w->start_idx; i < w->total_chunks; i += w->stride) {
        off_t off = (off_t)(i * w->chunk_bytes);
        if (pwrite_all(w->fd, w->pattern, w->chunk_bytes, off) != 0) {
            w->err = errno;
            return NULL;
        }
    }
    return NULL;
}

static double run_seq(const char *dir, const uint8_t *pattern, size_t total_bytes, size_t chunk_bytes, int iter) {
    char tmp_name[128], final_name[128];
    char tmp_path[512], final_path[512];
    snprintf(tmp_name, sizeof(tmp_name), ".apfs_pos_probe.seq.%d.%d.tmp", (int)getpid(), iter);
    snprintf(final_name, sizeof(final_name), "apfs_pos_probe_seq_%d.bin", iter);
    snprintf(tmp_path, sizeof(tmp_path), "%s/%s", dir, tmp_name);
    snprintf(final_path, sizeof(final_path), "%s/%s", dir, final_name);
    unlink(tmp_path);
    unlink(final_path);

    int dirfd = open(dir, O_RDONLY);
    if (dirfd < 0) return -1.0;

    uint64_t t0 = now_ns();
    int fd = openat(dirfd, tmp_name, O_WRONLY | O_CREAT | O_EXCL, 0644);
    if (fd < 0) {
        close(dirfd);
        return -1.0;
    }
    size_t chunks = total_bytes / chunk_bytes;
    for (size_t i = 0; i < chunks; i++) {
        if (write_all_seq(fd, pattern, chunk_bytes) != 0) {
            close(fd);
            unlinkat(dirfd, tmp_name, 0);
            close(dirfd);
            return -1.0;
        }
    }
    close(fd);
#if defined(__APPLE__)
    int rc = renameatx_np(dirfd, tmp_name, dirfd, final_name, RENAME_EXCL);
#else
    int rc = renameat(dirfd, tmp_name, dirfd, final_name);
#endif
    uint64_t t1 = now_ns();
    if (rc != 0) {
        unlinkat(dirfd, tmp_name, 0);
        close(dirfd);
        return -1.0;
    }
    unlinkat(dirfd, final_name, 0);
    close(dirfd);
    return (double)(t1 - t0) / 1e9;
}

static double run_parallel(const char *dir, const uint8_t *pattern, size_t total_bytes, size_t chunk_bytes, int writers, int iter) {
    char tmp_name[128], final_name[128];
    snprintf(tmp_name, sizeof(tmp_name), ".apfs_pos_probe.k%d.%d.%d.tmp", writers, (int)getpid(), iter);
    snprintf(final_name, sizeof(final_name), "apfs_pos_probe_k%d_%d.bin", writers, iter);

    int dirfd = open(dir, O_RDONLY);
    if (dirfd < 0) return -1.0;
    unlinkat(dirfd, tmp_name, 0);
    unlinkat(dirfd, final_name, 0);

    int *fds = (int *)calloc((size_t)writers, sizeof(int));
    pthread_t *threads = (pthread_t *)calloc((size_t)writers, sizeof(pthread_t));
    writer_arg_t *args = (writer_arg_t *)calloc((size_t)writers, sizeof(writer_arg_t));
    if (!fds || !threads || !args) {
        free(fds);
        free(threads);
        free(args);
        close(dirfd);
        return -1.0;
    }

    uint64_t t0 = now_ns();
    fds[0] = openat(dirfd, tmp_name, O_WRONLY | O_CREAT | O_EXCL, 0644);
    if (fds[0] < 0) {
        free(fds);
        free(threads);
        free(args);
        close(dirfd);
        return -1.0;
    }
    for (int i = 1; i < writers; i++) {
        fds[i] = openat(dirfd, tmp_name, O_WRONLY | O_NOFOLLOW, 0);
        if (fds[i] < 0) {
            for (int j = 0; j < i; j++) close(fds[j]);
            unlinkat(dirfd, tmp_name, 0);
            free(fds);
            free(threads);
            free(args);
            close(dirfd);
            return -1.0;
        }
    }

    size_t chunks = total_bytes / chunk_bytes;
    for (int i = 0; i < writers; i++) {
        args[i].fd = fds[i];
        args[i].pattern = pattern;
        args[i].chunk_bytes = chunk_bytes;
        args[i].total_chunks = chunks;
        args[i].stride = (size_t)writers;
        args[i].start_idx = (size_t)i;
        args[i].err = 0;
        pthread_create(&threads[i], NULL, pwrite_worker, &args[i]);
    }
    int failed = 0;
    for (int i = 0; i < writers; i++) {
        pthread_join(threads[i], NULL);
        if (args[i].err != 0) failed = 1;
        close(fds[i]);
    }
    if (failed) {
        unlinkat(dirfd, tmp_name, 0);
        free(fds);
        free(threads);
        free(args);
        close(dirfd);
        return -1.0;
    }
#if defined(__APPLE__)
    int rc = renameatx_np(dirfd, tmp_name, dirfd, final_name, RENAME_EXCL);
#else
    int rc = renameat(dirfd, tmp_name, dirfd, final_name);
#endif
    uint64_t t1 = now_ns();
    if (rc != 0) {
        unlinkat(dirfd, tmp_name, 0);
        free(fds);
        free(threads);
        free(args);
        close(dirfd);
        return -1.0;
    }
    unlinkat(dirfd, final_name, 0);
    free(fds);
    free(threads);
    free(args);
    close(dirfd);
    return (double)(t1 - t0) / 1e9;
}

int main(int argc, char **argv) {
    const char *dir = argc > 1 ? argv[1] : "/tmp";
    size_t total_mib = argc > 2 ? (size_t)strtoull(argv[2], NULL, 10) : 1024;
    size_t chunk_mib = argc > 3 ? (size_t)strtoull(argv[3], NULL, 10) : 4;
    int runs = argc > 4 ? atoi(argv[4]) : 5;
    if (runs < 1) runs = 1;
    size_t total_bytes = total_mib * 1024ULL * 1024ULL;
    size_t chunk_bytes = chunk_mib * 1024ULL * 1024ULL;
    if (chunk_bytes == 0 || total_bytes < chunk_bytes) {
        fprintf(stderr, "invalid sizes\n");
        return 2;
    }
    total_bytes = (total_bytes / chunk_bytes) * chunk_bytes;

    uint8_t *pattern = (uint8_t *)malloc(chunk_bytes);
    if (!pattern) return 1;
    for (size_t i = 0; i < chunk_bytes; i++) {
        pattern[i] = (uint8_t)((i * 131u) ^ (i >> 8));
    }

    printf("M5.3 APFS Positioned-Write Kill-Gate Probe\n");
    printf("  dir: %s | total: %zu MiB | chunk: %zu MiB | runs: %d\n", dir, total_mib, chunk_mib, runs);
#if defined(__APPLE__)
    printf("  publish: renameatx_np(RENAME_EXCL)\n");
#else
    printf("  publish: renameat (non-macOS dry-run)\n");
#endif

    /* Warmup */
    (void)run_seq(dir, pattern, chunk_bytes * 4, chunk_bytes, 999);

    double *seq = (double *)calloc((size_t)runs, sizeof(double));
    for (int i = 0; i < runs; i++) {
        seq[i] = run_seq(dir, pattern, total_bytes, chunk_bytes, i);
        if (seq[i] < 0) {
            fprintf(stderr, "seq write failed\n");
            free(pattern);
            free(seq);
            return 1;
        }
    }
    qsort(seq, (size_t)runs, sizeof(double), cmp_double);
    double seq_med = seq[runs / 2];
    printf("  K=1 seq  : median %.4fs (%.1f MiB/s)\n", seq_med, (double)total_mib / seq_med);

    int ks[] = {2, 4, 8};
    double k4_speedup = 0.0;
    for (size_t ki = 0; ki < 3; ki++) {
        int k = ks[ki];
        double *vals = (double *)calloc((size_t)runs, sizeof(double));
        for (int i = 0; i < runs; i++) {
            vals[i] = run_parallel(dir, pattern, total_bytes, chunk_bytes, k, i);
            if (vals[i] < 0) {
                fprintf(stderr, "parallel K=%d write failed\n", k);
                free(vals);
                free(pattern);
                free(seq);
                return 1;
            }
        }
        qsort(vals, (size_t)runs, sizeof(double), cmp_double);
        double med = vals[runs / 2];
        double sp = seq_med / med;
        if (k == 4) k4_speedup = sp;
        printf("  K=%d pwrite: median %.4fs (%.1f MiB/s) -> %.2fx\n", k, med, (double)total_mib / med, sp);
        free(vals);
    }

    printf("\nKill-Gate Verdict (K=4 threshold >= 1.30x): %s (%.2fx)\n",
           k4_speedup >= 1.30 ? "PASS (pending explicit owner approval for .tmp leftover on SIGKILL)" : "FAIL",
           k4_speedup);

    free(pattern);
    free(seq);
    return 0;
}
