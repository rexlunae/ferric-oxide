/*
 * Freestanding static Linux ELF64 guest test exercising Ferric Oxide's Tier 1
 * Linux ABI on both x86_64 and aarch64 without any libc dependency.
 */

#include <stddef.h>
#include <stdint.h>

#if defined(__x86_64__)

#define NR_READ 0
#define NR_WRITE 1
#define NR_CLOSE 3
#define NR_FSTAT 5
#define NR_LSEEK 8
#define NR_MMAP 9
#define NR_MPROTECT 10
#define NR_MUNMAP 11
#define NR_BRK 12
#define NR_PREAD64 17
#define NR_PWRITE64 18
#define NR_READV 19
#define NR_WRITEV 20
#define NR_MREMAP 25
#define NR_DUP 32
#define NR_GETPID 39
#define NR_UNAME 63
#define NR_FCNTL 72
#define NR_FSYNC 74
#define NR_FTRUNCATE 77
#define NR_GETCWD 79
#define NR_CHDIR 80
#define NR_FCHDIR 81
#define NR_UMASK 95
#define NR_ARCH_PRCTL 158
#define NR_GETTID 186
#define NR_FUTEX 202
#define NR_GETDENTS64 217
#define NR_CLOCK_GETTIME 228
#define NR_CLOCK_GETRES 229
#define NR_EXIT_GROUP 231
#define NR_OPENAT 257
#define NR_MKDIRAT 258
#define NR_NEWFSTATAT 262
#define NR_UNLINKAT 263
#define NR_FACCESSAT 269
#define NR_DUP3 292
#define NR_PIPE2 293
#define NR_RENAMEAT2 316
#define NR_STATX 332
#define LINUX_O_DIRECTORY 0200000

struct linux_stat {
    uint64_t st_dev;
    uint64_t st_ino;
    uint64_t st_nlink;
    uint32_t st_mode;
    uint32_t st_uid;
    uint32_t st_gid;
    uint32_t _pad0;
    uint64_t st_rdev;
    int64_t st_size;
    int64_t st_blksize;
    int64_t st_blocks;
    int64_t st_atime;
    int64_t st_atime_nsec;
    int64_t st_mtime;
    int64_t st_mtime_nsec;
    int64_t st_ctime;
    int64_t st_ctime_nsec;
    int64_t _unused[3];
};

static inline long sys6(long nr, long a0, long a1, long a2, long a3, long a4, long a5) {
    long ret;
    register long r10 __asm__("r10") = a3;
    register long r8 __asm__("r8") = a4;
    register long r9 __asm__("r9") = a5;
    __asm__ volatile(
        "syscall"
        : "=a"(ret)
        : "a"(nr), "D"(a0), "S"(a1), "d"(a2), "r"(r10), "r"(r8), "r"(r9)
        : "rcx", "r11", "memory"
    );
    return ret;
}

#elif defined(__aarch64__)

#define NR_GETCWD 17
#define NR_DUP 23
#define NR_DUP3 24
#define NR_FCNTL 25
#define NR_MKDIRAT 34
#define NR_UNLINKAT 35
#define NR_FTRUNCATE 46
#define NR_FACCESSAT 48
#define NR_CHDIR 49
#define NR_FCHDIR 50
#define NR_OPENAT 56
#define NR_CLOSE 57
#define NR_PIPE2 59
#define NR_GETDENTS64 61
#define NR_LSEEK 62
#define NR_READ 63
#define NR_WRITE 64
#define NR_READV 65
#define NR_WRITEV 66
#define NR_PREAD64 67
#define NR_PWRITE64 68
#define NR_NEWFSTATAT 79
#define NR_FSTAT 80
#define NR_FSYNC 82
#define NR_EXIT_GROUP 94
#define NR_FUTEX 98
#define NR_CLOCK_GETTIME 113
#define NR_CLOCK_GETRES 114
#define NR_UNAME 160
#define NR_UMASK 166
#define NR_GETPID 172
#define NR_GETTID 178
#define NR_BRK 214
#define NR_MUNMAP 215
#define NR_MREMAP 216
#define NR_MMAP 222
#define NR_MPROTECT 226
#define NR_RENAMEAT2 276
#define NR_STATX 291
#define LINUX_O_DIRECTORY 040000

struct linux_stat {
    uint64_t st_dev;
    uint64_t st_ino;
    uint32_t st_mode;
    uint32_t st_nlink;
    uint32_t st_uid;
    uint32_t st_gid;
    uint64_t st_rdev;
    uint64_t _pad1;
    int64_t st_size;
    int32_t st_blksize;
    int32_t _pad2;
    int64_t st_blocks;
    int64_t st_atime;
    int64_t st_atime_nsec;
    int64_t st_mtime;
    int64_t st_mtime_nsec;
    int64_t st_ctime;
    int64_t st_ctime_nsec;
    int32_t _unused[2];
};

static inline long sys6(long nr, long a0, long a1, long a2, long a3, long a4, long a5) {
    register long x8 __asm__("x8") = nr;
    register long x0 __asm__("x0") = a0;
    register long x1 __asm__("x1") = a1;
    register long x2 __asm__("x2") = a2;
    register long x3 __asm__("x3") = a3;
    register long x4 __asm__("x4") = a4;
    register long x5 __asm__("x5") = a5;
    __asm__ volatile(
        "svc #0"
        : "+r"(x0)
        : "r"(x8), "r"(x1), "r"(x2), "r"(x3), "r"(x4), "r"(x5)
        : "memory"
    );
    return x0;
}

#else
#error "Unsupported architecture"
#endif

static inline long sys1(long nr, long a0) { return sys6(nr, a0, 0, 0, 0, 0, 0); }
static inline long sys2(long nr, long a0, long a1) { return sys6(nr, a0, a1, 0, 0, 0, 0); }
static inline long sys3(long nr, long a0, long a1, long a2) { return sys6(nr, a0, a1, a2, 0, 0, 0); }
static inline long sys4(long nr, long a0, long a1, long a2, long a3) { return sys6(nr, a0, a1, a2, a3, 0, 0); }

static inline long sys5(long nr, long a0, long a1, long a2, long a3, long a4) {
    return sys6(nr, a0, a1, a2, a3, a4, 0);
}

