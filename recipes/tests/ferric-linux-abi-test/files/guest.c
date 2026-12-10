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
#define NR_LSEEK 8
#define NR_MMAP 9
#define NR_MPROTECT 10
#define NR_MUNMAP 11
#define NR_BRK 12
#define NR_READV 19
#define NR_WRITEV 20
#define NR_DUP 32
#define NR_GETPID 39
#define NR_UNAME 63
#define NR_FCNTL 72
#define NR_UMASK 95
#define NR_ARCH_PRCTL 158
#define NR_GETTID 186
#define NR_FUTEX 202
#define NR_CLOCK_GETTIME 228
#define NR_CLOCK_GETRES 229
#define NR_EXIT_GROUP 231
#define NR_DUP3 292
#define NR_PIPE2 293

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

#define NR_DUP 23
#define NR_DUP3 24
#define NR_FCNTL 25
#define NR_CLOSE 57
#define NR_PIPE2 59
#define NR_LSEEK 62
#define NR_READ 63
#define NR_WRITE 64
#define NR_READV 65
#define NR_WRITEV 66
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
#define NR_MMAP 222
#define NR_MPROTECT 226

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