struct linux_statx_timestamp {
    int64_t tv_sec;
    uint32_t tv_nsec;
    int32_t _reserved;
};

struct linux_statx {
    uint32_t stx_mask;
    uint32_t stx_blksize;
    uint64_t stx_attributes;
    uint32_t stx_nlink;
    uint32_t stx_uid;
    uint32_t stx_gid;
    uint16_t stx_mode;
    uint16_t _spare0[1];
    uint64_t stx_ino;
    uint64_t stx_size;
    uint64_t stx_blocks;
    uint64_t stx_attributes_mask;
    struct linux_statx_timestamp stx_atime;
    struct linux_statx_timestamp stx_btime;
    struct linux_statx_timestamp stx_ctime;
    struct linux_statx_timestamp stx_mtime;
    uint32_t stx_rdev_major;
    uint32_t stx_rdev_minor;
    uint32_t stx_dev_major;
    uint32_t stx_dev_minor;
    uint64_t stx_mnt_id;
    uint32_t stx_dio_mem_align;
    uint32_t stx_dio_offset_align;
    uint64_t _spare3[12];
};

struct linux_iovec {
    void *iov_base;
    size_t iov_len;
};

struct linux_timespec {
    int64_t tv_sec;
    int64_t tv_nsec;
};

struct linux_utsname {
    char sysname[65];
    char nodename[65];
    char release[65];
    char version[65];
    char machine[65];
    char domainname[65];
};

static size_t cstrlen(const char *s) {
    size_t n = 0;
    while (s[n] != '\0') {
        n++;
    }
    return n;
}

static int cstreq(const char *a, const char *b) {
    size_t i = 0;
    while (a[i] != '\0' && b[i] != '\0') {
        if (a[i] != b[i]) {
            return 0;
        }
        i++;
    }
    return a[i] == b[i];
}

static int starts_with(const char *s, const char *prefix) {
    size_t i = 0;
    while (prefix[i] != '\0') {
        if (s[i] != prefix[i]) {
            return 0;
        }
        i++;
    }
    return 1;
}

static void write_str(int fd, const char *s) {
    (void)sys3(NR_WRITE, fd, (long)s, (long)cstrlen(s));
}

static void fail(int code, const char *msg) {
    write_str(2, "FAIL: ");
    write_str(2, msg);
    write_str(2, "\n");
    sys1(NR_EXIT_GROUP, code);
    for (;;) {}
}

void guest_main(uintptr_t *sp) {
    if (((uintptr_t)sp & 0xf) != 0) {
        fail(1, "initial sp not 16-byte aligned");
    }

    uintptr_t argc = sp[0];
    const char **argv = (const char **)(sp + 1);
    if (argc != 2 || !cstreq(argv[1], "hello-arg")) {
        fail(2, "unexpected argc/argv");
    }
    write_str(1, "FERRIC_LINUX_ARGV=");
    write_str(1, argv[1]);
    write_str(1, "\n");

    const char **envp = argv + argc + 1;
    int found_env = 0;
    int zero_stdin = 0;
    size_t env_count = 0;
    while (envp[env_count] != NULL) {
        if (starts_with(envp[env_count], "FERRIC_LINUX_ENV=")) {
            if (cstreq(envp[env_count], "FERRIC_LINUX_ENV=ok")) {
                found_env = 1;
            }
        } else if (cstreq(envp[env_count], "FERRIC_LINUX_ZERO_STDIN=1")) {
            zero_stdin = 1;
        }
        env_count++;
    }
    if (!found_env) {
        fail(3, "missing FERRIC_LINUX_ENV=ok");
    }
    write_str(1, "FERRIC_LINUX_ENV=ok\n");

    /* Inspect auxiliary vector (AT_PAGESZ=6, AT_RANDOM=25). */
    uintptr_t *auxv = (uintptr_t *)(envp + env_count + 1);
    uintptr_t pagesz = 0;
    uintptr_t random_ptr = 0;
    for (size_t i = 0; auxv[i] != 0; i += 2) {
        if (auxv[i] == 6) {
            pagesz = auxv[i + 1];
        } else if (auxv[i] == 25) {
            random_ptr = auxv[i + 1];
        }
    }
    if (pagesz != 4096 || random_ptr == 0) {
        fail(4, "missing AT_PAGESZ or AT_RANDOM");
    }

    /* uname(2) */
    struct linux_utsname uts;
    if (sys1(NR_UNAME, (long)&uts) != 0) {
        fail(5, "uname failed");
    }
    if (!cstreq(uts.sysname, "Linux")) {
        fail(6, "uname sysname != Linux");
    }
#if defined(__x86_64__)
    if (!cstreq(uts.machine, "x86_64")) {
        fail(7, "uname machine != x86_64");
    }
#elif defined(__aarch64__)
    if (!cstreq(uts.machine, "aarch64")) {
        fail(7, "uname machine != aarch64");
    }
#endif

    /* Identity & umask */
    if (sys1(NR_GETPID, 0) <= 0 || sys1(NR_GETTID, 0) <= 0) {
        fail(8, "getpid/gettid <= 0");
    }
    long old_mask = sys1(NR_UMASK, 0027);
    if (sys1(NR_UMASK, old_mask) != 0027) {
        fail(9, "umask roundtrip mismatch");
    }

    /* Clocks */
    struct linux_timespec ts = {0, 0};
    struct linux_timespec res = {0, 0};
    if (sys2(NR_CLOCK_GETTIME, 1 /* CLOCK_MONOTONIC */, (long)&ts) != 0 ||
        sys2(NR_CLOCK_GETRES, 1, (long)&res) != 0 || res.tv_nsec <= 0) {
        fail(10, "clock_gettime/clock_getres failed");
    }

    /* brk(2) grow & shrink */
    long brk0 = sys1(NR_BRK, 0);
    if (brk0 <= 0) {
        fail(11, "brk(0) failed");
    }
    long brk1 = sys1(NR_BRK, brk0 + 8192);
    if (brk1 < brk0 + 8192) {
        fail(12, "brk grow failed");
    }
    volatile uint64_t *heap_word = (volatile uint64_t *)(uintptr_t)brk0;
    *heap_word = 0x1122334455667788ULL;
    if (*heap_word != 0x1122334455667788ULL) {
        fail(13, "brk memory readback failed");
    }
    if (sys1(NR_BRK, brk0) != brk0) {
        fail(14, "brk shrink failed");
    }

    /* mmap / mprotect / munmap with non-page-multiple length (1000) */
    long mapped = sys6(NR_MMAP, 0, 1000, 0x3 /* RW */, 0x22 /* PRIVATE|ANON */, -1, 0);
    if (mapped < 0) {
        fail(15, "mmap(1000) failed");
    }
    volatile uint32_t *mp = (volatile uint32_t *)(uintptr_t)mapped;
    *mp = 0xdeadbeefU;
    if (*mp != 0xdeadbeefU) {
        fail(16, "mmap readback failed");
    }
    if (sys3(NR_MPROTECT, mapped, 1000, 0x1 /* PROT_READ */) != 0) {
        fail(17, "mprotect(1000) failed");
    }
    if (sys2(NR_MUNMAP, mapped, 1000) != 0) {
        fail(18, "munmap(1000) failed");
    }

#if defined(__x86_64__)
    /* arch_prctl(ARCH_SET_FS / ARCH_GET_FS) */
    uint64_t tls_slot = 0xCAFEBABE12345678ULL;
    if (sys2(NR_ARCH_PRCTL, 0x1002 /* ARCH_SET_FS */, (long)&tls_slot) != 0) {
        fail(19, "arch_prctl(ARCH_SET_FS) failed");
    }
    uint64_t fs_read = 0;
    __asm__ volatile("movq %%fs:0, %0" : "=r"(fs_read));
    if (fs_read != tls_slot) {
        fail(20, "fs:0 TLS readback mismatch");
    }
    uintptr_t got_fs = 0;
    if (sys2(NR_ARCH_PRCTL, 0x1003 /* ARCH_GET_FS */, (long)&got_fs) != 0 ||
        got_fs != (uintptr_t)&tls_slot) {
        fail(21, "arch_prctl(ARCH_GET_FS) mismatch");
    }
#endif

    /* pipe2, lseek(-ESPIPE), fcntl(F_GETFD/F_SETFL O_NONBLOCK), readv, dup, dup3 */
    int fds[2] = {-1, -1};
    if (sys2(NR_PIPE2, (long)fds, 02000000 /* O_CLOEXEC */) != 0 || fds[0] < 3 || fds[1] < 3) {
        fail(22, "pipe2 failed");
    }
    if (sys3(NR_LSEEK, fds[0], 0, 1 /* SEEK_CUR */) != -29 /* -ESPIPE */) {
        fail(23, "lseek on pipe did not return -ESPIPE");
    }
    if (zero_stdin && sys3(NR_LSEEK, 0, 0, 1 /* SEEK_CUR */) != 0) {
        fail(35, "lseek on /dev/zero stdin did not return 0");
    }
    if (sys2(NR_FCNTL, fds[0], 1 /* F_GETFD */) != 1 /* FD_CLOEXEC */) {
        fail(24, "pipe2 O_CLOEXEC not reflected in F_GETFD");
    }
    if (sys3(NR_FCNTL, fds[0], 4 /* F_SETFL */, 04000 /* O_NONBLOCK */) != 0) {
        fail(25, "fcntl F_SETFL O_NONBLOCK failed");
    }
    if ((sys2(NR_FCNTL, fds[0], 3 /* F_GETFL */) & 04000) == 0) {
        fail(26, "fcntl F_GETFL missing O_NONBLOCK");
    }
    char tmp[4];
    if (sys3(NR_READ, fds[0], (long)tmp, 4) != -11 /* -EAGAIN */) {
        fail(27, "nonblocking empty pipe read did not return -EAGAIN");
    }
    if (sys3(NR_WRITE, fds[1], (long)"ping", 4) != 4) {
        fail(28, "pipe write failed");
    }
    /* Clear O_NONBLOCK so a broken readv would block on the second 4-byte iovec! */
    if (sys3(NR_FCNTL, fds[0], 4 /* F_SETFL */, 0) != 0) {
        fail(29, "fcntl clear O_NONBLOCK failed");
    }
    char b0[4] = {0, 0, 0, 0};
    char b1[4] = {0, 0, 0, 0};
    struct linux_iovec riov[2] = {{b0, 4}, {b1, 4}};
    if (sys3(NR_READV, fds[0], (long)riov, 2) != 4 ||
        b0[0] != 'p' || b0[1] != 'i' || b0[2] != 'n' || b0[3] != 'g') {
        fail(30, "pipe readv failed");
    }
    long d = sys1(NR_DUP, fds[0]);
    if (d < 3 || sys2(NR_FCNTL, d, 1 /* F_GETFD */) != 0) {
        fail(31, "dup returned bad fd or leaked FD_CLOEXEC");
    }
    if (sys3(NR_DUP3, fds[0], d, 02000000 /* O_CLOEXEC */) != d ||
        sys2(NR_FCNTL, d, 1 /* F_GETFD */) != 1) {
        fail(32, "dup3 O_CLOEXEC failed");
    }
    /* Nonblocking write <= PIPE_BUF must fail atomically with -EAGAIN when
     * fewer bytes remain than the write size, without enqueueing a partial record. */
    if (sys3(NR_FCNTL, fds[1], 4 /* F_SETFL */, 04000 /* O_NONBLOCK */) != 0) {
        fail(36, "fcntl F_SETFL O_NONBLOCK on pipe writer failed");
    }
    char fill_buf[4096];
    for (size_t i = 0; i < sizeof(fill_buf); i++) {
        fill_buf[i] = 0x5a;
    }
    size_t filled_total = 0;
    while (filled_total < 65536 - 128) {
        size_t want = (65536 - 128) - filled_total;
        if (want > sizeof(fill_buf)) {
            want = sizeof(fill_buf);
        }
        long wn = sys3(NR_WRITE, fds[1], (long)fill_buf, (long)want);
        if (wn <= 0) {
            fail(37, "pipe prefill write failed");
        }
        filled_total += (size_t)wn;
    }
    if (sys3(NR_WRITE, fds[1], (long)fill_buf, 256) != -11 /* -EAGAIN */) {
        fail(38, "atomic nonblocking <=PIPE_BUF write did not return -EAGAIN");
    }
    /* Vectored writev totaling <= PIPE_BUF (128+128=256) must also return -EAGAIN */
    struct linux_iovec atomic_iov[2] = {{fill_buf, 128}, {fill_buf, 128}};
    if (sys3(NR_WRITEV, fds[1], (long)atomic_iov, 2) != -11 /* -EAGAIN */) {
        fail(43, "atomic nonblocking <=PIPE_BUF writev did not return -EAGAIN");
    }
    /* Vectored writev totaling > PIPE_BUF (256+3968=4224) with 128 bytes free must write 128 */
    struct linux_iovec partial_iov[2] = {{fill_buf, 256}, {fill_buf, 3968}};
    if (sys3(NR_WRITEV, fds[1], (long)partial_iov, 2) != 128) {
        fail(44, "nonblocking >PIPE_BUF writev did not make partial progress");
    }
    filled_total += 128;
    if (sys3(NR_FCNTL, fds[0], 4 /* F_SETFL */, 04000 /* O_NONBLOCK */) != 0) {
        fail(39, "fcntl F_SETFL O_NONBLOCK on pipe reader failed");
    }
    size_t drained = 0;
    for (;;) {
        long rn = sys3(NR_READ, fds[0], (long)fill_buf, (long)sizeof(fill_buf));
        if (rn == -11 /* -EAGAIN */) {
            break;
        }
        if (rn <= 0) {
            fail(40, "pipe drain read failed");
        }
        drained += (size_t)rn;
    }
    if (drained != filled_total) {
        fail(41, "atomic nonblocking pipe write leaked partial bytes");
    }
    (void)sys1(NR_CLOSE, d);
    (void)sys1(NR_CLOSE, fds[0]);
    (void)sys1(NR_CLOSE, fds[1]);

    /* futex(FUTEX_WAIT) with 5ms relative timeout must return -ETIMEDOUT (-110) */
    uint32_t futex_word = 7;
    struct linux_timespec rel = {0, 5000000};
    long fr = sys4(NR_FUTEX, (long)&futex_word, 128 /* FUTEX_WAIT | PRIVATE */, 7, (long)&rel);
    if (fr != -110 /* -ETIMEDOUT */) {
        fail(33, "futex relative timeout did not return -ETIMEDOUT");
    }

    /* Phase L2b: getcwd, openat(/dev/zero, /dev/null), mkdirat, chdir, fchdir,
     * pread64/pwrite64, fstat/newfstatat/statx/faccessat, file-backed mmap,
     * mremap grow/shrink, ftruncate, getdents64, renameat2, unlinkat. */
    char cwd_buf[256];
    long cwd_len = sys2(NR_GETCWD, (long)cwd_buf, (long)sizeof(cwd_buf));
    if (cwd_len < 2 || cwd_buf[0] != '/') {
        fail(45, "getcwd failed");
    }
    if (sys2(NR_GETCWD, (long)cwd_buf, 1) != -34 /* -ERANGE */) {
        fail(46, "getcwd(size=1) did not return -ERANGE");
    }

    /* /dev/zero & /dev/null via openat(AT_FDCWD, ...) */
    long zfd = sys4(NR_OPENAT, -100 /* AT_FDCWD */, (long)"/dev/zero", 02000000 /* O_RDONLY|O_CLOEXEC */, 0);
    if (zfd < 0) {
        fail(47, "openat /dev/zero failed");
    }
    uint8_t zbuf[16];
    for (size_t i = 0; i < sizeof(zbuf); i++) {
        zbuf[i] = 0xff;
    }
    if (sys3(NR_READ, zfd, (long)zbuf, (long)sizeof(zbuf)) != 16 || zbuf[0] != 0 || zbuf[15] != 0) {
        fail(48, "read /dev/zero failed");
    }
    struct linux_stat zst;
    if (sys2(NR_FSTAT, zfd, (long)&zst) != 0 || (zst.st_mode & 0xF000U) != 0x2000U /* S_IFCHR */) {
        fail(49, "fstat /dev/zero failed or not S_IFCHR");
    }
    (void)sys1(NR_CLOSE, zfd);

    long nfd = sys4(NR_OPENAT, -100, (long)"/dev/null", 1 | 02000000 /* O_WRONLY|O_CLOEXEC */, 0);
    if (nfd < 0 || sys3(NR_WRITE, nfd, (long)"drop", 4) != 4) {
        fail(50, "openat/write /dev/null failed");
    }
    (void)sys1(NR_CLOSE, nfd);

    /* Open "/" for fchdir restoration later */
    long root_fd = sys4(NR_OPENAT, -100, (long)"/", LINUX_O_DIRECTORY | 02000000, 0);
    if (root_fd < 0) {
        fail(51, "openat / failed");
    }

    /* Clean any stale test dir, then mkdirat + chdir + getcwd */
    (void)sys3(NR_UNLINKAT, -100, (long)"/tmp/ferric-linux-l2b/sample.txt", 0);
    (void)sys3(NR_UNLINKAT, -100, (long)"/tmp/ferric-linux-l2b/renamed.txt", 0);
    (void)sys3(NR_UNLINKAT, -100, (long)"/tmp/ferric-linux-l2b", 0x200 /* AT_REMOVEDIR */);
    if (sys3(NR_MKDIRAT, -100, (long)"/tmp/ferric-linux-l2b", 0755) != 0) {
        fail(52, "mkdirat /tmp/ferric-linux-l2b failed");
    }
    if (sys1(NR_CHDIR, (long)"/tmp/ferric-linux-l2b") != 0) {
        fail(53, "chdir /tmp/ferric-linux-l2b failed");
    }
    cwd_len = sys2(NR_GETCWD, (long)cwd_buf, (long)sizeof(cwd_buf));
    if (cwd_len <= 0 || !cstreq(cwd_buf, "/tmp/ferric-linux-l2b")) {
        fail(54, "getcwd after chdir mismatch");
    }

    /* openat(O_CREAT|O_RDWR|O_TRUNC) + pwrite64/pread64 + cursor unchanged */
    long ffd = sys4(NR_OPENAT, -100, (long)"sample.txt", 2 | 0100 | 01000 | 02000000, 0666);
    if (ffd < 0) {
        fail(55, "openat sample.txt O_CREAT failed");
    }
    if (sys4(NR_PWRITE64, ffd, (long)"hello-linux-fs!", 15, 0) != 15) {
        fail(56, "pwrite64 failed");
    }
    if (sys3(NR_LSEEK, ffd, 0, 1 /* SEEK_CUR */) != 0) {
        fail(57, "pwrite64 modified file cursor");
    }
    char rbuf[16];
    for (size_t i = 0; i < sizeof(rbuf); i++) {
        rbuf[i] = 0;
    }
    if (sys4(NR_PREAD64, ffd, (long)rbuf, 15, 0) != 15 || !cstreq(rbuf, "hello-linux-fs!")) {
        fail(58, "pread64 mismatch");
    }
    if (sys3(NR_LSEEK, ffd, 0, 1 /* SEEK_CUR */) != 0) {
        fail(59, "pread64 modified file cursor");
    }

    /* fstat, newfstatat (path + AT_EMPTY_PATH), statx, faccessat */
    struct linux_stat fst;
    if (sys2(NR_FSTAT, ffd, (long)&fst) != 0 ||
        (fst.st_mode & 0xF000U) != 0x8000U /* S_IFREG */ ||
        fst.st_size != 15) {
        fail(60, "fstat sample.txt mismatch");
    }
    struct linux_stat nst;
    if (sys4(NR_NEWFSTATAT, -100, (long)"sample.txt", (long)&nst, 0) != 0 || nst.st_size != 15) {
        fail(61, "newfstatat sample.txt mismatch");
    }
    struct linux_stat est;
    if (sys4(NR_NEWFSTATAT, ffd, (long)"", (long)&est, 0x1000 /* AT_EMPTY_PATH */) != 0 ||
        est.st_size != 15) {
        fail(62, "newfstatat AT_EMPTY_PATH mismatch");
    }
    struct linux_statx stx;
    if (sys5(NR_STATX, -100, (long)"sample.txt", 0, 0x7ff /* STATX_BASIC_STATS */, (long)&stx) != 0 ||
        stx.stx_size != 15 || (stx.stx_mode & 0xF000U) != 0x8000U) {
        fail(63, "statx sample.txt mismatch");
    }
    if (sys3(NR_FACCESSAT, -100, (long)"sample.txt", 6 /* R_OK|W_OK */) != 0) {
        fail(64, "faccessat sample.txt failed");
    }
    if (sys3(NR_FACCESSAT, -100, (long)"no-such-file", 0 /* F_OK */) != -2 /* -ENOENT */) {
        fail(65, "faccessat missing file did not return -ENOENT");
    }

    /* File-backed mmap(MAP_PRIVATE) on /tmp (ramfs) + on argv[0] (redoxfs) */
    long fm = sys6(NR_MMAP, 0, 4096, 0x1 /* PROT_READ */, 0x2 /* MAP_PRIVATE */, ffd, 0);
    if (fm < 0) {
        fail(66, "file-backed mmap on /tmp failed");
    }
    const char *fmp = (const char *)(uintptr_t)fm;
    if (fmp[0] != 'h' || fmp[5] != '-' || fmp[14] != '!') {
        fail(67, "file-backed mmap content mismatch");
    }
    if (sys2(NR_MUNMAP, fm, 4096) != 0) {
        fail(68, "file-backed munmap failed");
    }
    long self_fd = sys4(NR_OPENAT, -100, (long)argv[0], 02000000 /* O_RDONLY|O_CLOEXEC */, 0);
    if (self_fd >= 0) {
        long elfm = sys6(NR_MMAP, 0, 4096, 0x1 /* PROT_READ */, 0x2 /* MAP_PRIVATE */, self_fd, 0);
        if (elfm < 0) {
            fail(88, "file-backed mmap on redoxfs executable failed");
        }
        const uint8_t *ehdr = (const uint8_t *)(uintptr_t)elfm;
        if (ehdr[0] != 0x7f || ehdr[1] != 'E' || ehdr[2] != 'L' || ehdr[3] != 'F') {
            fail(89, "redoxfs file-backed mmap ELF magic mismatch");
        }
        if (sys2(NR_MUNMAP, elfm, 4096) != 0) {
            fail(90, "redoxfs file-backed munmap failed");
        }
        (void)sys1(NR_CLOSE, self_fd);
    }

    /* Plain O_RDONLY open of a directory (without O_DIRECTORY) + openat(dirfd, ...) */
    long dir_ro = sys4(NR_OPENAT, -100, (long)"/tmp/ferric-linux-l2b", 02000000 /* O_RDONLY|O_CLOEXEC */, 0);
    if (dir_ro < 0) {
        fail(91, "openat directory with O_RDONLY without O_DIRECTORY failed");
    }
    long via_dirfd = sys4(NR_OPENAT, dir_ro, (long)"sample.txt", 02000000 /* O_RDONLY|O_CLOEXEC */, 0);
    if (via_dirfd < 0) {
        fail(92, "openat(dirfd, sample.txt) failed");
    }
    (void)sys1(NR_CLOSE, via_dirfd);
    (void)sys1(NR_CLOSE, dir_ro);

    /* mremap grow (4096 -> 8192 with MREMAP_MAYMOVE) and shrink (8192 -> 4096) */
    long mr0 = sys6(NR_MMAP, 0, 4096, 0x3 /* RW */, 0x22 /* PRIVATE|ANON */, -1, 0);
    if (mr0 < 0) {
        fail(69, "mmap for mremap failed");
    }
    *(volatile uint64_t *)(uintptr_t)mr0 = 0xAABBCCDDEEFF0011ULL;
    long mr1 = sys5(NR_MREMAP, mr0, 4096, 8192, 1 /* MREMAP_MAYMOVE */, 0);
    if (mr1 < 0) {
        fail(70, "mremap grow failed");
    }
    if (*(volatile uint64_t *)(uintptr_t)mr1 != 0xAABBCCDDEEFF0011ULL) {
        fail(71, "mremap did not preserve page contents");
    }
    volatile uint64_t *mr1_hi = (volatile uint64_t *)(uintptr_t)(mr1 + 4096);
    if (*mr1_hi != 0) {
        fail(72, "mremap grown page not zeroed");
    }
    *mr1_hi = 0x123456789ABCDEF0ULL;
    long mr2 = sys5(NR_MREMAP, mr1, 8192, 4096, 0, 0);
    if (mr2 != mr1 || *(volatile uint64_t *)(uintptr_t)mr2 != 0xAABBCCDDEEFF0011ULL) {
        fail(73, "mremap shrink failed");
    }
    if (sys2(NR_MUNMAP, mr2, 4096) != 0) {
        fail(74, "munmap after mremap failed");
    }

    /* ftruncate + fsync */
    if (sys2(NR_FTRUNCATE, ffd, 5) != 0) {
        fail(75, "ftruncate failed");
    }
    if (sys2(NR_FSTAT, ffd, (long)&fst) != 0 || fst.st_size != 5) {
        fail(76, "fstat after ftruncate mismatch");
    }
    if (sys1(NR_FSYNC, ffd) != 0) {
        fail(77, "fsync failed");
    }
    (void)sys1(NR_CLOSE, ffd);

    /* O_PATH directory handle must be rejected by getdents64 with -EBADF */
    long opath_fd = sys4(NR_OPENAT, -100, (long)".", 010000000 | 02000000 /* O_PATH|O_CLOEXEC */, 0);
    if (opath_fd < 0) {
        fail(93, "openat O_PATH . failed");
    }
    uint8_t dbuf[1024];
    if (sys3(NR_GETDENTS64, opath_fd, (long)dbuf, (long)sizeof(dbuf)) != -9 /* -EBADF */) {
        fail(94, "getdents64 on O_PATH did not return -EBADF");
    }
    (void)sys1(NR_CLOSE, opath_fd);

    /* Multi-page getdents64 on ramfs (>4 KiB of entries) */
    char fname[16];
    for (int idx = 0; idx < 160; idx++) {
        fname[0] = 'e';
        fname[1] = '_';
        fname[2] = '0' + (char)((idx / 100) % 10);
        fname[3] = '0' + (char)((idx / 10) % 10);
        fname[4] = '0' + (char)(idx % 10);
        fname[5] = '_';
        fname[6] = 'p';
        fname[7] = 'a';
        fname[8] = 'd';
        fname[9] = '0';
        fname[10] = '1';
        fname[11] = '2';
        fname[12] = '3';
        fname[13] = '\0';
        long tfd = sys4(NR_OPENAT, -100, (long)fname, 1 | 0100 | 02000000 /* O_WRONLY|O_CREAT|O_CLOEXEC */, 0644);
        if (tfd < 0) {
            fail(95, "openat multi-page dirent fixture failed");
        }
        (void)sys1(NR_CLOSE, tfd);
    }

    /* getdents64 on "." must find "sample.txt" and all 160 extra entries */
    long dfd = sys4(NR_OPENAT, -100, (long)".", LINUX_O_DIRECTORY | 02000000, 0);
    if (dfd < 0) {
        fail(78, "openat . failed");
    }
    int saw_sample = 0;
    int saw_extra = 0;
    for (;;) {
        long dn = sys3(NR_GETDENTS64, dfd, (long)dbuf, (long)sizeof(dbuf));
        if (dn < 0) {
            fail(79, "getdents64 failed");
        }
        if (dn == 0) {
            break;
        }
        size_t pos = 0;
        while (pos < (size_t)dn) {
            uint16_t reclen = (uint16_t)dbuf[pos + 16] | ((uint16_t)dbuf[pos + 17] << 8);
            if (reclen < 20 || (reclen & 7U) != 0 || pos + reclen > (size_t)dn) {
                fail(80, "getdents64 malformed reclen");
            }
            const char *name = (const char *)&dbuf[pos + 19];
            if (cstreq(name, "sample.txt")) {
                saw_sample = 1;
            } else if (starts_with(name, "e_")) {
                saw_extra++;
            }
            pos += reclen;
        }
    }
    if (!saw_sample || saw_extra != 160) {
        fail(81, "getdents64 multi-page enumeration mismatch");
    }
    (void)sys1(NR_CLOSE, dfd);
    for (int idx = 0; idx < 160; idx++) {
        fname[0] = 'e';
        fname[1] = '_';
        fname[2] = '0' + (char)((idx / 100) % 10);
        fname[3] = '0' + (char)((idx / 10) % 10);
        fname[4] = '0' + (char)(idx % 10);
        fname[5] = '_';
        fname[6] = 'p';
        fname[7] = 'a';
        fname[8] = 'd';
        fname[9] = '0';
        fname[10] = '1';
        fname[11] = '2';
        fname[12] = '3';
        fname[13] = '\0';
        if (sys3(NR_UNLINKAT, -100, (long)fname, 0) != 0) {
            fail(96, "unlinkat multi-page dirent cleanup failed");
        }
    }

    /* Failed MAP_FIXED of a write-only ramfs file must preserve the existing mapping */
    long wofd = sys4(NR_OPENAT, -100, (long)"sample.txt", 1 | 02000000 /* O_WRONLY|O_CLOEXEC */, 0);
    if (wofd < 0) {
        fail(97, "openat O_WRONLY sample.txt failed");
    }
    long keep_map = sys6(NR_MMAP, 0, 4096, 0x3 /* RW */, 0x22 /* PRIVATE|ANON */, -1, 0);
    if (keep_map < 0) {
        fail(98, "mmap keep_map failed");
    }
    *(volatile uint64_t *)(uintptr_t)keep_map = 0x5566778899AABBCCULL;
    if (sys6(NR_MMAP, keep_map, 4096, 0x1 /* PROT_READ */, 0x12 /* MAP_PRIVATE|MAP_FIXED */, wofd, 0) != -13 /* -EACCES */) {
        fail(99, "MAP_FIXED on O_WRONLY file did not return -EACCES");
    }
    if (*(volatile uint64_t *)(uintptr_t)keep_map != 0x5566778899AABBCCULL) {
        fail(100, "failed MAP_FIXED corrupted original mapping");
    }
    (void)sys2(NR_MUNMAP, keep_map, 4096);
    (void)sys1(NR_CLOSE, wofd);

    /* Unsupported renameat2(RENAME_NOREPLACE) must return -EINVAL; flags=0 renames */
    if (sys5(NR_RENAMEAT2, -100, (long)"sample.txt", -100, (long)"renamed.txt", 1 /* RENAME_NOREPLACE */) != -22 /* -EINVAL */) {
        fail(101, "renameat2(RENAME_NOREPLACE) did not return -EINVAL");
    }
    if (sys5(NR_RENAMEAT2, -100, (long)"sample.txt", -100, (long)"renamed.txt", 0) != 0) {
        fail(82, "renameat2 failed");
    }
    if (sys3(NR_FACCESSAT, -100, (long)"sample.txt", 0) != -2 /* -ENOENT */ ||
        sys3(NR_FACCESSAT, -100, (long)"renamed.txt", 0) != 0) {
        fail(83, "renameat2 post-check failed");
    }

    /* Trailing slash on a regular file and missing intermediate dir before '..' must fail */
    if (sys3(NR_UNLINKAT, -100, (long)"renamed.txt/", 0) != -20 /* -ENOTDIR */) {
        fail(102, "unlinkat trailing slash on regular file did not return -ENOTDIR");
    }
    if (sys3(NR_UNLINKAT, -100, (long)"no-such-dir/../renamed.txt", 0) != -2 /* -ENOENT */) {
        fail(103, "unlinkat missing-parent/.. did not return -ENOENT");
    }
    if (sys3(NR_FACCESSAT, -100, (long)"renamed.txt", 0) != 0) {
        fail(104, "rejected unlinkat unexpectedly deleted renamed.txt");
    }

    /* Rename current working directory and recreate old name: relative ops must follow moved dir */
    (void)sys3(NR_UNLINKAT, -100, (long)"/tmp/ferric-linux-l2b-moved/renamed.txt", 0);
    (void)sys3(NR_UNLINKAT, -100, (long)"/tmp/ferric-linux-l2b-moved", 0x200);
    if (sys5(NR_RENAMEAT2, -100, (long)"/tmp/ferric-linux-l2b", -100, (long)"/tmp/ferric-linux-l2b-moved", 0) != 0) {
        fail(105, "rename of cwd failed");
    }
    if (sys3(NR_MKDIRAT, -100, (long)"/tmp/ferric-linux-l2b", 0755) != 0) {
        fail(106, "recreate old cwd name failed");
    }
    long repl_fd = sys4(NR_OPENAT, -100, (long)"/tmp/ferric-linux-l2b/renamed.txt", 1 | 0100 | 02000000, 0644);
    if (repl_fd < 0) {
        fail(107, "create file in replacement dir failed");
    }
    (void)sys1(NR_CLOSE, repl_fd);
    cwd_len = sys2(NR_GETCWD, (long)cwd_buf, (long)sizeof(cwd_buf));
    if (cwd_len <= 0 || !cstreq(cwd_buf, "/tmp/ferric-linux-l2b-moved")) {
        fail(108, "getcwd after cwd rename did not report moved path");
    }
    if (sys3(NR_UNLINKAT, -100, (long)"renamed.txt", 0) != 0) {
        fail(109, "relative unlinkat in moved cwd failed");
    }
    if (sys3(NR_FACCESSAT, -100, (long)"/tmp/ferric-linux-l2b-moved/renamed.txt", 0) != -2 ||
        sys3(NR_FACCESSAT, -100, (long)"/tmp/ferric-linux-l2b/renamed.txt", 0) != 0) {
        fail(110, "relative unlinkat targeted replacement dir instead of moved cwd");
    }
    /* Trailing-slash open(O_CREAT) must fail (-EISDIR) without creating a dir,
     * while mkdir("/tmp/ferric-linux-l2b-moved/new-dir/") must succeed. */
    if (sys4(NR_OPENAT, -100, (long)"/tmp/ferric-linux-l2b-moved/bad-file/", 1 | 0100 | 02000000, 0755) != -21 /* -EISDIR */) {
        fail(111, "openat trailing-slash O_CREAT did not return -EISDIR");
    }
    if (sys3(NR_FACCESSAT, -100, (long)"/tmp/ferric-linux-l2b-moved/bad-file", 0) != -2 /* -ENOENT */) {
        fail(112, "openat trailing-slash O_CREAT unexpectedly created entry");
    }
    if (sys3(NR_MKDIRAT, -100, (long)"/tmp/ferric-linux-l2b-moved/build..old/", 0755) != 0) {
        fail(113, "mkdirat with trailing slash and literal .. in name failed");
    }
    long dd_fd = sys4(NR_OPENAT, -100, (long)"/tmp/ferric-linux-l2b-moved/build..old/nested.txt", 2 | 0100 | 02000000, 0644);
    if (dd_fd < 0) {
        fail(114, "openat nested file under literal build..old failed");
    }
    if (sys4(NR_PWRITE64, dd_fd, (long)"fixed!", 6, 0) != 6) {
        fail(115, "pwrite64 nested.txt failed");
    }
    /* Trailing "/." on a regular file (including a name containing "..") must
     * return -ENOTDIR and leave file contents untouched even with O_WRONLY|O_TRUNC. */
    if (sys4(NR_OPENAT, -100, (long)"/tmp/ferric-linux-l2b-moved/build..old/nested.txt/.", 1 | 01000 | 02000000, 0) != -20 /* -ENOTDIR */) {
        fail(124, "openat regular-file/. with O_WRONLY|O_TRUNC did not return -ENOTDIR");
    }
    char dd_check[8] = {0};
    if (sys4(NR_PREAD64, dd_fd, (long)dd_check, 6, 0) != 6 || !cstreq(dd_check, "fixed!")) {
        fail(125, "rejected openat regular-file/. truncated file contents");
    }
    /* MAP_FIXED_NOREPLACE and MAP_FIXED of a ramfs file into a recently freed page must succeed */
    long free_slot = sys6(NR_MMAP, 0, 4096, 0x3, 0x22, -1, 0);
    if (free_slot < 0 || sys2(NR_MUNMAP, free_slot, 4096) != 0) {
        fail(116, "alloc/munmap free_slot failed");
    }
    long fnr = sys6(NR_MMAP, free_slot, 4096, 0x1 /* PROT_READ */, 0x100002 /* MAP_PRIVATE|MAP_FIXED_NOREPLACE */, dd_fd, 0);
    if (fnr != free_slot || ((const char *)(uintptr_t)fnr)[0] != 'f' || ((const char *)(uintptr_t)fnr)[5] != '!') {
        fail(117, "MAP_FIXED_NOREPLACE ramfs file into freed page failed");
    }
    /* Second MAP_FIXED_NOREPLACE over occupied range must fail with -EEXIST (-17) */
    if (sys6(NR_MMAP, free_slot, 4096, 0x1, 0x100002, dd_fd, 0) != -17 /* -EEXIST */) {
        fail(118, "MAP_FIXED_NOREPLACE over occupied range did not return -EEXIST");
    }
    /* MAP_FIXED over occupied range must succeed */
    long ffix = sys6(NR_MMAP, free_slot, 4096, 0x1, 0x12 /* MAP_PRIVATE|MAP_FIXED */, dd_fd, 0);
    if (ffix != free_slot || ((const char *)(uintptr_t)ffix)[0] != 'f') {
        fail(119, "MAP_FIXED ramfs file over occupied range failed");
    }
    (void)sys2(NR_MUNMAP, ffix, 4096);
    (void)sys1(NR_CLOSE, dd_fd);
    if (sys3(NR_UNLINKAT, -100, (long)"/tmp/ferric-linux-l2b-moved/build..old/nested.txt", 0) != 0 ||
        sys3(NR_UNLINKAT, -100, (long)"/tmp/ferric-linux-l2b-moved/build..old", 0x200) != 0) {
        fail(120, "cleanup build..old failed");
    }

    /* Remove current working directory by absolute path; relative rename into it must fail (-ENOENT) */
    if (sys3(NR_UNLINKAT, -100, (long)"/tmp/ferric-linux-l2b-moved", 0x200 /* AT_REMOVEDIR */) != 0) {
        fail(121, "rmdir of active cwd failed");
    }
    if (sys5(NR_RENAMEAT2, -100, (long)"/tmp/ferric-linux-l2b/renamed.txt", -100, (long)"should-not-hit-root", 0) != -2 /* -ENOENT */) {
        fail(122, "rename into deleted cwd did not return -ENOENT");
    }
    if (sys3(NR_FACCESSAT, -100, (long)"/tmp/should-not-hit-root", 0) != -2 ||
        sys3(NR_FACCESSAT, -100, (long)"/tmp/ferric-linux-l2b/renamed.txt", 0) != 0) {
        fail(123, "rename into deleted cwd leaked entry into /tmp root");
    }

    if (sys1(NR_FCHDIR, root_fd) != 0) {
        fail(84, "fchdir(root_fd) failed");
    }
    (void)sys1(NR_CLOSE, root_fd);
    cwd_len = sys2(NR_GETCWD, (long)cwd_buf, (long)sizeof(cwd_buf));
    if (cwd_len <= 0 || !cstreq(cwd_buf, "/")) {
        fail(85, "getcwd after fchdir(/) mismatch");
    }
    if (sys3(NR_UNLINKAT, -100, (long)"/tmp/ferric-linux-l2b/renamed.txt", 0) != 0) {
        fail(86, "unlinkat replacement renamed.txt failed");
    }
    if (sys3(NR_UNLINKAT, -100, (long)"/tmp/ferric-linux-l2b", 0x200 /* AT_REMOVEDIR */) != 0) {
        fail(87, "unlinkat AT_REMOVEDIR failed");
    }

    /* Exercise ramfs specifically via /scheme/logging (present in all images):
     * MAP_PRIVATE snapshot fallback (non-fixed + MAP_FIXED_NOREPLACE + MAP_FIXED)
     * and failed MAP_FIXED on O_WRONLY leaving original mapping intact. */
    long rfd = sys4(NR_OPENAT, -100, (long)"/scheme/logging/ferric-linux-ramfs.txt",
                    2 | 0100 | 01000 | 02000000 /* O_RDWR|O_CREAT|O_TRUNC|O_CLOEXEC */, 0644);
    if (rfd >= 0) {
        if (sys4(NR_PWRITE64, rfd, (long)"ramfs-ok!", 9, 0) != 9) {
            fail(126, "pwrite64 ramfs failed");
        }
        long rm = sys6(NR_MMAP, 0, 4096, 0x1 /* PROT_READ */, 0x2 /* MAP_PRIVATE */, rfd, 0);
        if (rm < 0 || ((const char *)(uintptr_t)rm)[0] != 'r' || ((const char *)(uintptr_t)rm)[8] != '!') {
            fail(127, "ramfs MAP_PRIVATE snapshot mmap failed");
        }
        if (sys2(NR_MUNMAP, rm, 4096) != 0) {
            fail(128, "ramfs munmap failed");
        }
        long rfnr = sys6(NR_MMAP, rm, 4096, 0x1, 0x100002 /* MAP_PRIVATE|MAP_FIXED_NOREPLACE */, rfd, 0);
        if (rfnr != rm || ((const char *)(uintptr_t)rfnr)[0] != 'r') {
            fail(129, "ramfs MAP_FIXED_NOREPLACE into freed slot failed");
        }
        if (sys6(NR_MMAP, rm, 4096, 0x1, 0x100002, rfd, 0) != -17 /* -EEXIST */) {
            fail(130, "ramfs MAP_FIXED_NOREPLACE over occupied slot did not return -EEXIST");
        }
        (void)sys2(NR_MUNMAP, rfnr, 4096);
        (void)sys1(NR_CLOSE, rfd);
        if (sys3(NR_UNLINKAT, -100, (long)"/scheme/logging/ferric-linux-ramfs.txt", 0) != 0) {
            fail(131, "unlinkat ramfs fixture failed");
        }
    }

    /* Unknown syscall must return -ENOSYS (-38) */
    if (sys1(9999, 0) != -38) {
        fail(34, "unknown syscall did not return -ENOSYS");
    }

    /* writev(1, ...) final marker */
    struct linux_iovec wiov[2] = {
        {(void *)"FERRIC_LINUX_", 13},
        {(void *)"GUEST_OK\n", 9},
    };
    if (sys3(NR_WRITEV, 1, (long)wiov, 2) != 22) {
        fail(35, "writev failed");
    }

    sys1(NR_EXIT_GROUP, 42);
    for (;;) {}
}

#if defined(__x86_64__)
__attribute__((naked)) void _start(void) {
    __asm__ volatile(
        "movq %rsp, %rdi\n"
        "call guest_main\n"
        "ud2\n"
    );
}
#elif defined(__aarch64__)
__attribute__((naked)) void _start(void) {
    __asm__ volatile(
        "mov x0, sp\n"
        "bl guest_main\n"
        "brk #0\n"
    );
}
#endif
