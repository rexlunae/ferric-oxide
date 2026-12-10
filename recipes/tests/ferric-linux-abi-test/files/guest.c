/*
 * Freestanding static Linux ELF64 guest test exercising Ferric Oxide's Tier 1
 * Linux ABI on both x86_64 and aarch64 without any libc dependency.
 */

#include <stddef.h>
#include <stdint.h>

/* Freestanding compiler-emitted memory helpers (linked with -nostdlib). */
void *memset(void *dst, int val, size_t n) {
    uint8_t *p = (uint8_t *)dst;
    for (size_t i = 0; i < n; i++) {
        p[i] = (uint8_t)val;
    }
    return dst;
}

void *memcpy(void *dst, const void *src, size_t n) {
    uint8_t *d = (uint8_t *)dst;
    const uint8_t *s = (const uint8_t *)src;
    for (size_t i = 0; i < n; i++) {
        d[i] = s[i];
    }
    return dst;
}

#if defined(__x86_64__)

#define NR_READ 0
#define NR_WRITE 1
#define NR_CLOSE 3
#define NR_FSTAT 5
#define NR_POLL 7
#define NR_LSEEK 8
#define NR_MMAP 9
#define NR_MPROTECT 10
#define NR_MUNMAP 11
#define NR_BRK 12
#define NR_RT_SIGACTION 13
#define NR_RT_SIGPROCMASK 14
#define NR_RT_SIGRETURN 15
#define NR_IOCTL 16
#define NR_PREAD64 17
#define NR_PWRITE64 18
#define NR_READV 19
#define NR_WRITEV 20
#define NR_SCHED_YIELD 24
#define NR_MREMAP 25
#define NR_DUP 32
#define NR_GETPID 39
#define NR_SOCKET 41
#define NR_CONNECT 42
#define NR_ACCEPT 43
#define NR_SENDTO 44
#define NR_RECVFROM 45
#define NR_SENDMSG 46
#define NR_RECVMSG 47
#define NR_SHUTDOWN 48
#define NR_BIND 49
#define NR_LISTEN 50
#define NR_GETSOCKNAME 51
#define NR_GETPEERNAME 52
#define NR_SOCKETPAIR 53
#define NR_SETSOCKOPT 54
#define NR_GETSOCKOPT 55
#define NR_CLONE 56
#define NR_FORK 57
#define NR_VFORK 58
#define NR_EXECVE 59
#define NR_EXIT 60
#define NR_WAIT4 61
#define NR_KILL 62
#define NR_UNAME 63
#define NR_FCNTL 72
#define NR_FSYNC 74
#define NR_FTRUNCATE 77
#define NR_GETCWD 79
#define NR_CHDIR 80
#define NR_FCHDIR 81
#define NR_UMASK 95
#define NR_GETEUID 107
#define NR_GETEGID 108
#define NR_SETPGID 109
#define NR_GETPPID 110
#define NR_GETPGRP 111
#define NR_SETSID 112
#define NR_GETRESUID 118
#define NR_GETRESGID 120
#define NR_GETPGID 121
#define NR_GETSID 124
#define NR_RT_SIGPENDING 127
#define NR_SIGALTSTACK 131
#define NR_STATFS 137
#define NR_FSTATFS 138
#define NR_PRCTL 157
#define NR_ARCH_PRCTL 158
#define NR_CHROOT 161
#define NR_GETTID 186
#define NR_FUTEX 202
#define NR_GETDENTS64 217
#define NR_CLOCK_GETTIME 228
#define NR_CLOCK_GETRES 229
#define NR_EXIT_GROUP 231
#define NR_EPOLL_WAIT 232
#define NR_EPOLL_CTL 233
#define NR_TGKILL 234
#define NR_OPENAT 257
#define NR_MKDIRAT 258
#define NR_NEWFSTATAT 262
#define NR_UNLINKAT 263
#define NR_READLINKAT 267
#define NR_FACCESSAT 269
#define NR_PPOLL 271
#define NR_SET_ROBUST_LIST 273
#define NR_GET_ROBUST_LIST 274
#define NR_EPOLL_PWAIT 281
#define NR_TIMERFD_CREATE 283
#define NR_TIMERFD_SETTIME 286
#define NR_TIMERFD_GETTIME 287
#define NR_ACCEPT4 288
#define NR_SIGNALFD4 289
#define NR_EVENTFD2 290
#define NR_EPOLL_CREATE1 291
#define NR_DUP3 292
#define NR_PIPE2 293
#define NR_PRLIMIT64 302
#define NR_RENAMEAT2 316
#define NR_MEMFD_CREATE 319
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
#define NR_EVENTFD2 19
#define NR_EPOLL_CREATE1 20
#define NR_EPOLL_CTL 21
#define NR_EPOLL_PWAIT 22
#define NR_DUP 23
#define NR_DUP3 24
#define NR_FCNTL 25
#define NR_IOCTL 29
#define NR_MKDIRAT 34
#define NR_UNLINKAT 35
#define NR_STATFS 43
#define NR_FSTATFS 44
#define NR_FTRUNCATE 46
#define NR_FACCESSAT 48
#define NR_CHDIR 49
#define NR_FCHDIR 50
#define NR_CHROOT 51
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
#define NR_PPOLL 73
#define NR_SIGNALFD4 74
#define NR_READLINKAT 78
#define NR_NEWFSTATAT 79
#define NR_FSTAT 80
#define NR_FSYNC 82
#define NR_TIMERFD_CREATE 85
#define NR_TIMERFD_SETTIME 86
#define NR_TIMERFD_GETTIME 87
#define NR_EXIT 93
#define NR_EXIT_GROUP 94
#define NR_FUTEX 98
#define NR_SET_ROBUST_LIST 99
#define NR_GET_ROBUST_LIST 100
#define NR_CLOCK_GETTIME 113
#define NR_CLOCK_GETRES 114
#define NR_SCHED_YIELD 124
#define NR_KILL 129
#define NR_TGKILL 131
#define NR_SIGALTSTACK 132
#define NR_RT_SIGACTION 134
#define NR_RT_SIGPROCMASK 135
#define NR_RT_SIGPENDING 136
#define NR_RT_SIGRETURN 139
#define NR_GETRESUID 148
#define NR_GETRESGID 150
#define NR_SETPGID 154
#define NR_GETPGID 155
#define NR_GETSID 156
#define NR_SETSID 157
#define NR_UNAME 160
#define NR_UMASK 166
#define NR_PRCTL 167
#define NR_GETPID 172
#define NR_GETPPID 173
#define NR_GETEUID 175
#define NR_GETEGID 177
#define NR_GETTID 178
#define NR_SOCKET 198
#define NR_SOCKETPAIR 199
#define NR_BIND 200
#define NR_LISTEN 201
#define NR_ACCEPT 202
#define NR_CONNECT 203
#define NR_GETSOCKNAME 204
#define NR_GETPEERNAME 205
#define NR_SENDTO 206
#define NR_RECVFROM 207
#define NR_SETSOCKOPT 208
#define NR_GETSOCKOPT 209
#define NR_SHUTDOWN 210
#define NR_SENDMSG 211
#define NR_RECVMSG 212
#define NR_BRK 214
#define NR_MUNMAP 215
#define NR_MREMAP 216
#define NR_CLONE 220
#define NR_EXECVE 221
#define NR_MMAP 222
#define NR_MPROTECT 226
#define NR_ACCEPT4 242
#define NR_WAIT4 260
#define NR_PRLIMIT64 261
#define NR_RENAMEAT2 276
#define NR_MEMFD_CREATE 279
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

struct linux_statfs {
    int64_t f_type;
    int64_t f_bsize;
    uint64_t f_blocks;
    uint64_t f_bfree;
    uint64_t f_bavail;
    uint64_t f_files;
    uint64_t f_ffree;
    int32_t f_fsid[2];
    int64_t f_namelen;
    int64_t f_frsize;
    int64_t f_flags;
    int64_t f_spare[4];
};

static int cstrcontains(const char *hay, const char *needle) {
    if (!needle[0]) {
        return 1;
    }
    for (size_t i = 0; hay[i]; i++) {
        size_t j = 0;
        while (needle[j] && hay[i + j] == needle[j]) {
            j++;
        }
        if (!needle[j]) {
            return 1;
        }
    }
    return 0;
}

static long read_text_file(const char *path, char *buf, size_t cap) {
    long fd = sys4(NR_OPENAT, -100, (long)path, 02000000 /* O_RDONLY|O_CLOEXEC */, 0);
    if (fd < 0) {
        return fd;
    }
    long n = sys3(NR_READ, fd, (long)buf, (long)(cap - 1));
    (void)sys1(NR_CLOSE, fd);
    if (n >= 0) {
        buf[n] = '\0';
    }
    return n;
}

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

struct linux_kernel_sigaction {
    uint64_t sa_handler;
    uint64_t sa_flags;
    uint64_t sa_restorer;
    uint64_t sa_mask;
};

struct linux_stack_t {
    uint64_t ss_sp;
    int32_t ss_flags;
    uint32_t _pad;
    uint64_t ss_size;
};

struct linux_rlimit64 {
    uint64_t rlim_cur;
    uint64_t rlim_max;
};

#define LINUX_SIGUSR1 10
#define LINUX_SIGUSR2 12
#define LINUX_SIGCHLD 17
#define LINUX_SIG_IGN 1ULL
#define LINUX_SIG_BLOCK 0
#define LINUX_SIG_UNBLOCK 1
#define LINUX_SA_SIGINFO 0x00000004ULL
#define LINUX_SA_RESTORER 0x04000000ULL
#define LINUX_SA_ONSTACK 0x08000000ULL

static volatile int g_sig_hits = 0;
static volatile int g_sig_signo = 0;
static volatile int g_sig_si_signo = 0;
static volatile int g_sig_si_pid = 0;
static volatile uintptr_t g_sig_sp_sample = 0;

static void l2c_sig_handler(int signo, const void *siginfo, const void *ucontext) {
    volatile char marker = 0;
    const int32_t *si = (const int32_t *)siginfo;
    (void)ucontext;
    g_sig_signo = signo;
    if (si != NULL) {
        g_sig_si_signo = si[0];
        g_sig_si_pid = si[4];
    }
    g_sig_sp_sample = (uintptr_t)&marker;
    g_sig_hits++;
}

#if defined(__x86_64__)
__attribute__((naked)) static void l2c_sigrestorer(void) {
    __asm__ volatile(
        "mov $15, %%rax\n"
        "syscall\n"
        "ud2\n"
        ::: "memory"
    );
}

static long clone_thread_start(
    uint64_t flags,
    void *stack_top,
    int *ptid,
    int *ctid,
    void *tls,
    void (*fn)(void *),
    void *arg
) {
    uintptr_t *sp = (uintptr_t *)((uintptr_t)stack_top & ~(uintptr_t)0xf);
    *--sp = (uintptr_t)arg;
    *--sp = (uintptr_t)fn;
    long ret;
    register long r10 __asm__("r10") = (long)ctid;
    register long r8 __asm__("r8") = (long)tls;
    __asm__ volatile(
        "syscall\n"
        "test %%rax, %%rax\n"
        "jnz 1f\n"
        "pop %%rax\n"
        "pop %%rdi\n"
        "call *%%rax\n"
        "mov $60, %%rax\n"
        "xor %%rdi, %%rdi\n"
        "syscall\n"
        "ud2\n"
        "1:\n"
        : "=a"(ret)
        : "a"((long)NR_CLONE), "D"((long)flags), "S"((long)sp), "d"((long)ptid), "r"(r10), "r"(r8)
        : "rcx", "r11", "memory"
    );
    return ret;
}

static long vfork_exec_child(const char *path, char *const argv[], char *const envp[]) {
    long ret;
    register long r12 __asm__("r12") = (long)path;
    register long r13 __asm__("r13") = (long)argv;
    register long r14 __asm__("r14") = (long)envp;
    __asm__ volatile(
        "mov $58, %%rax\n"
        "syscall\n"
        "test %%rax, %%rax\n"
        "jnz 1f\n"
        "mov $59, %%rax\n"
        "mov %%r12, %%rdi\n"
        "mov %%r13, %%rsi\n"
        "mov %%r14, %%rdx\n"
        "syscall\n"
        "mov $231, %%rax\n"
        "mov $127, %%rdi\n"
        "syscall\n"
        "ud2\n"
        "1:\n"
        : "=a"(ret)
        : "r"(r12), "r"(r13), "r"(r14)
        : "rdi", "rsi", "rdx", "rcx", "r11", "memory"
    );
    return ret;
}

static uintptr_t read_current_tls(void) {
    uintptr_t fs = 0;
    (void)sys2(NR_ARCH_PRCTL, 0x1003 /* ARCH_GET_FS */, (long)&fs);
    return fs;
}
#elif defined(__aarch64__)
__attribute__((naked)) static void l2c_sigrestorer(void) {
    __asm__ volatile(
        "mov x8, #139\n"
        "svc #0\n"
        "brk #0\n"
        ::: "memory"
    );
}

static long clone_thread_start(
    uint64_t flags,
    void *stack_top,
    int *ptid,
    int *ctid,
    void *tls,
    void (*fn)(void *),
    void *arg
) {
    uintptr_t *sp = (uintptr_t *)((uintptr_t)stack_top & ~(uintptr_t)0xf);
    *--sp = (uintptr_t)arg;
    *--sp = (uintptr_t)fn;
    register long x8 __asm__("x8") = NR_CLONE;
    register long x0 __asm__("x0") = (long)flags;
    register long x1 __asm__("x1") = (long)sp;
    register long x2 __asm__("x2") = (long)ptid;
    register long x3 __asm__("x3") = (long)tls;
    register long x4 __asm__("x4") = (long)ctid;
    __asm__ volatile(
        "svc #0\n"
        "cbnz x0, 1f\n"
        "ldp x9, x0, [sp], #16\n"
        "blr x9\n"
        "mov x8, #93\n"
        "mov x0, #0\n"
        "svc #0\n"
        "brk #0\n"
        "1:\n"
        : "+r"(x0)
        : "r"(x8), "r"(x1), "r"(x2), "r"(x3), "r"(x4)
        : "x9", "x30", "memory"
    );
    return x0;
}

static long vfork_exec_child(const char *path, char *const argv[], char *const envp[]) {
    register long x19 __asm__("x19") = (long)path;
    register long x20 __asm__("x20") = (long)argv;
    register long x21 __asm__("x21") = (long)envp;
    register long x0 __asm__("x0") = (long)(0x4000 /* CLONE_VFORK */ | 0x0100 /* CLONE_VM */ | LINUX_SIGCHLD);
    register long x1 __asm__("x1") = 0;
    register long x2 __asm__("x2") = 0;
    register long x3 __asm__("x3") = 0;
    register long x4 __asm__("x4") = 0;
    register long x8 __asm__("x8") = NR_CLONE;
    __asm__ volatile(
        "svc #0\n"
        "cbnz x0, 1f\n"
        "mov x0, x19\n"
        "mov x1, x20\n"
        "mov x2, x21\n"
        "mov x8, #221\n"
        "svc #0\n"
        "mov x0, #127\n"
        "mov x8, #94\n"
        "svc #0\n"
        "brk #0\n"
        "1:\n"
        : "+r"(x0)
        : "r"(x1), "r"(x2), "r"(x3), "r"(x4), "r"(x8), "r"(x19), "r"(x20), "r"(x21)
        : "memory"
    );
    return x0;
}

static uintptr_t read_current_tls(void) {
    uintptr_t val = 0;
    __asm__ volatile("mrs %0, tpidr_el0" : "=r"(val));
    return val;
}
#endif

struct thread_test_ctx {
    long parent_pid;
    long parent_tid;
    uintptr_t expected_tls;
    long pre_brk;
    volatile int ran;
    volatile long observed_pid;
    volatile long observed_tid;
    volatile uintptr_t observed_tls;
    volatile long post_brk;
};

static void l2c_worker_thread(void *raw) {
    struct thread_test_ctx *ctx = (struct thread_test_ctx *)raw;
    ctx->observed_pid = sys1(NR_GETPID, 0);
    ctx->observed_tid = sys1(NR_GETTID, 0);
    ctx->observed_tls = read_current_tls();
    /* Grow the shared CLONE_VM program break by one page from the worker thread. */
    ctx->post_brk = sys1(NR_BRK, ctx->pre_brk + 4096);
    ctx->ran = 1;
}

static void run_exec_child_mode(uintptr_t *sp) {
    uintptr_t argc = sp[0];
    const char **argv = (const char **)(sp + 1);
    const char **envp = argv + argc + 1;
    if (argc != 3 || !cstreq(argv[1], "--exec-child") || !cstreq(argv[2], "from-vfork")) {
        fail(201, "execve child unexpected argv");
    }
    int found_env = 0;
    size_t env_count = 0;
    while (envp[env_count] != NULL) {
        if (cstreq(envp[env_count], "FERRIC_EXEC_ENV=passed")) {
            found_env = 1;
        }
        env_count++;
    }
    if (!found_env) {
        fail(202, "execve child missing FERRIC_EXEC_ENV=passed");
    }
    uintptr_t *auxv = (uintptr_t *)(envp + env_count + 1);
    uintptr_t pagesz = 0;
    uintptr_t rand_ptr = 0;
    for (size_t i = 0; auxv[i] != 0; i += 2) {
        if (auxv[i] == 6) {
            pagesz = auxv[i + 1];
        } else if (auxv[i] == 25) {
            rand_ptr = auxv[i + 1];
        }
    }
    if (pagesz != 4096 || rand_ptr == 0) {
        fail(203, "execve child auxv missing AT_PAGESZ or AT_RANDOM");
    }
    /* fd 7 was marked FD_CLOEXEC and must be closed; fd 8 must survive with "keep". */
    if (sys3(NR_FCNTL, 7, 1 /* F_GETFD */, 0) != -9 /* -EBADF */) {
        fail(204, "execve child FD_CLOEXEC fd 7 was not closed");
    }
    char keep_buf[8] = {0};
    if (sys3(NR_READ, 8, (long)keep_buf, 4) != 4 || !cstreq(keep_buf, "keep")) {
        fail(205, "execve child inherited fd 8 content mismatch");
    }
    /* SIG_IGN on SIGUSR2 must survive execve without killing the child. */
    long mypid = sys1(NR_GETPID, 0);
    if (sys2(NR_KILL, mypid, LINUX_SIGUSR2) != 0) {
        fail(206, "execve child kill(self, SIGUSR2) failed");
    }
    sys1(NR_EXIT_GROUP, 77);
    for (;;) {}
}

void guest_main(uintptr_t *sp) {
    if (((uintptr_t)sp & 0xf) != 0) {
        fail(1, "initial sp not 16-byte aligned");
    }

    uintptr_t argc = sp[0];
    const char **argv = (const char **)(sp + 1);
    if (argc == 3 && cstreq(argv[1], "--exec-child")) {
        run_exec_child_mode(sp);
    }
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

    /* --- Phase L2c: process metadata, prlimit64, prctl, ioctl, robust_list --- */
    long ppid = sys1(NR_GETPPID, 0);
    long pgid = sys1(NR_GETPGID, 0);
    long sid = sys1(NR_GETSID, 0);
    if (ppid <= 0 || pgid <= 0 || sid <= 0) {
        fail(132, "getppid/getpgid/getsid returned non-positive id");
    }
    uint32_t ruid = 0xffffffffU, euid = 0xffffffffU, suid = 0xffffffffU;
    uint32_t rgid = 0xffffffffU, egid = 0xffffffffU, sgid = 0xffffffffU;
    if (sys3(NR_GETRESUID, (long)&ruid, (long)&euid, (long)&suid) != 0 ||
        sys3(NR_GETRESGID, (long)&rgid, (long)&egid, (long)&sgid) != 0) {
        fail(133, "getresuid/getresgid failed");
    }
    if ((long)euid != sys1(NR_GETEUID, 0) || (long)egid != sys1(NR_GETEGID, 0)) {
        fail(134, "getresuid/getresgid mismatch with geteuid/getegid");
    }

    struct linux_rlimit64 lim = {0, 0};
    if (sys4(NR_PRLIMIT64, 0, 7 /* RLIMIT_NOFILE */, 0, (long)&lim) != 0 ||
        lim.rlim_cur > lim.rlim_max) {
        fail(135, "prlimit64(RLIMIT_NOFILE) failed");
    }
    struct linux_rlimit64 bad_lim = {100, 50};
    if (sys4(NR_PRLIMIT64, 0, 7, (long)&bad_lim, 0) != -22 /* -EINVAL */) {
        fail(136, "prlimit64 cur>max did not return -EINVAL");
    }

    if (sys5(NR_PRCTL, 15 /* PR_SET_NAME */, (long)"l2c-guest", 0, 0, 0) != 0) {
        fail(137, "prctl(PR_SET_NAME) failed");
    }
    char comm[16] = {0};
    if (sys5(NR_PRCTL, 16 /* PR_GET_NAME */, (long)comm, 0, 0, 0) != 0 ||
        !cstreq(comm, "l2c-guest")) {
        fail(138, "prctl(PR_GET_NAME) mismatch");
    }
    if (sys5(NR_PRCTL, 39 /* PR_GET_NO_NEW_PRIVS */, 0, 0, 0, 0) != 0 ||
        sys5(NR_PRCTL, 38 /* PR_SET_NO_NEW_PRIVS */, 1, 0, 0, 0) != 0 ||
        sys5(NR_PRCTL, 39 /* PR_GET_NO_NEW_PRIVS */, 0, 0, 0, 0) != 1) {
        fail(139, "prctl(NO_NEW_PRIVS) failed");
    }

    int ioctl_pipe[2] = {-1, -1};
    if (sys2(NR_PIPE2, (long)ioctl_pipe, 0) != 0) {
        fail(140, "pipe2 for ioctl test failed");
    }
    if (sys3(NR_IOCTL, ioctl_pipe[0], 0x5451 /* FIOCLEX */, 0) != 0 ||
        sys3(NR_FCNTL, ioctl_pipe[0], 1 /* F_GETFD */, 0) != 1 ||
        sys3(NR_IOCTL, ioctl_pipe[0], 0x5450 /* FIONCLEX */, 0) != 0 ||
        sys3(NR_FCNTL, ioctl_pipe[0], 1 /* F_GETFD */, 0) != 0) {
        fail(141, "ioctl FIOCLEX/FIONCLEX failed");
    }
    int one = 1;
    if (sys3(NR_IOCTL, ioctl_pipe[0], 0x5421 /* FIONBIO */, (long)&one) != 0 ||
        (sys3(NR_FCNTL, ioctl_pipe[0], 3 /* F_GETFL */, 0) & 04000 /* O_NONBLOCK */) == 0) {
        fail(142, "ioctl FIONBIO failed");
    }
    if (sys3(NR_IOCTL, ioctl_pipe[0], 0x5401 /* TCGETS */, 0) != -25 /* -ENOTTY */) {
        fail(143, "ioctl TCGETS on pipe did not return -ENOTTY");
    }
    (void)sys1(NR_CLOSE, ioctl_pipe[0]);
    (void)sys1(NR_CLOSE, ioctl_pipe[1]);

    uintptr_t dummy_robust[3] = {0, 0, 0};
    uintptr_t got_head = 0;
    size_t got_len = 0;
    if (sys2(NR_SET_ROBUST_LIST, (long)dummy_robust, 24) != 0 ||
        sys3(NR_GET_ROBUST_LIST, 0, (long)&got_head, (long)&got_len) != 0 ||
        got_head != (uintptr_t)dummy_robust || got_len != 24) {
        fail(144, "set_robust_list/get_robust_list round-trip failed");
    }
    if (sys2(NR_SET_ROBUST_LIST, (long)dummy_robust, 8) != -22 /* -EINVAL */) {
        fail(145, "set_robust_list invalid len did not return -EINVAL");
    }

    /* --- Phase L2c: Linux signals, sigaltstack, sigprocmask, rt_sigreturn --- */
    long alt_base = sys6(NR_MMAP, 0, 16384, 0x3 /* RW */, 0x22 /* PRIVATE|ANON */, -1, 0);
    if (alt_base < 0) {
        fail(146, "mmap sigaltstack failed");
    }
    struct linux_stack_t ss = {(uint64_t)alt_base, 0, 0, 16384};
    struct linux_stack_t old_ss = {0, 0, 0, 0};
    if (sys2(NR_SIGALTSTACK, (long)&ss, (long)&old_ss) != 0 || (old_ss.ss_flags & 2 /* SS_DISABLE */) == 0) {
        fail(147, "sigaltstack install failed");
    }
    struct linux_kernel_sigaction sa = {
        (uint64_t)(uintptr_t)&l2c_sig_handler,
        LINUX_SA_SIGINFO | LINUX_SA_RESTORER | LINUX_SA_ONSTACK,
        (uint64_t)(uintptr_t)&l2c_sigrestorer,
        0,
    };
    if (sys4(NR_RT_SIGACTION, LINUX_SIGUSR1, (long)&sa, 0, 8) != 0) {
        fail(148, "rt_sigaction(SIGUSR1) failed");
    }
    uint64_t mask_usr1 = 1ULL << (LINUX_SIGUSR1 - 1);
    uint64_t prev_mask = 0;
    if (sys4(NR_RT_SIGPROCMASK, LINUX_SIG_BLOCK, (long)&mask_usr1, (long)&prev_mask, 8) != 0) {
        fail(149, "rt_sigprocmask(SIG_BLOCK) failed");
    }
    long self_pid = sys1(NR_GETPID, 0);
    long self_tid = sys1(NR_GETTID, 0);
    if (sys2(NR_KILL, self_pid, LINUX_SIGUSR1) != 0) {
        fail(150, "kill(self, SIGUSR1) while blocked failed");
    }
    uint64_t pending_mask = 0;
    if (g_sig_hits != 0 ||
        sys2(NR_RT_SIGPENDING, (long)&pending_mask, 8) != 0 ||
        (pending_mask & mask_usr1) == 0) {
        fail(151, "blocked SIGUSR1 not reported in rt_sigpending");
    }
    if (sys4(NR_RT_SIGPROCMASK, LINUX_SIG_UNBLOCK, (long)&mask_usr1, 0, 8) != 0) {
        fail(152, "rt_sigprocmask(SIG_UNBLOCK) failed");
    }
    if (g_sig_hits != 1 || g_sig_signo != LINUX_SIGUSR1 ||
        g_sig_si_signo != LINUX_SIGUSR1 || g_sig_si_pid != (int)self_pid) {
        fail(153, "SIGUSR1 handler delivery or siginfo mismatch");
    }
    if (g_sig_sp_sample < (uintptr_t)alt_base ||
        g_sig_sp_sample >= (uintptr_t)alt_base + 16384) {
        fail(154, "SA_ONSTACK handler did not execute on sigaltstack");
    }
    if (sys3(NR_TGKILL, self_pid, self_tid, LINUX_SIGUSR1) != 0 || g_sig_hits != 2) {
        fail(155, "tgkill(self, tid, SIGUSR1) delivery failed");
    }
    (void)sys2(NR_MUNMAP, alt_base, 16384);

    /* --- Phase L2c: fork (CoW) + wait4 exit code & fatal signal status --- */
    volatile uint32_t cow_val = 0x11223344U;
    long fpid = sys5(NR_CLONE, LINUX_SIGCHLD, 0, 0, 0, 0);
    if (fpid < 0) {
        fail(156, "clone(SIGCHLD) fork failed");
    }
    if (fpid == 0) {
        cow_val = 0x55667788U;
        if (sys1(NR_GETPID, 0) == self_pid || sys1(NR_GETPPID, 0) != self_pid) {
            sys1(NR_EXIT_GROUP, 99);
        }
        sys1(NR_EXIT_GROUP, 53);
        for (;;) {}
    }
    int wstatus = 0;
    long wpid = sys4(NR_WAIT4, fpid, (long)&wstatus, 0, 0);
    if (wpid != fpid || (wstatus & 0x7f) != 0 || ((wstatus >> 8) & 0xff) != 53) {
        fail(157, "wait4 after fork returned wrong pid or exit status");
    }
    if (cow_val != 0x11223344U) {
        fail(158, "fork child mutated parent CoW memory");
    }

    /* Fork a second child and kill it with SIGUSR2 -> wait4 must report WIFSIGNALED */
    long kpid = sys5(NR_CLONE, LINUX_SIGCHLD, 0, 0, 0, 0);
    if (kpid < 0) {
        fail(159, "second fork failed");
    }
    if (kpid == 0) {
        for (;;) {
            (void)sys1(NR_SCHED_YIELD, 0);
        }
    }
    if (sys2(NR_KILL, kpid, LINUX_SIGUSR2) != 0) {
        fail(160, "kill(child, SIGUSR2) failed");
    }
    wstatus = 0;
    wpid = sys4(NR_WAIT4, kpid, (long)&wstatus, 0, 0);
    if (wpid != kpid || (wstatus & 0x7f) != LINUX_SIGUSR2) {
        fail(161, "wait4 after SIGUSR2 did not report signal termination");
    }

    /* --- Phase L2c: clone worker thread + TLS + CHILD_CLEARTID futex join --- */
    long thr_stack = sys6(NR_MMAP, 0, 65536, 0x3 /* RW */, 0x22 /* PRIVATE|ANON */, -1, 0);
    if (thr_stack < 0) {
        fail(162, "mmap thread stack failed");
    }
    uint64_t thr_tls_buf[4] = {0xCAFEBABE12345678ULL, 0, 0, 0};
    long pre_thr_brk = sys1(NR_BRK, 0);
    struct thread_test_ctx tctx = {self_pid, self_tid, (uintptr_t)thr_tls_buf, pre_thr_brk, 0, 0, 0, 0, 0};
    volatile int ptid = 0;
    volatile int ctid = 0;
    uint64_t thr_flags = 0x00000100ULL /* CLONE_VM */
        | 0x00000200ULL /* CLONE_FS */
        | 0x00000400ULL /* CLONE_FILES */
        | 0x00000800ULL /* CLONE_SIGHAND */
        | 0x00010000ULL /* CLONE_THREAD */
        | 0x00080000ULL /* CLONE_SETTLS */
        | 0x00100000ULL /* CLONE_PARENT_SETTID */
        | 0x00200000ULL /* CLONE_CHILD_CLEARTID */
        | 0x01000000ULL /* CLONE_CHILD_SETTID */;
    long ttid = clone_thread_start(
        thr_flags,
        (void *)((uintptr_t)thr_stack + 65536),
        (int *)&ptid,
        (int *)&ctid,
        (void *)thr_tls_buf,
        &l2c_worker_thread,
        &tctx
    );
    if (ttid <= 0 || ptid != (int)ttid) {
        fail(163, "clone thread creation or PARENT_SETTID failed");
    }
    while (ctid != 0) {
        int cur = ctid;
        if (cur == 0) {
            break;
        }
        (void)sys6(NR_FUTEX, (long)&ctid, 0 /* FUTEX_WAIT */, cur, 0, 0, 0);
    }
    if (!tctx.ran || tctx.observed_pid != self_pid || tctx.observed_tid != ttid ||
        tctx.observed_tls != (uintptr_t)thr_tls_buf) {
        fail(164, "clone worker thread pid/tid/tls/execution mismatch");
    }
    if (tctx.post_brk != pre_thr_brk + 4096 || sys1(NR_BRK, 0) != pre_thr_brk + 4096) {
        fail(171, "CLONE_VM worker thread brk growth was not shared with parent");
    }
    (void)sys2(NR_MUNMAP, thr_stack, 65536);

    /* --- Phase L2c: SIGSTOP/SIGCONT job control & process-group kill(-pgid) --- */
    long spid = sys5(NR_CLONE, LINUX_SIGCHLD, 0, 0, 0, 0);
    if (spid < 0) {
        fail(172, "fork for SIGSTOP/SIGCONT test failed");
    }
    if (spid == 0) {
        /* Place child into its own process group so kill(-spid, ...) targets it cleanly. */
        if (sys2(NR_SETPGID, 0, 0) != 0) {
            sys1(NR_EXIT_GROUP, 98);
        }
        for (;;) {
            (void)sys1(NR_SCHED_YIELD, 0);
        }
    }
    /* Wait briefly for child setpgid, then stop, wait4(WUNTRACED), resume, and kill(-pgid). */
    for (int i = 0; i < 64 && sys1(NR_GETPGID, spid) != spid; i++) {
        (void)sys1(NR_SCHED_YIELD, 0);
    }
    if (sys2(NR_KILL, spid, 19 /* SIGSTOP */) != 0) {
        fail(173, "kill(child, SIGSTOP) failed");
    }
    wstatus = 0;
    wpid = sys4(NR_WAIT4, spid, (long)&wstatus, 2 /* WUNTRACED */, 0);
    if (wpid != spid || (wstatus & 0xff) != 0x7f || ((wstatus >> 8) & 0xff) != 19) {
        fail(174, "wait4(WUNTRACED) after SIGSTOP did not report stopped status");
    }
    if (sys2(NR_KILL, spid, 18 /* SIGCONT */) != 0) {
        fail(175, "kill(child, SIGCONT) failed");
    }
    wstatus = 0;
    wpid = sys4(NR_WAIT4, spid, (long)&wstatus, 8 /* WCONTINUED */, 0);
    if (wpid != spid || wstatus != 0xffff) {
        fail(176, "wait4(WCONTINUED) after SIGCONT did not report continued status");
    }
    if (sys2(NR_KILL, spid, 20 /* SIGTSTP */) != 0) {
        fail(179, "kill(child, SIGTSTP) failed");
    }
    wstatus = 0;
    wpid = sys4(NR_WAIT4, spid, (long)&wstatus, 2 /* WUNTRACED */, 0);
    if (wpid != spid || (wstatus & 0xff) != 0x7f || ((wstatus >> 8) & 0xff) != 20) {
        fail(180, "wait4(WUNTRACED) after SIGTSTP did not report WSTOPSIG=SIGTSTP");
    }
    if (sys3(NR_TGKILL, spid, spid, 18 /* SIGCONT */) != 0) {
        fail(181, "tgkill(child, child, SIGCONT) after SIGTSTP failed");
    }
    wstatus = 0;
    wpid = sys4(NR_WAIT4, spid, (long)&wstatus, 8 /* WCONTINUED */, 0);
    if (wpid != spid || wstatus != 0xffff) {
        fail(182, "wait4(WCONTINUED) after SIGTSTP+tgkill(SIGCONT) did not report continued status");
    }
    if (sys2(NR_KILL, -spid, 15 /* SIGTERM */) != 0) {
        fail(177, "kill(-pgid, SIGTERM) to Linux process group failed");
    }
    wstatus = 0;
    wpid = sys4(NR_WAIT4, spid, (long)&wstatus, 0, 0);
    if (wpid != spid || (wstatus & 0x7f) != 15) {
        fail(178, "wait4 after kill(-pgid, SIGTERM) did not report SIGTERM");
    }

    /* Thread-directed SIGCONT must discard pending stop signals (SIGTSTP) */
    uint64_t tstp_mask = 1ULL << (20 - 1);
    uint64_t old_mask_tstp = 0;
    if (sys4(NR_RT_SIGPROCMASK, 0 /* SIG_BLOCK */, (long)&tstp_mask, (long)&old_mask_tstp, 8) != 0) {
        fail(183, "rt_sigprocmask(SIG_BLOCK, SIGTSTP) failed");
    }
    if (sys2(NR_KILL, self_pid, 20 /* SIGTSTP */) != 0) {
        fail(184, "kill(self, SIGTSTP) while blocked failed");
    }
    uint64_t pend_tstp = 0;
    if (sys2(NR_RT_SIGPENDING, (long)&pend_tstp, 8) != 0 || (pend_tstp & tstp_mask) == 0) {
        fail(185, "rt_sigpending did not observe blocked SIGTSTP");
    }
    if (sys3(NR_TGKILL, self_pid, self_tid, 18 /* SIGCONT */) != 0) {
        fail(186, "tgkill(self, self, SIGCONT) failed");
    }
    pend_tstp = 0;
    if (sys2(NR_RT_SIGPENDING, (long)&pend_tstp, 8) != 0 || (pend_tstp & tstp_mask) != 0) {
        fail(187, "tgkill(SIGCONT) did not discard pending SIGTSTP");
    }
    if (sys4(NR_RT_SIGPROCMASK, 2 /* SIG_SETMASK */, (long)&old_mask_tstp, 0, 8) != 0) {
        fail(188, "rt_sigprocmask restore after SIGTSTP test failed");
    }

    /* --- Phase L2c: vfork + Linux-to-Linux execve + FD_CLOEXEC + SIG_IGN --- */
    int ep[2] = {-1, -1};
    if (sys2(NR_PIPE2, (long)ep, 0) != 0) {
        fail(165, "pipe2 for execve test failed");
    }
    if (sys3(NR_WRITE, ep[1], (long)"keep", 4) != 4) {
        fail(166, "write to execve pipe failed");
    }
    if (sys3(NR_DUP3, ep[0], 7, 02000000 /* O_CLOEXEC */) != 7 ||
        sys3(NR_DUP3, ep[0], 8, 0) != 8) {
        fail(167, "dup3 to fd 7/8 for execve test failed");
    }
    (void)sys1(NR_CLOSE, ep[0]);
    (void)sys1(NR_CLOSE, ep[1]);

    /* Set SIGUSR2 = SIG_IGN so the exec'd child verifies SIG_IGN preservation */
    struct linux_kernel_sigaction ign_act = {LINUX_SIG_IGN, 0, 0, 0};
    if (sys4(NR_RT_SIGACTION, LINUX_SIGUSR2, (long)&ign_act, 0, 8) != 0) {
        fail(168, "rt_sigaction(SIGUSR2, SIG_IGN) failed");
    }

    char *exec_argv[4] = {
        "/usr/lib/ferric-linux-abi-guest",
        "--exec-child",
        "from-vfork",
        NULL,
    };
    char *exec_envp[2] = {
        "FERRIC_EXEC_ENV=passed",
        NULL,
    };
    long vpid = vfork_exec_child("/usr/lib/ferric-linux-abi-guest", exec_argv, exec_envp);
    if (vpid <= 0) {
        fail(169, "vfork_exec_child failed");
    }
    wstatus = 0;
    wpid = sys4(NR_WAIT4, vpid, (long)&wstatus, 0, 0);
    if (wpid != vpid || (wstatus & 0x7f) != 0 || ((wstatus >> 8) & 0xff) != 77) {
        fail(170, "wait4 after vfork+execve did not return exit code 77");
    }
    (void)sys1(NR_CLOSE, 7);
    (void)sys1(NR_CLOSE, 8);

    /* --- Phase L3: /proc (procfsd), /sys (sysfsd), /dev (devfsd), statfs, chroot, PT_INTERP --- */
    char l3buf[4096];
    if (read_text_file("/proc/meminfo", l3buf, sizeof(l3buf)) <= 0 ||
        !cstrcontains(l3buf, "MemTotal:") || !cstrcontains(l3buf, "MemFree:")) {
        fail(190, "read /proc/meminfo failed or malformed");
    }
    if (read_text_file("/proc/cpuinfo", l3buf, sizeof(l3buf)) <= 0 ||
        !cstrcontains(l3buf, "processor")) {
        fail(191, "read /proc/cpuinfo failed or malformed");
    }
    if (read_text_file("/proc/uptime", l3buf, sizeof(l3buf)) <= 0) {
        fail(192, "read /proc/uptime failed");
    }
    if (read_text_file("/proc/version", l3buf, sizeof(l3buf)) <= 0 ||
        !cstrcontains(l3buf, "Linux version 6.12.0-ferric")) {
        fail(193, "read /proc/version failed or malformed");
    }
    if (read_text_file("/proc/mounts", l3buf, sizeof(l3buf)) <= 0 ||
        !cstrcontains(l3buf, "proc /proc proc")) {
        fail(194, "read /proc/mounts failed or malformed");
    }
    if (read_text_file("/proc/stat", l3buf, sizeof(l3buf)) <= 0 ||
        !cstrcontains(l3buf, "ctxt ")) {
        fail(195, "read /proc/stat failed or malformed");
    }

    /* /proc/self symlink, /proc/self/{status,maps,exe,cwd,fd} */
    char linkbuf[256];
    long rlen = sys4(NR_READLINKAT, -100, (long)"/proc/self", (long)linkbuf, sizeof(linkbuf) - 1);
    if (rlen <= 0) {
        fail(196, "readlinkat /proc/self failed");
    }
    linkbuf[rlen] = '\0';
    if (read_text_file("/proc/self/status", l3buf, sizeof(l3buf)) <= 0 ||
        !cstrcontains(l3buf, "Tgid:\t")) {
        fail(197, "read /proc/self/status failed or malformed");
    }
    if (read_text_file("/proc/self/maps", l3buf, sizeof(l3buf)) <= 0 ||
        !cstrcontains(l3buf, "-")) {
        fail(198, "read /proc/self/maps failed or malformed");
    }
    rlen = sys4(NR_READLINKAT, -100, (long)"/proc/self/exe", (long)linkbuf, sizeof(linkbuf) - 1);
    if (rlen <= 0) {
        fail(199, "readlinkat /proc/self/exe failed");
    }
    linkbuf[rlen] = '\0';
    if (!cstrcontains(linkbuf, "ferric-linux-abi-guest")) {
        fail(200, "readlinkat /proc/self/exe did not contain guest name");
    }
    /* Follow a virtual cross-scheme symlink (/proc/self/exe) via openat (not just readlink) */
    {
        long exe_fd = sys4(NR_OPENAT, -100, (long)"/proc/self/exe", 02000000 /* O_RDONLY|O_CLOEXEC */, 0);
        if (exe_fd < 0) {
            fail(200, "openat /proc/self/exe (virtual symlink follow) failed");
        }
        uint8_t elf_hdr[4] = {0};
        if (sys3(NR_READ, exe_fd, (long)elf_hdr, 4) != 4 ||
            elf_hdr[0] != 0x7f || elf_hdr[1] != 'E' || elf_hdr[2] != 'L' || elf_hdr[3] != 'F') {
            fail(200, "read from followed /proc/self/exe did not start with ELF magic");
        }
        (void)sys1(NR_CLOSE, exe_fd);
    }

    /* /proc/thread-self readlink and status */
    rlen = sys4(NR_READLINKAT, -100, (long)"/proc/thread-self", (long)linkbuf, sizeof(linkbuf) - 1);
    if (rlen <= 0) {
        fail(201, "readlinkat /proc/thread-self failed");
    }
    linkbuf[rlen] = '\0';
    if (!cstrcontains(linkbuf, "/task/")) {
        fail(201, "readlinkat /proc/thread-self did not contain /task/");
    }
    if (read_text_file("/proc/thread-self/status", l3buf, sizeof(l3buf)) <= 0 ||
        !cstrcontains(l3buf, "Tgid:\t")) {
        fail(201, "read /proc/thread-self/status failed");
    }

    rlen = sys4(NR_READLINKAT, -100, (long)"/proc/self/cwd", (long)linkbuf, sizeof(linkbuf) - 1);
    if (rlen <= 0) {
        fail(201, "readlinkat /proc/self/cwd failed");
    }
    linkbuf[rlen] = '\0';
    if (linkbuf[0] != '/') {
        fail(202, "readlinkat /proc/self/cwd was not absolute");
    }

    /* Reopen a pipe via /proc/self/fd/<n> */
    int pfd_l3[2] = {-1, -1};
    if (sys2(NR_PIPE2, (long)pfd_l3, 02000000 /* O_CLOEXEC */) != 0) {
        fail(203, "pipe2 for /proc/self/fd test failed");
    }
    if (sys3(NR_WRITE, pfd_l3[1], (long)"pfd", 3) != 3) {
        fail(204, "write to /proc/self/fd pipe failed");
    }
    char pfd_path[64];
    {
        const char *pfx = "/proc/self/fd/";
        size_t pos = 0;
        while (pfx[pos]) {
            pfd_path[pos] = pfx[pos];
            pos++;
        }
        int v = pfd_l3[0];
        char digits[16];
        size_t d = 0;
        if (v == 0) {
            digits[d++] = '0';
        } else {
            while (v > 0 && d < sizeof(digits)) {
                digits[d++] = (char)('0' + (v % 10));
                v /= 10;
            }
        }
        while (d > 0) {
            pfd_path[pos++] = digits[--d];
        }
        pfd_path[pos] = '\0';
    }
    long reopened_fd = sys4(NR_OPENAT, -100, (long)pfd_path, 02000000 /* O_RDONLY|O_CLOEXEC */, 0);
    if (reopened_fd < 0) {
        fail(205, "openat /proc/self/fd/<pipe> failed");
    }
    char pfd_read[8] = {0};
    if (sys3(NR_READ, reopened_fd, (long)pfd_read, 3) != 3 || !cstreq(pfd_read, "pfd")) {
        fail(206, "read from reopened /proc/self/fd/<pipe> mismatch");
    }
    (void)sys1(NR_CLOSE, reopened_fd);
    (void)sys1(NR_CLOSE, pfd_l3[0]);
    (void)sys1(NR_CLOSE, pfd_l3[1]);

    /* Reopening a regular file via /proc/self/fd/<n> creates an independent cursor */
    {
        (void)sys3(NR_UNLINKAT, -100, (long)"/tmp/ferric-l3-reopen", 0);
        long rf = sys4(NR_OPENAT, -100, (long)"/tmp/ferric-l3-reopen", 2 | 0100 | 01000 | 02000000, 0600);
        if (rf < 0 || sys3(NR_WRITE, rf, (long)"hello", 5) != 5) {
            fail(206, "setup /tmp/ferric-l3-reopen failed");
        }
        /* Cursor on `rf` is now at EOF (5). Reopen via /proc/self/fd/<rf>. */
        char rf_path[64];
        const char *pfx = "/proc/self/fd/";
        size_t pos = 0;
        while (pfx[pos]) {
            rf_path[pos] = pfx[pos];
            pos++;
        }
        int v = (int)rf;
        char digits[16];
        size_t d = 0;
        if (v == 0) {
            digits[d++] = '0';
        } else {
            while (v > 0 && d < sizeof(digits)) {
                digits[d++] = (char)('0' + (v % 10));
                v /= 10;
            }
        }
        while (d > 0) {
            rf_path[pos++] = digits[--d];
        }
        rf_path[pos] = '\0';
        long rf2 = sys4(NR_OPENAT, -100, (long)rf_path, 02000000 /* O_RDONLY|O_CLOEXEC */, 0);
        if (rf2 < 0) {
            fail(206, "reopen regular file via /proc/self/fd/<n> failed");
        }
        char rbuf2[8] = {0};
        if (sys3(NR_READ, rf2, (long)rbuf2, 5) != 5 || !cstreq(rbuf2, "hello")) {
            fail(206, "reopened /proc/self/fd regular file shared EOF cursor");
        }
        /* Reopen a ramfs directory (/tmp) via /proc/self/fd/<n> using plain O_RDONLY */
        long td = sys4(NR_OPENAT, -100, (long)"/tmp", LINUX_O_DIRECTORY | 02000000, 0);
        if (td < 0) {
            fail(206, "openat /tmp directory failed");
        }
        char td_path[64];
        {
            const char *pfx = "/proc/self/fd/";
            size_t pos = 0;
            while (pfx[pos]) {
                td_path[pos] = pfx[pos];
                pos++;
            }
            int v = (int)td;
            char digits[16];
            size_t d = 0;
            while (v > 0 && d < sizeof(digits)) {
                digits[d++] = (char)('0' + (v % 10));
                v /= 10;
            }
            while (d > 0) {
                td_path[pos++] = digits[--d];
            }
            td_path[pos] = '\0';
        }
        long td2 = sys4(NR_OPENAT, -100, (long)td_path, 02000000 /* plain O_RDONLY|O_CLOEXEC */, 0);
        if (td2 < 0) {
            fail(206, "reopen /tmp dir via /proc/self/fd with plain O_RDONLY failed");
        }
        (void)sys1(NR_CLOSE, td2);
        (void)sys1(NR_CLOSE, td);

        (void)sys1(NR_CLOSE, rf2);
        (void)sys1(NR_CLOSE, rf);
        (void)sys3(NR_UNLINKAT, -100, (long)"/tmp/ferric-l3-reopen", 0);
    }

    /* /sys (sysfsd) CPU topology, PCI bus, DRM/input classes */
    if (read_text_file("/sys/devices/system/cpu/online", l3buf, sizeof(l3buf)) <= 0 ||
        l3buf[0] != '0') {
        fail(207, "read /sys/devices/system/cpu/online failed");
    }
    if (read_text_file("/sys/devices/system/cpu/cpu0/online", l3buf, sizeof(l3buf)) <= 0 ||
        l3buf[0] != '1') {
        fail(208, "read /sys/devices/system/cpu/cpu0/online failed");
    }
    long pci_fd = sys4(NR_OPENAT, -100, (long)"/sys/bus/pci/devices", LINUX_O_DIRECTORY | 02000000, 0);
    if (pci_fd < 0) {
        fail(209, "openat /sys/bus/pci/devices failed");
    }
    if (sys3(NR_GETDENTS64, pci_fd, (long)l3buf, 512) < 0) {
        fail(210, "getdents64 /sys/bus/pci/devices failed");
    }
    (void)sys1(NR_CLOSE, pci_fd);
    long drm_dir = sys4(NR_OPENAT, -100, (long)"/sys/class/drm", LINUX_O_DIRECTORY | 02000000, 0);
    if (drm_dir < 0) {
        fail(211, "openat /sys/class/drm failed");
    }
    (void)sys1(NR_CLOSE, drm_dir);

    /* /dev (devfsd): /dev/full, /dev/shm create/write/truncate/unlink, /dev listing */
    long dev_dir = sys4(NR_OPENAT, -100, (long)"/dev", LINUX_O_DIRECTORY | 02000000, 0);
    if (dev_dir < 0 || sys3(NR_GETDENTS64, dev_dir, (long)l3buf, 1024) <= 0) {
        fail(212, "openat/getdents64 /dev failed");
    }
    (void)sys1(NR_CLOSE, dev_dir);

    long full_fd = sys4(NR_OPENAT, -100, (long)"/dev/full", 2 | 02000000 /* O_RDWR|O_CLOEXEC */, 0);
    if (full_fd < 0) {
        fail(213, "openat /dev/full failed");
    }
    uint8_t full_rd[8] = {0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff};
    if (sys3(NR_READ, full_fd, (long)full_rd, 8) != 8 || full_rd[0] != 0 || full_rd[7] != 0) {
        fail(214, "read /dev/full did not return zero bytes");
    }
    if (sys3(NR_WRITE, full_fd, (long)"x", 1) != -28 /* -ENOSPC */) {
        fail(215, "write /dev/full did not return -ENOSPC");
    }
    (void)sys1(NR_CLOSE, full_fd);

    (void)sys3(NR_UNLINKAT, -100, (long)"/dev/shm/ferric-l3-shm", 0);
    long shm_fd = sys4(
        NR_OPENAT,
        -100,
        (long)"/dev/shm/ferric-l3-shm",
        2 | 0100 | 0200 | 02000000 /* O_RDWR|O_CREAT|O_EXCL|O_CLOEXEC */,
        0600
    );
    if (shm_fd < 0) {
        fail(216, "openat /dev/shm/ferric-l3-shm failed");
    }
    if (sys3(NR_WRITE, shm_fd, (long)"shm-ok", 6) != 6) {
        fail(217, "write /dev/shm/ferric-l3-shm failed");
    }
    char shm_rb[8] = {0};
    if (sys4(NR_PREAD64, shm_fd, (long)shm_rb, 6, 0) != 6 || !cstreq(shm_rb, "shm-ok")) {
        fail(218, "pread64 /dev/shm/ferric-l3-shm mismatch");
    }
    if (sys2(NR_FTRUNCATE, shm_fd, 3) != 0) {
        fail(219, "ftruncate /dev/shm/ferric-l3-shm failed");
    }
    /* O_APPEND on /dev/shm must append at end (offset 3), not overwrite offset 0 */
    {
        long app_fd = sys4(
            NR_OPENAT,
            -100,
            (long)"/dev/shm/ferric-l3-shm",
            2 | 02000 | 02000000 /* O_RDWR|O_APPEND|O_CLOEXEC */,
            0
        );
        if (app_fd < 0 || sys3(NR_WRITE, app_fd, (long)"-app", 4) != 4) {
            fail(219, "O_APPEND write to /dev/shm/ferric-l3-shm failed");
        }
        char app_rb[16] = {0};
        if (sys4(NR_PREAD64, app_fd, (long)app_rb, 7, 0) != 7 || !cstreq(app_rb, "shm-app")) {
            fail(219, "O_APPEND on /dev/shm overwrote instead of appending");
        }
        (void)sys1(NR_CLOSE, app_fd);
    }
    /* MAP_SHARED on /dev/shm must share writes across two processes */
    {
        if (sys2(NR_FTRUNCATE, shm_fd, 4096) != 0) {
            fail(219, "ftruncate /dev/shm to 4096 for MAP_SHARED failed");
        }
        char *p_map = (char *)sys6(NR_MMAP, 0, 4096, 3 /* PROT_READ|PROT_WRITE */, 1 /* MAP_SHARED */, shm_fd, 0);
        if ((long)p_map < 0 && (long)p_map >= -4095) {
            fail(219, "mmap(MAP_SHARED) on /dev/shm failed");
        }
        p_map[0] = 'P';
        p_map[1] = '1';
        p_map[2] = '\0';
        long shm_pid = sys5(NR_CLONE, LINUX_SIGCHLD, 0, 0, 0, 0);
        if (shm_pid < 0) {
            fail(219, "fork for /dev/shm MAP_SHARED test failed");
        }
        if (shm_pid == 0) {
            /* Child accesses the INHERITED MAP_SHARED mapping directly after fork */
            if (p_map[0] != 'P' || p_map[1] != '1') {
                sys1(NR_EXIT_GROUP, 50);
            }
            p_map[2] = 'F';
            p_map[3] = 'K';
            /* Also verify a second independent open/mmap shares the same backing */
            long cfd = sys4(NR_OPENAT, -100, (long)"/dev/shm/ferric-l3-shm", 2 | 02000000, 0);
            if (cfd < 0) {
                sys1(NR_EXIT_GROUP, 51);
            }
            char *c_map = (char *)sys6(NR_MMAP, 0, 4096, 3, 1 /* MAP_SHARED */, cfd, 0);
            if ((long)c_map < 0 && (long)c_map >= -4095) {
                sys1(NR_EXIT_GROUP, 52);
            }
            if (c_map[0] != 'P' || c_map[1] != '1' || c_map[2] != 'F' || c_map[3] != 'K') {
                sys1(NR_EXIT_GROUP, 53);
            }
            c_map[0] = 'C';
            c_map[1] = '2';
            (void)sys2(NR_MUNMAP, (long)c_map, 4096);
            (void)sys1(NR_CLOSE, cfd);
            sys1(NR_EXIT_GROUP, 0);
        }
        wstatus = 0;
        wpid = sys4(NR_WAIT4, shm_pid, (long)&wstatus, 0, 0);
        if (wpid != shm_pid || (wstatus & 0x7f) != 0 || ((wstatus >> 8) & 0xff) != 0) {
            fail(219, "/dev/shm MAP_SHARED child failed");
        }
        if (p_map[0] != 'C' || p_map[1] != '2' || p_map[2] != 'F' || p_map[3] != 'K') {
            fail(219, "parent did not observe child MAP_SHARED write on /dev/shm");
        }
        /* MAP_FIXED_NOREPLACE onto an occupied address must return -EEXIST (-17) cleanly */
        long conflict = sys6(
            NR_MMAP, (long)p_map, 4096, 3, 1 | 0x100000 /* MAP_SHARED|MAP_FIXED_NOREPLACE */, shm_fd, 0
        );
        if (conflict != -17 /* -EEXIST */) {
            fail(219, "MAP_FIXED_NOREPLACE onto occupied /dev/shm mapping did not return -EEXIST");
        }
        (void)sys2(NR_MUNMAP, (long)p_map, 4096);
    }
    /* Overlapping MAP_PRIVATE + MAP_SHARED across fork, shrink, unmap of both
     * private copies, and regrowth must keep the surviving MAP_SHARED pinned. */
    {
        if (sys2(NR_FTRUNCATE, shm_fd, 8192) != 0) {
            fail(219, "ftruncate /dev/shm to 8192 failed");
        }
        char *s2 = (char *)sys6(NR_MMAP, 0, 8192, 3, 1 /* MAP_SHARED */, shm_fd, 0);
        char *p2 = (char *)sys6(NR_MMAP, 0, 8192, 3, 2 /* MAP_PRIVATE */, shm_fd, 0);
        if (((long)s2 < 0 && (long)s2 >= -4095) || ((long)p2 < 0 && (long)p2 >= -4095)) {
            fail(219, "overlapping MAP_SHARED+MAP_PRIVATE on /dev/shm failed");
        }
        s2[4096] = 'A';
        long ov_pid = sys5(NR_CLONE, LINUX_SIGCHLD, 0, 0, 0, 0);
        if (ov_pid < 0) {
            fail(219, "fork for overlapping /dev/shm test failed");
        }
        if (ov_pid == 0) {
            (void)sys2(NR_MUNMAP, (long)p2, 8192);
            (void)sys2(NR_MUNMAP, (long)s2, 8192);
            sys1(NR_EXIT_GROUP, 0);
        }
        wstatus = 0;
        wpid = sys4(NR_WAIT4, ov_pid, (long)&wstatus, 0, 0);
        if (wpid != ov_pid || (wstatus & 0x7f) != 0 || ((wstatus >> 8) & 0xff) != 0) {
            fail(219, "overlapping /dev/shm child failed");
        }
        /* Shrink to 1 page, unmap parent's private mapping, regrow to 2 pages,
         * and verify the surviving MAP_SHARED page 2 stays coherent with the file. */
        if (sys2(NR_FTRUNCATE, shm_fd, 4096) != 0) {
            fail(219, "shrink /dev/shm to 4096 failed");
        }
        (void)sys2(NR_MUNMAP, (long)p2, 8192);
        if (sys2(NR_FTRUNCATE, shm_fd, 8192) != 0) {
            fail(219, "regrow /dev/shm to 8192 failed");
        }
        if (sys4(NR_PWRITE64, shm_fd, (long)"Z9", 2, 4096) != 2) {
            fail(219, "pwrite64 to regrown /dev/shm page 2 failed");
        }
        if (s2[4096] != 'Z' || s2[4097] != '9') {
            fail(219, "surviving MAP_SHARED /dev/shm page 2 lost coherence after private unmaps");
        }
        (void)sys2(NR_MUNMAP, (long)s2, 8192);
    }
    (void)sys1(NR_CLOSE, shm_fd);
    if (sys3(NR_UNLINKAT, -100, (long)"/dev/shm/ferric-l3-shm", 0x200 /* AT_REMOVEDIR */) != -20 /* -ENOTDIR */) {
        fail(220, "rmdir on regular /dev/shm file did not return -ENOTDIR");
    }
    if (sys3(NR_UNLINKAT, -100, (long)"/dev/shm/ferric-l3-shm", 0) != 0) {
        fail(220, "unlinkat /dev/shm/ferric-l3-shm failed");
    }

    /* statfs(2) and fstatfs(2) filesystem magic checks */
    struct linux_statfs stfs;
    if (sys2(NR_STATFS, (long)"/proc", (long)&stfs) != 0 || stfs.f_type != 0x9fa0) {
        fail(221, "statfs /proc did not report PROC_SUPER_MAGIC");
    }
    if (sys2(NR_STATFS, (long)"/sys", (long)&stfs) != 0 || stfs.f_type != 0x62656572) {
        fail(222, "statfs /sys did not report SYSFS_MAGIC");
    }
    if (sys2(NR_STATFS, (long)"/dev", (long)&stfs) != 0 || stfs.f_type != 0x01021994) {
        fail(223, "statfs /dev did not report TMPFS_MAGIC");
    }

    /* chroot(2) sysroot isolation while keeping /proc, /sys, /dev bind-shared */
    (void)sys3(NR_UNLINKAT, -100, (long)"/tmp/ferric-l3-root/etc/hello.txt", 0);
    (void)sys3(NR_UNLINKAT, -100, (long)"/tmp/ferric-l3-root/etc", 0x200);
    (void)sys3(NR_UNLINKAT, -100, (long)"/tmp/ferric-l3-root", 0x200);
    if (sys3(NR_MKDIRAT, -100, (long)"/tmp/ferric-l3-root", 0755) != 0 ||
        sys3(NR_MKDIRAT, -100, (long)"/tmp/ferric-l3-root/etc", 0755) != 0) {
        fail(224, "mkdirat /tmp/ferric-l3-root failed");
    }
    long ch_f = sys4(
        NR_OPENAT,
        -100,
        (long)"/tmp/ferric-l3-root/etc/hello.txt",
        2 | 0100 | 01000 | 02000000,
        0644
    );
    if (ch_f < 0 || sys3(NR_WRITE, ch_f, (long)"inside-chroot", 13) != 13) {
        fail(225, "create /tmp/ferric-l3-root/etc/hello.txt failed");
    }
    (void)sys1(NR_CLOSE, ch_f);

    long ch_pid = sys5(NR_CLONE, LINUX_SIGCHLD, 0, 0, 0, 0);
    if (ch_pid < 0) {
        fail(226, "fork for chroot test failed");
    }
    if (ch_pid == 0) {
        if (sys1(NR_CHROOT, (long)"/tmp/ferric-l3-root") != 0) {
            sys1(NR_EXIT_GROUP, 61);
        }
        if (sys1(NR_CHDIR, (long)"/") != 0) {
            sys1(NR_EXIT_GROUP, 62);
        }
        char ch_cwd[64] = {0};
        if (sys2(NR_GETCWD, (long)ch_cwd, sizeof(ch_cwd)) <= 0 || !cstreq(ch_cwd, "/")) {
            sys1(NR_EXIT_GROUP, 63);
        }
        /* `chdir("..")` from chroot root must stay clamped at `/` */
        if (sys1(NR_CHDIR, (long)"..") != 0) {
            sys1(NR_EXIT_GROUP, 67);
        }
        if (sys2(NR_GETCWD, (long)ch_cwd, sizeof(ch_cwd)) <= 0 || !cstreq(ch_cwd, "/")) {
            sys1(NR_EXIT_GROUP, 68);
        }
        char ch_rb[64] = {0};
        if (read_text_file("/etc/hello.txt", ch_rb, sizeof(ch_rb)) != 13 ||
            !cstreq(ch_rb, "inside-chroot")) {
            sys1(NR_EXIT_GROUP, 64);
        }
        if (read_text_file("/etc/../etc/hello.txt", ch_rb, sizeof(ch_rb)) != 13 ||
            !cstreq(ch_rb, "inside-chroot")) {
            sys1(NR_EXIT_GROUP, 69);
        }
        /* Bind-shared ABI filesystems remain accessible inside chroot */
        char ch_proc[128] = {0};
        if (read_text_file("/proc/version", ch_proc, sizeof(ch_proc)) <= 0 ||
            !cstrcontains(ch_proc, "Linux version 6.12.0-ferric")) {
            sys1(NR_EXIT_GROUP, 65);
        }
        if (read_text_file("/sys/devices/system/cpu/online", ch_proc, sizeof(ch_proc)) <= 0) {
            sys1(NR_EXIT_GROUP, 66);
        }
        sys1(NR_EXIT_GROUP, 0);
    }
    wstatus = 0;
    wpid = sys4(NR_WAIT4, ch_pid, (long)&wstatus, 0, 0);
    if (wpid != ch_pid || (wstatus & 0x7f) != 0 || ((wstatus >> 8) & 0xff) != 0) {
        fail(227, "chroot child test failed");
    }
    (void)sys3(NR_UNLINKAT, -100, (long)"/tmp/ferric-l3-root/etc/hello.txt", 0);
    (void)sys3(NR_UNLINKAT, -100, (long)"/tmp/ferric-l3-root/etc", 0x200);
    (void)sys3(NR_UNLINKAT, -100, (long)"/tmp/ferric-l3-root", 0x200);

    /* Dynamic PT_INTERP ELF64 execution via /usr/lib/ferric-linux-abi-interp */
    char *dyn_argv[2] = {"/usr/lib/ferric-linux-abi-dyn", NULL};
    char *dyn_envp[1] = {NULL};
    long dpid = vfork_exec_child("/usr/lib/ferric-linux-abi-dyn", dyn_argv, dyn_envp);
    if (dpid <= 0) {
        fail(228, "vfork_exec_child for PT_INTERP dyn binary failed");
    }
    wstatus = 0;
    wpid = sys4(NR_WAIT4, dpid, (long)&wstatus, 0, 0);
    if (wpid != dpid || (wstatus & 0x7f) != 0 || ((wstatus >> 8) & 0xff) != 88) {
        fail(229, "PT_INTERP dynamic ELF64 execution did not return exit code 88");
    }

    /* --- Phase L4: epoll, poll/ppoll, eventfd2, timerfd, signalfd4, memfd, AF_UNIX + SCM_RIGHTS --- */
    {
        /* 1. eventfd2 (counter + semaphore modes) */
        long efd = sys2(NR_EVENTFD2, 3, 00004000 | 02000000 /* EFD_NONBLOCK|EFD_CLOEXEC */);
        if (efd < 0) {
            fail(230, "eventfd2 failed");
        }
        uint64_t val = 0;
        if (sys3(NR_READ, efd, (long)&val, 8) != 8 || val != 3) {
            fail(231, "eventfd2 initial read mismatch");
        }
        if (sys3(NR_READ, efd, (long)&val, 8) != -11 /* -EAGAIN */) {
            fail(232, "eventfd2 empty nonblock read did not return -EAGAIN");
        }
        val = 5;
        if (sys3(NR_WRITE, efd, (long)&val, 8) != 8) {
            fail(233, "eventfd2 write failed");
        }
        val = 0;
        if (sys3(NR_READ, efd, (long)&val, 8) != 8 || val != 5) {
            fail(234, "eventfd2 post-write read mismatch");
        }

        long s_efd = sys2(NR_EVENTFD2, 2, 1 | 00004000 | 02000000 /* EFD_SEMAPHORE|NONBLOCK|CLOEXEC */);
        if (s_efd < 0) {
            fail(235, "eventfd2 semaphore failed");
        }
        if (sys3(NR_READ, s_efd, (long)&val, 8) != 8 || val != 1 ||
            sys3(NR_READ, s_efd, (long)&val, 8) != 8 || val != 1 ||
            sys3(NR_READ, s_efd, (long)&val, 8) != -11) {
            fail(236, "eventfd2 semaphore decrement semantics failed");
        }
        (void)sys1(NR_CLOSE, s_efd);

        /* 2. timerfd_create / settime / gettime + epoll_create1 / ctl / pwait */
        struct {
            int64_t it_interval_sec;
            int64_t it_interval_nsec;
            int64_t it_value_sec;
            int64_t it_value_nsec;
        } tspec = {0, 0, 0, 5000000 /* 5 ms */}, cur_tspec = {0, 0, 0, 0};
        long tfd = sys2(NR_TIMERFD_CREATE, 1 /* CLOCK_MONOTONIC */, 00004000 | 02000000);
        if (tfd < 0) {
            fail(237, "timerfd_create failed");
        }
        if (sys4(NR_TIMERFD_SETTIME, tfd, 0, (long)&tspec, 0) != 0) {
            fail(238, "timerfd_settime failed");
        }
        if (sys2(NR_TIMERFD_GETTIME, tfd, (long)&cur_tspec) != 0) {
            fail(239, "timerfd_gettime failed");
        }

        long epfd = sys1(NR_EPOLL_CREATE1, 02000000 /* EPOLL_CLOEXEC */);
        if (epfd < 0) {
            fail(240, "epoll_create1 failed");
        }
#if defined(__x86_64__)
        struct __attribute__((packed)) linux_epoll_event {
            uint32_t events;
            uint64_t data;
        };
#else
        struct linux_epoll_event {
            uint32_t events;
            uint32_t _pad;
            uint64_t data;
        };
#endif
        struct linux_epoll_event ev_add = {0};
        ev_add.events = 0x001 /* EPOLLIN */;
        ev_add.data = 0xdeadbeef0001ULL;
        if (sys4(NR_EPOLL_CTL, epfd, 1 /* EPOLL_CTL_ADD */, tfd, (long)&ev_add) != 0) {
            fail(241, "epoll_ctl ADD timerfd failed");
        }
        struct linux_epoll_event ev_out[4] = {{0}};
        long n_ev = sys6(NR_EPOLL_PWAIT, epfd, (long)ev_out, 4, 2000, 0, 8);
        if (n_ev != 1 || (ev_out[0].events & 0x001) == 0 || ev_out[0].data != 0xdeadbeef0001ULL) {
            fail(242, "epoll_pwait did not wake on timerfd expiration");
        }
        uint64_t exp_cnt = 0;
        if (sys3(NR_READ, tfd, (long)&exp_cnt, 8) != 8 || exp_cnt < 1) {
            fail(243, "timerfd read after epoll_pwait failed");
        }
        if (sys4(NR_EPOLL_CTL, epfd, 2 /* EPOLL_CTL_DEL */, tfd, 0) != 0) {
            fail(244, "epoll_ctl DEL timerfd failed");
        }

        /* Test EPOLLET + EPOLLONESHOT on eventfd */
        ev_add.events = 0x001 | 0x80000000U | 0x40000000U /* EPOLLIN|EPOLLET|EPOLLONESHOT */;
        ev_add.data = 0x12345678ULL;
        if (sys4(NR_EPOLL_CTL, epfd, 1, efd, (long)&ev_add) != 0) {
            fail(245, "epoll_ctl ADD eventfd failed");
        }
        val = 1;
        if (sys3(NR_WRITE, efd, (long)&val, 8) != 8) {
            fail(246, "eventfd write for epoll failed");
        }
        if (sys6(NR_EPOLL_PWAIT, epfd, (long)ev_out, 4, 100, 0, 8) != 1 ||
            ev_out[0].data != 0x12345678ULL) {
            fail(247, "epoll_pwait EPOLLONESHOT first trigger failed");
        }
        if (sys6(NR_EPOLL_PWAIT, epfd, (long)ev_out, 4, 0, 0, 8) != 0) {
            fail(248, "epoll_pwait EPOLLONESHOT did not disarm");
        }
        if (sys3(NR_READ, efd, (long)&val, 8) != 8) {
            fail(249, "eventfd drain failed");
        }
        /* EPOLLET drain + refill between waits (without an intervening wait) must deliver edge */
        ev_add.events = 0x001 | 0x80000000U /* EPOLLIN|EPOLLET */;
        ev_add.data = 0x87654321ULL;
        if (sys4(NR_EPOLL_CTL, epfd, 3 /* EPOLL_CTL_MOD */, efd, (long)&ev_add) != 0) {
            fail(249, "epoll_ctl MOD eventfd failed");
        }
        val = 1;
        if (sys3(NR_WRITE, efd, (long)&val, 8) != 8) {
            fail(249, "eventfd write 1 for EPOLLET drain+refill failed");
        }
        if (sys6(NR_EPOLL_PWAIT, epfd, (long)ev_out, 4, 100, 0, 8) != 1) {
            fail(249, "epoll_pwait EPOLLET initial edge failed");
        }
        /* Drain AND refill with NO intervening epoll_pwait */
        if (sys3(NR_READ, efd, (long)&val, 8) != 8) {
            fail(249, "eventfd drain for EPOLLET refill test failed");
        }
        val = 1;
        if (sys3(NR_WRITE, efd, (long)&val, 8) != 8) {
            fail(249, "eventfd refill write failed");
        }
        if (sys6(NR_EPOLL_PWAIT, epfd, (long)ev_out, 4, 100, 0, 8) != 1 ||
            ev_out[0].data != 0x87654321ULL) {
            fail(249, "epoll_pwait lost EPOLLET edge after drain+refill between waits");
        }
        (void)sys3(NR_READ, efd, (long)&val, 8);
        (void)sys1(NR_CLOSE, epfd);
        (void)sys1(NR_CLOSE, tfd);
        (void)sys1(NR_CLOSE, efd);

        /* 3. signalfd4 + ppoll */
        uint64_t sfd_mask = 1ULL << (10 - 1); /* SIGUSR1 = 10 */
        uint64_t old_mask = 0;
        if (sys4(NR_RT_SIGPROCMASK, 0 /* SIG_BLOCK */, (long)&sfd_mask, (long)&old_mask, 8) != 0) {
            fail(250, "rt_sigprocmask block SIGUSR1 for signalfd4 failed");
        }
        long sfd = sys4(NR_SIGNALFD4, -1, (long)&sfd_mask, 8, 00004000 | 02000000);
        if (sfd < 0) {
            fail(251, "signalfd4 create failed");
        }
        uint8_t sinfo[128] = {0};
        if (sys3(NR_READ, sfd, (long)sinfo, sizeof(sinfo)) != -11) {
            fail(252, "signalfd4 empty read did not return -EAGAIN");
        }
        if (sys2(NR_KILL, self_pid, 10 /* SIGUSR1 */) != 0) {
            fail(253, "kill(SIGUSR1) for signalfd4 failed");
        }
        struct {
            int32_t fd;
            int16_t events;
            int16_t revents;
        } pfd_arr[1] = {{(int32_t)sfd, 0x001 /* POLLIN */, 0}};
        struct {
            int64_t tv_sec;
            int64_t tv_nsec;
        } ptimeout = {0, 100000000};
        if (sys5(NR_PPOLL, (long)pfd_arr, 1, (long)&ptimeout, 0, 8) != 1 ||
            (pfd_arr[0].revents & 0x001) == 0) {
            fail(254, "ppoll did not report POLLIN on signalfd4");
        }
        if (sys3(NR_READ, sfd, (long)sinfo, sizeof(sinfo)) != 128) {
            fail(255, "signalfd4 read did not return 128 bytes");
        }
        uint32_t ssi_signo = 0;
        for (size_t i = 0; i < 4; i++) {
            ssi_signo |= ((uint32_t)sinfo[i]) << (8 * i);
        }
        if (ssi_signo != 10) {
            fail(256, "signalfd4 ssi_signo != SIGUSR1");
        }
        (void)sys1(NR_CLOSE, sfd);
        (void)sys4(NR_RT_SIGPROCMASK, 2 /* SIG_SETMASK */, (long)&old_mask, 0, 8);

        /* 4. memfd_create + seals + MAP_SHARED zero-copy across AF_UNIX SCM_RIGHTS + fork */
        long mfd = sys2(NR_MEMFD_CREATE, (long)"ferric-wl", 1 | 2 /* MFD_CLOEXEC|MFD_ALLOW_SEALING */);
        if (mfd < 0) {
            fail(257, "memfd_create failed");
        }
        if (sys2(NR_FTRUNCATE, mfd, 4096) != 0) {
            fail(258, "memfd ftruncate failed");
        }
        if (sys3(NR_FCNTL, mfd, 1033 /* F_ADD_SEALS */, 2 | 4 /* F_SEAL_SHRINK|F_SEAL_GROW */) != 0) {
            fail(259, "memfd F_ADD_SEALS failed");
        }
        if (sys3(NR_FCNTL, mfd, 1034 /* F_GET_SEALS */, 0) != (2 | 4)) {
            fail(260, "memfd F_GET_SEALS mismatch");
        }
        if (sys2(NR_FTRUNCATE, mfd, 8192) != -1 /* -EPERM */) {
            fail(261, "sealed memfd ftruncate did not fail with -EPERM");
        }
        char *shm_map = (char *)sys6(
            NR_MMAP, 0, 4096, 3 /* PROT_READ|PROT_WRITE */, 1 /* MAP_SHARED */, mfd, 0
        );
        if ((long)shm_map < 0 && (long)shm_map >= -4095) {
            fail(262, "mmap(MAP_SHARED) on memfd failed");
        }
        const char *init_msg = "wl-shm-ok";
        for (size_t i = 0; i < 10; i++) {
            shm_map[i] = init_msg[i];
        }

        int sv[2] = {-1, -1};
        if (sys4(NR_SOCKETPAIR, 1 /* AF_UNIX */, 1 | 02000000 /* SOCK_STREAM|SOCK_CLOEXEC */, 0, (long)sv) != 0) {
            fail(263, "socketpair(AF_UNIX) failed");
        }
        long u_pid = sys5(NR_CLONE, LINUX_SIGCHLD, 0, 0, 0, 0);
        if (u_pid < 0) {
            fail(264, "fork for SCM_RIGHTS test failed");
        }
        if (u_pid == 0) {
            (void)sys1(NR_CLOSE, sv[0]);
            (void)sys1(NR_CLOSE, mfd);
            char rbyte[8] = {0};
            struct linux_iovec riov = {rbyte, sizeof(rbyte)};
            union {
                uint8_t buf[32];
                uint64_t align;
            } cbuf = {{0}};
            struct {
                void *msg_name;
                uint32_t msg_namelen;
                uint32_t _pad0;
                struct linux_iovec *msg_iov;
                size_t msg_iovlen;
                void *msg_control;
                size_t msg_controllen;
                int32_t msg_flags;
                int32_t _pad1;
            } rmsg = {NULL, 0, 0, &riov, 1, cbuf.buf, sizeof(cbuf.buf), 0, 0};
            long rn = sys3(NR_RECVMSG, sv[1], (long)&rmsg, 0);
            if (rn != 2 || rbyte[0] != 'g' || rbyte[1] != 'o') {
                sys1(NR_EXIT_GROUP, 71);
            }
            if (rmsg.msg_controllen < 20) {
                sys1(NR_EXIT_GROUP, 72);
            }
            int32_t rx_fd = -1;
            for (size_t i = 0; i < 4; i++) {
                ((uint8_t *)&rx_fd)[i] = cbuf.buf[16 + i];
            }
            if (rx_fd < 0) {
                sys1(NR_EXIT_GROUP, 73);
            }
            char rx_check[16] = {0};
            if (sys4(NR_PREAD64, rx_fd, (long)rx_check, 9, 0) != 9 || !cstreq(rx_check, "wl-shm-ok")) {
                sys1(NR_EXIT_GROUP, 74);
            }
            char *cmap = (char *)sys6(NR_MMAP, 0, 4096, 3, 1 /* MAP_SHARED */, rx_fd, 0);
            if ((long)cmap < 0 && (long)cmap >= -4095) {
                sys1(NR_EXIT_GROUP, 75);
            }
            const char *ack = "child-ack";
            for (size_t i = 0; i < 10; i++) {
                cmap[64 + i] = ack[i];
            }
            (void)sys2(NR_MUNMAP, (long)cmap, 4096);
            (void)sys1(NR_CLOSE, rx_fd);
            (void)sys1(NR_CLOSE, sv[1]);
            sys1(NR_EXIT_GROUP, 0);
        }
        (void)sys1(NR_CLOSE, sv[1]);
        char sbyte[2] = {'g', 'o'};
        struct linux_iovec siov = {sbyte, 2};
        union {
            uint8_t buf[24];
            uint64_t align;
        } scbuf = {{0}};
        /* cmsg_len = 20, cmsg_level = SOL_SOCKET (1), cmsg_type = SCM_RIGHTS (1), fd = mfd */
        uint64_t clen = 20;
        int32_t clevel = 1, ctype = 1, sfd_i32 = (int32_t)mfd;
        for (size_t i = 0; i < 8; i++) scbuf.buf[i] = ((const uint8_t *)&clen)[i];
        for (size_t i = 0; i < 4; i++) scbuf.buf[8 + i] = ((const uint8_t *)&clevel)[i];
        for (size_t i = 0; i < 4; i++) scbuf.buf[12 + i] = ((const uint8_t *)&ctype)[i];
        for (size_t i = 0; i < 4; i++) scbuf.buf[16 + i] = ((const uint8_t *)&sfd_i32)[i];
        struct {
            void *msg_name;
            uint32_t msg_namelen;
            uint32_t _pad0;
            struct linux_iovec *msg_iov;
            size_t msg_iovlen;
            void *msg_control;
            size_t msg_controllen;
            int32_t msg_flags;
            int32_t _pad1;
        } smsg = {NULL, 0, 0, &siov, 1, scbuf.buf, 20, 0, 0};
        if (sys3(NR_SENDMSG, sv[0], (long)&smsg, 0) != 2) {
            fail(265, "sendmsg SCM_RIGHTS failed");
        }
        wstatus = 0;
        wpid = sys4(NR_WAIT4, u_pid, (long)&wstatus, 0, 0);
        if (wpid != u_pid || (wstatus & 0x7f) != 0 || ((wstatus >> 8) & 0xff) != 0) {
            fail(266, "SCM_RIGHTS child failed");
        }
        if (!cstreq(shm_map + 64, "child-ack")) {
            fail(267, "parent did not observe child MAP_SHARED memfd write");
        }
        /* F_SEAL_WRITE must fail with -EBUSY (-16) while a writable MAP_SHARED mapping is live */
        if (sys3(NR_FCNTL, mfd, 1033 /* F_ADD_SEALS */, 8 /* F_SEAL_WRITE */) != -16 /* -EBUSY */) {
            fail(267, "F_SEAL_WRITE succeeded while writable MAP_SHARED mapping was active");
        }
        /* MAP_PRIVATE on memfd reads backing bytes and isolates writes from backing memfd */
        char *priv_map = (char *)sys6(NR_MMAP, 0, 4096, 3, 2 /* MAP_PRIVATE */, mfd, 0);
        if ((long)priv_map < 0 && (long)priv_map >= -4095) {
            fail(267, "mmap(MAP_PRIVATE) on memfd failed");
        }
        if (!cstreq(priv_map, "wl-shm-ok")) {
            fail(267, "mmap(MAP_PRIVATE) on memfd did not read initial contents");
        }
        priv_map[0] = 'Z';
        if (shm_map[0] != 'w') {
            fail(267, "MAP_PRIVATE write mutated shared memfd backing");
        }
        (void)sys2(NR_MUNMAP, (long)priv_map, 4096);
        /* Downgrading a writable MAP_SHARED mapping via mprotect(PROT_READ)
         * before unmapping must still refund the writable reservation for F_SEAL_WRITE. */
        if (sys3(NR_MPROTECT, (long)shm_map, 4096, 1 /* PROT_READ */) != 0) {
            fail(267, "mprotect(PROT_READ) on memfd failed");
        }
        (void)sys2(NR_MUNMAP, (long)shm_map, 4096);
        /* After unmapping downgraded writable shared mapping, F_SEAL_WRITE must succeed */
        if (sys3(NR_FCNTL, mfd, 1033 /* F_ADD_SEALS */, 8 /* F_SEAL_WRITE */) != 0) {
            fail(267, "F_SEAL_WRITE failed after unmapping downgraded MAP_SHARED mapping");
        }
        (void)sys1(NR_CLOSE, mfd);

        /* MAP_FIXED replacing a writable MAP_SHARED memfd must release its reservation */
        {
            long mf_a = sys2(NR_MEMFD_CREATE, (long)"ferric-a", 1 | 2);
            long mf_b = sys2(NR_MEMFD_CREATE, (long)"ferric-b", 1 | 2);
            if (mf_a < 0 || mf_b < 0 ||
                sys2(NR_FTRUNCATE, mf_a, 4096) != 0 ||
                sys2(NR_FTRUNCATE, mf_b, 4096) != 0) {
                fail(267, "memfd_create for MAP_FIXED replacement test failed");
            }
            char *map_a = (char *)sys6(NR_MMAP, 0, 4096, 3, 1 /* MAP_SHARED */, mf_a, 0);
            if ((long)map_a < 0 && (long)map_a >= -4095) {
                fail(267, "mmap(MAP_SHARED) on mf_a failed");
            }
            char *map_b = (char *)sys6(
                NR_MMAP, (long)map_a, 4096, 3, 1 | 0x10 /* MAP_SHARED|MAP_FIXED */, mf_b, 0
            );
            if (map_b != map_a) {
                fail(267, "mmap(MAP_SHARED|MAP_FIXED) replacement failed");
            }
            if (sys3(NR_FCNTL, mf_a, 1033 /* F_ADD_SEALS */, 8 /* F_SEAL_WRITE */) != 0) {
                fail(267, "F_SEAL_WRITE failed on memfd replaced via MAP_FIXED");
            }
            (void)sys2(NR_MUNMAP, (long)map_b, 4096);
            (void)sys1(NR_CLOSE, mf_a);
            (void)sys1(NR_CLOSE, mf_b);
        }

        /* EPOLLET isolation: unrelated pipe B activity must not re-trigger pipe A,
         * and writing an eventfd must not re-trigger an EPOLLOUT-only watch. */
        {
            long ep_iso = sys1(NR_EPOLL_CREATE1, 02000000);
            int pa[2] = {-1, -1}, pb[2] = {-1, -1};
            long efd_out = sys2(NR_EVENTFD2, 0, 02000000 | 04000);
            if (ep_iso < 0 || sys2(NR_PIPE2, (long)pa, 02000000) != 0 ||
                sys2(NR_PIPE2, (long)pb, 02000000) != 0 || efd_out < 0) {
                fail(267, "setup for EPOLLET isolation test failed");
            }
            struct linux_epoll_event ev_a;
            ev_a.events = 0x001u | 0x80000000u; /* EPOLLIN | EPOLLET */
            ev_a.data = 0xaaaaULL;
            struct linux_epoll_event ev_o;
            ev_o.events = 0x004u | 0x80000000u; /* EPOLLOUT | EPOLLET */
            ev_o.data = 0xbbbbULL;
            if (sys4(NR_EPOLL_CTL, ep_iso, 1, pa[0], (long)&ev_a) != 0 ||
                sys4(NR_EPOLL_CTL, ep_iso, 1, efd_out, (long)&ev_o) != 0) {
                fail(267, "epoll_ctl for EPOLLET isolation test failed");
            }
            if (sys3(NR_WRITE, pa[1], (long)"A", 1) != 1) {
                fail(267, "write to pipe A failed");
            }
            struct linux_epoll_event iso_out[4];
            long n1 = sys6(NR_EPOLL_PWAIT, ep_iso, (long)iso_out, 4, 0, 0, 8);
            if (n1 != 2) {
                fail(267, "initial EPOLLET wait did not report pipe A and eventfd EPOLLOUT");
            }
            /* Activity on unrelated pipe B + write to eventfd (changes IN, not OUT) */
            uint64_t one = 1;
            if (sys3(NR_WRITE, pb[1], (long)"B", 1) != 1 ||
                sys3(NR_WRITE, efd_out, (long)&one, 8) != 8) {
                fail(267, "unrelated pipe B / eventfd write failed");
            }
            long n2 = sys6(NR_EPOLL_PWAIT, ep_iso, (long)iso_out, 4, 0, 0, 8);
            if (n2 != 0) {
                fail(267, "unrelated pipe B or eventfd write produced spurious EPOLLET edge");
            }
            /* Reopening pipe A via /proc/self/fd and closing the reopened fd must
             * not reset pipe A's EPOLLET epoch on a subsequent drain+refill cycle. */
            char rp_path[64];
            {
                const char *pfx = "/proc/self/fd/";
                size_t p = 0;
                while (pfx[p]) { rp_path[p] = pfx[p]; p++; }
                int v = pa[0];
                char d[16];
                size_t dl = 0;
                if (v == 0) { d[dl++] = '0'; }
                else { while (v > 0 && dl < sizeof(d)) { d[dl++] = (char)('0' + (v % 10)); v /= 10; } }
                while (dl > 0) { rp_path[p++] = d[--dl]; }
                rp_path[p] = '\0';
            }
            long pa_reopen = sys4(NR_OPENAT, -100, (long)rp_path, 02000000 /* O_RDONLY|O_CLOEXEC */, 0);
            if (pa_reopen < 0) {
                fail(267, "reopen pipe A via /proc/self/fd failed");
            }
            (void)sys1(NR_CLOSE, pa_reopen);
            char drain_ch = 0;
            if (sys3(NR_READ, pa[0], (long)&drain_ch, 1) != 1 || drain_ch != 'A' ||
                sys3(NR_WRITE, pa[1], (long)"C", 1) != 1) {
                fail(267, "pipe A drain+refill after /proc/self/fd reopen failed");
            }
            long n3 = sys6(NR_EPOLL_PWAIT, ep_iso, (long)iso_out, 4, 0, 0, 8);
            if (n3 != 1 || iso_out[0].data != 0xaaaaULL) {
                fail(267, "pipe A missed EPOLLET refill edge after closing reopened fd");
            }
            /* AF_UNIX shutdown(SHUT_WR) must deliver an EPOLLOUT|EPOLLET edge on peer */
            int hsp[2] = {-1, -1};
            if (sys4(NR_SOCKETPAIR, 1, 1 | 02000000, 0, (long)hsp) != 0) {
                fail(267, "socketpair for shutdown(SHUT_WR) EPOLLET test failed");
            }
            struct linux_epoll_event ev_h;
            ev_h.events = 0x004u | 0x80000000u; /* EPOLLOUT | EPOLLET */
            ev_h.data = 0xccccULL;
            if (sys4(NR_EPOLL_CTL, ep_iso, 1, hsp[0], (long)&ev_h) != 0 ||
                sys6(NR_EPOLL_PWAIT, ep_iso, (long)iso_out, 4, 0, 0, 8) != 1 ||
                iso_out[0].data != 0xccccULL) {
                fail(267, "initial EPOLLOUT|EPOLLET on socketpair failed");
            }
            if (sys2(NR_SHUTDOWN, hsp[1], 1 /* SHUT_WR */) != 0) {
                fail(267, "shutdown(SHUT_WR) failed");
            }
            if (sys6(NR_EPOLL_PWAIT, ep_iso, (long)iso_out, 4, 0, 0, 8) != 1 ||
                iso_out[0].data != 0xccccULL) {
                fail(267, "shutdown(SHUT_WR) did not deliver EPOLLOUT|EPOLLET edge to peer");
            }
            (void)sys1(NR_CLOSE, hsp[0]);
            (void)sys1(NR_CLOSE, hsp[1]);
            /* Conversely, SOCK_DGRAM peer shutdown(SHUT_WR) must NOT produce a spurious EPOLLOUT|EPOLLET edge */
            int dgsp[2] = {-1, -1};
            if (sys4(NR_SOCKETPAIR, 1, 2 | 02000000 /* SOCK_DGRAM|SOCK_CLOEXEC */, 0, (long)dgsp) != 0) {
                fail(267, "SOCK_DGRAM socketpair for shutdown(SHUT_WR) test failed");
            }
            struct linux_epoll_event ev_dg;
            ev_dg.events = 0x004u | 0x80000000u; /* EPOLLOUT | EPOLLET */
            ev_dg.data = 0xddddULL;
            if (sys4(NR_EPOLL_CTL, ep_iso, 1, dgsp[0], (long)&ev_dg) != 0 ||
                sys6(NR_EPOLL_PWAIT, ep_iso, (long)iso_out, 4, 0, 0, 8) != 1 ||
                iso_out[0].data != 0xddddULL) {
                fail(267, "initial EPOLLOUT|EPOLLET on SOCK_DGRAM socketpair failed");
            }
            if (sys2(NR_SHUTDOWN, dgsp[1], 1 /* SHUT_WR */) != 0) {
                fail(267, "SOCK_DGRAM shutdown(SHUT_WR) failed");
            }
            if (sys6(NR_EPOLL_PWAIT, ep_iso, (long)iso_out, 4, 0, 0, 8) != 0) {
                fail(267, "SOCK_DGRAM shutdown(SHUT_WR) delivered spurious EPOLLOUT|EPOLLET edge");
            }
            (void)sys1(NR_CLOSE, dgsp[0]);
            (void)sys1(NR_CLOSE, dgsp[1]);
            (void)sys1(NR_CLOSE, pa[0]);
            (void)sys1(NR_CLOSE, pa[1]);
            (void)sys1(NR_CLOSE, pb[0]);
            (void)sys1(NR_CLOSE, pb[1]);
            (void)sys1(NR_CLOSE, efd_out);
            (void)sys1(NR_CLOSE, ep_iso);
        }

        /* MFD_NOEXEC_SEAL must reject PROT_EXEC on both MAP_SHARED and MAP_PRIVATE with -EPERM */
        long nx_mfd = sys2(NR_MEMFD_CREATE, (long)"ferric-nx", 1 | 8 /* MFD_CLOEXEC|MFD_NOEXEC_SEAL */);
        if (nx_mfd < 0 || sys2(NR_FTRUNCATE, nx_mfd, 4096) != 0) {
            fail(267, "memfd_create(MFD_NOEXEC_SEAL) failed");
        }
        if (sys6(NR_MMAP, 0, 4096, 5 /* PROT_READ|PROT_EXEC */, 1 /* MAP_SHARED */, nx_mfd, 0) != -1 ||
            sys6(NR_MMAP, 0, 4096, 5 /* PROT_READ|PROT_EXEC */, 2 /* MAP_PRIVATE */, nx_mfd, 0) != -1) {
            fail(267, "MFD_NOEXEC_SEAL permitted PROT_EXEC mapping");
        }
        /* memfd O_APPEND + truncate/regrow coherence while mapped */
        char *nx_map = (char *)sys6(NR_MMAP, 0, 4096, 3, 1 /* MAP_SHARED */, nx_mfd, 0);
        if ((long)nx_map < 0 && (long)nx_map >= -4095) {
            fail(267, "mmap(MAP_SHARED) on nx_mfd failed");
        }
        nx_map[0] = 'O';
        nx_map[1] = 'L';
        nx_map[2] = 'D';
        if (sys2(NR_FTRUNCATE, nx_mfd, 0) != 0 || nx_map[0] != 0) {
            fail(267, "memfd ftruncate(0) did not zero live MAP_SHARED page");
        }
        if (sys3(NR_WRITE, nx_mfd, (long)"abc", 3) != 3) {
            fail(267, "memfd initial write for O_APPEND failed");
        }
        if (sys3(NR_FCNTL, nx_mfd, 4 /* F_SETFL */, 02000 /* O_APPEND */) != 0 ||
            sys3(NR_LSEEK, nx_mfd, 0, 0 /* SEEK_SET */) != 0 ||
            sys3(NR_WRITE, nx_mfd, (long)"X", 1) != 1) {
            fail(267, "memfd O_APPEND write failed");
        }
        char mapp_rb[8] = {0};
        if (sys4(NR_PREAD64, nx_mfd, (long)mapp_rb, 4, 0) != 4 || !cstreq(mapp_rb, "abcX")) {
            fail(267, "memfd O_APPEND overwrote instead of appending");
        }
        if (nx_map[0] != 'a' || nx_map[3] != 'X') {
            fail(267, "memfd MAP_SHARED lost coherence after truncate and regrow");
        }
        (void)sys2(NR_MUNMAP, (long)nx_map, 4096);
        (void)sys1(NR_CLOSE, nx_mfd);

        /* Writing to a closed AF_UNIX socketpair peer must return -EPIPE (-32) */
        if (sys3(NR_WRITE, sv[0], (long)"x", 1) != -32 /* -EPIPE */) {
            fail(267, "write to closed AF_UNIX peer did not return -EPIPE");
        }
        (void)sys1(NR_CLOSE, sv[0]);

        /* 5. Named AF_UNIX bind/listen/connect/accept4 + SO_PEERCRED + abstract SEQPACKET */
        (void)sys3(NR_UNLINKAT, -100, (long)"/run/ferric-l4.sock", 0);
        struct {
            uint16_t sun_family;
            char sun_path[108];
        } sun = {1 /* AF_UNIX */, "/run/ferric-l4.sock"};
        long srv = sys3(NR_SOCKET, 1, 1 | 02000000, 0);
        long cli = sys3(NR_SOCKET, 1, 1 | 02000000, 0);
        if (srv < 0 || cli < 0) {
            fail(268, "socket(AF_UNIX, SOCK_STREAM) failed");
        }
        if (sys3(NR_BIND, srv, (long)&sun, 2 + 19 + 1) != 0) {
            fail(269, "bind(/run/ferric-l4.sock) failed");
        }
        /* Pathname socket must appear as S_IFSOCK (0140000) via stat(2) */
        {
            struct linux_stat sock_st;
            if (sys4(NR_NEWFSTATAT, -100, (long)"/run/ferric-l4.sock", (long)&sock_st, 0) != 0 ||
                (sock_st.st_mode & 0170000) != 0140000) {
                fail(269, "bound pathname AF_UNIX socket did not report S_IFSOCK via stat");
            }
        }
        if (sys2(NR_LISTEN, srv, 4) != 0) {
            fail(270, "listen(AF_UNIX) failed");
        }
        if (sys3(NR_CONNECT, cli, (long)&sun, 2 + 19 + 1) != 0) {
            fail(271, "connect(/run/ferric-l4.sock) failed");
        }
        long acc = sys4(NR_ACCEPT4, srv, 0, 0, 02000000);
        if (acc < 0) {
            fail(272, "accept4(AF_UNIX) failed");
        }
        struct {
            int32_t pid;
            uint32_t uid;
            uint32_t gid;
        } peer_cred = {0, 0, 0};
        uint32_t cred_len = sizeof(peer_cred);
        if (sys5(NR_GETSOCKOPT, acc, 1 /* SOL_SOCKET */, 17 /* SO_PEERCRED */, (long)&peer_cred, (long)&cred_len) != 0 ||
            peer_cred.pid != self_pid) {
            fail(273, "getsockopt(SO_PEERCRED) failed");
        }
        if (sys3(NR_WRITE, cli, (long)"hello-ux", 8) != 8) {
            fail(274, "write on connected AF_UNIX socket failed");
        }
        char ux_rb[16] = {0};
        if (sys3(NR_READ, acc, (long)ux_rb, 8) != 8 || !cstreq(ux_rb, "hello-ux")) {
            fail(275, "read on accepted AF_UNIX socket mismatch");
        }
        (void)sys2(NR_SHUTDOWN, cli, 2 /* SHUT_RDWR */);
        (void)sys1(NR_CLOSE, acc);
        (void)sys1(NR_CLOSE, cli);
        (void)sys1(NR_CLOSE, srv);
        (void)sys3(NR_UNLINKAT, -100, (long)"/run/ferric-l4.sock", 0);

        /* Abstract namespace SOCK_SEQPACKET message boundary preservation */
        struct {
            uint16_t sun_family;
            char sun_path[108];
        } abs_sun = {1, {0}};
        const char *abs_name = "ferric-l4-seq";
        for (size_t i = 0; i < 13; i++) {
            abs_sun.sun_path[1 + i] = abs_name[i];
        }
        long seq_s = sys3(NR_SOCKET, 1, 5 | 02000000 /* SOCK_SEQPACKET */, 0);
        long seq_c = sys3(NR_SOCKET, 1, 5 | 02000000, 0);
        if (seq_s < 0 || seq_c < 0 ||
            sys3(NR_BIND, seq_s, (long)&abs_sun, 2 + 1 + 13) != 0 ||
            sys2(NR_LISTEN, seq_s, 4) != 0 ||
            sys3(NR_CONNECT, seq_c, (long)&abs_sun, 2 + 1 + 13) != 0) {
            fail(276, "abstract SOCK_SEQPACKET setup failed");
        }
        long seq_a = sys4(NR_ACCEPT4, seq_s, 0, 0, 02000000);
        if (seq_a < 0) {
            fail(277, "abstract SOCK_SEQPACKET accept4 failed");
        }
        if (sys3(NR_WRITE, seq_c, (long)"msg1", 4) != 4 ||
            sys3(NR_WRITE, seq_c, (long)"msg2", 4) != 4) {
            fail(278, "SEQPACKET write failed");
        }
        char srb[16] = {0};
        if (sys3(NR_READ, seq_a, (long)srb, sizeof(srb)) != 4 || !cstreq(srb, "msg1")) {
            fail(279, "SEQPACKET first message boundary broken");
        }
        srb[0] = srb[1] = srb[2] = srb[3] = srb[4] = 0;
        if (sys3(NR_READ, seq_a, (long)srb, sizeof(srb)) != 4 || !cstreq(srb, "msg2")) {
            fail(280, "SEQPACKET second message boundary broken");
        }
        (void)sys1(NR_CLOSE, seq_a);
        (void)sys1(NR_CLOSE, seq_c);
        (void)sys1(NR_CLOSE, seq_s);
    }

    /* --- Phase L5: /dev/input/event* (evdev), /dev/dri/card0 (DRM/KMS), st_rdev --- */
    {
        /* Character device st_rdev reporting across stat, fstat, and statx */
        struct linux_stat null_st;
        if (sys4(NR_NEWFSTATAT, -100, (long)"/dev/null", (long)&null_st, 0) != 0 ||
            (null_st.st_mode & 0170000) != 0020000 ||
            null_st.st_rdev != ((1ULL << 8) | 3ULL)) {
            fail(281, "stat(/dev/null) did not report S_IFCHR with st_rdev 1:3");
        }
        struct linux_stat zero_st;
        if (sys4(NR_NEWFSTATAT, -100, (long)"/dev/zero", (long)&zero_st, 0) != 0 ||
            zero_st.st_rdev != ((1ULL << 8) | 5ULL)) {
            fail(281, "stat(/dev/zero) did not report st_rdev 1:5");
        }
        struct linux_stat rand_st;
        if (sys4(NR_NEWFSTATAT, -100, (long)"/dev/random", (long)&rand_st, 0) != 0 ||
            rand_st.st_rdev != ((1ULL << 8) | 8ULL)) {
            fail(281, "stat(/dev/random) did not report st_rdev 1:8");
        }
        struct linux_stat urand_st;
        if (sys4(NR_NEWFSTATAT, -100, (long)"/dev/urandom", (long)&urand_st, 0) != 0 ||
            urand_st.st_rdev != ((1ULL << 8) | 9ULL)) {
            fail(281, "stat(/dev/urandom) did not report st_rdev 1:9");
        }
        /* Privileged write to /dev/urandom reseeds randd directly */
        long urand_fd = sys4(NR_OPENAT, -100, (long)"/dev/urandom", 1 | 02000000 /* O_WRONLY|O_CLOEXEC */, 0);
        if (urand_fd < 0 || sys3(NR_WRITE, urand_fd, (long)"ferric-seed", 11) != 11) {
            fail(281, "write(/dev/urandom) reseed failed");
        }
        (void)sys1(NR_CLOSE, urand_fd);

        /* /dev/input/event1 pointer EVIOCGABS(ABS_X) must report 0..=65535 */
        long ptr_fd = sys4(NR_OPENAT, -100, (long)"/dev/input/event1", 04000 | 02000000, 0);
        if (ptr_fd < 0) {
            fail(282, "open /dev/input/event1 failed");
        }
        int32_t abs_x_info[6] = {0};
        /* EVIOCGABS(0) = _IOR('E', 0x40, 24) = 0x80184540 */
        if (sys3(NR_IOCTL, ptr_fd, 0x80184540UL, (long)abs_x_info) != 0 ||
            abs_x_info[1] != 0 || abs_x_info[2] != 65535) {
            fail(282, "EVIOCGABS(ABS_X) did not report 0..=65535");
        }
        (void)sys1(NR_CLOSE, ptr_fd);

        /* /sys/class/input/event0/dev == "13:64\n" */
        if (read_text_file("/sys/class/input/event0/dev", l3buf, sizeof(l3buf)) <= 0 ||
            !cstrcontains(l3buf, "13:64")) {
            fail(282, "/sys/class/input/event0/dev did not contain 13:64");
        }

        /* /dev/input/event0 evdev stat, statx, EVIOCGVERSION, EVIOCGID, EVIOCGNAME,
         * EVIOCGBIT, EVIOCSCLOCKID, O_NONBLOCK -EAGAIN, blocking ppoll/read wakeup */
        long ev_rd = sys4(NR_OPENAT, -100, (long)"/dev/input/event0", 04000 | 02000000 /* O_RDONLY|O_NONBLOCK|O_CLOEXEC */, 0);
        long ev_wr = sys4(NR_OPENAT, -100, (long)"/dev/input/event0", 2 | 02000000 /* O_RDWR|O_CLOEXEC */, 0);
        if (ev_rd < 0 || ev_wr < 0) {
            fail(283, "open /dev/input/event0 failed");
        }
        struct linux_stat ev_st;
        if (sys2(NR_FSTAT, ev_rd, (long)&ev_st) != 0 ||
            (ev_st.st_mode & 0170000) != 0020000 ||
            ev_st.st_rdev != ((13ULL << 8) | 64ULL)) {
            fail(284, "fstat(/dev/input/event0) did not report S_IFCHR 13:64");
        }
        struct linux_statx ev_stx;
        if (sys5(NR_STATX, -100, (long)"/dev/input/event0", 0, 0x07ff, (long)&ev_stx) != 0 ||
            ev_stx.stx_rdev_major != 13 || ev_stx.stx_rdev_minor != 64) {
            fail(284, "statx(/dev/input/event0) did not report rdev 13:64");
        }
        uint32_t ev_ver = 0;
        /* EVIOCGVERSION = _IOR('E', 0x01, 4) = 0x80044501 */
        if (sys3(NR_IOCTL, ev_rd, 0x80044501UL, (long)&ev_ver) != 0 || ev_ver != 0x00010001u) {
            fail(285, "ioctl(EVIOCGVERSION) failed or returned unexpected version");
        }
        struct {
            uint16_t bustype;
            uint16_t vendor;
            uint16_t product;
            uint16_t version;
        } ev_id = {0, 0, 0, 0};
        /* EVIOCGID = _IOR('E', 0x02, 8) = 0x80084502 */
        if (sys3(NR_IOCTL, ev_rd, 0x80084502UL, (long)&ev_id) != 0 || ev_id.bustype != 6) {
            fail(286, "ioctl(EVIOCGID) failed");
        }
        char ev_name[32] = {0};
        /* EVIOCGNAME(32) = _IOC(_IOC_READ, 'E', 0x06, 32) = 0x80204506 */
        if (sys3(NR_IOCTL, ev_rd, 0x80204506UL, (long)ev_name) <= 0 ||
            !cstrcontains(ev_name, "Ferric Virtual Keyboard")) {
            fail(287, "ioctl(EVIOCGNAME) failed or mismatched");
        }
        uint8_t ev_bits[4] = {0};
        /* EVIOCGBIT(0, 4) = _IOC(_IOC_READ, 'E', 0x20, 4) = 0x80044520 */
        if (sys3(NR_IOCTL, ev_rd, 0x80044520UL, (long)ev_bits) != 4 || (ev_bits[0] & 0x02) == 0) {
            fail(288, "ioctl(EVIOCGBIT(0)) did not advertise EV_KEY");
        }
        /* EVIOCSCLOCKID = _IOW('E', 0xA0, 4) = 0x400445A0 */
        uint32_t bad_clk = 99;
        if (sys3(NR_IOCTL, ev_rd, 0x400445A0UL, (long)&bad_clk) != -22 /* -EINVAL */) {
            fail(288, "EVIOCSCLOCKID accepted invalid clock ID");
        }
        uint32_t rt_clk = 0; /* CLOCK_REALTIME */
        if (sys3(NR_IOCTL, ev_rd, 0x400445A0UL, (long)&rt_clk) != 0) {
            fail(288, "EVIOCSCLOCKID(CLOCK_REALTIME) failed");
        }
        struct {
            int64_t tv_sec;
            int64_t tv_usec;
            uint16_t type;
            uint16_t code;
            int32_t value;
        } in_ev = {12, 34, 1 /* EV_KEY */, 30 /* KEY_A */, 1}, out_ev = {0, 0, 0, 0, 0};
        if (sys3(NR_READ, ev_rd, (long)&out_ev, sizeof(out_ev)) != -11 /* -EAGAIN */) {
            fail(289, "empty /dev/input/event0 read did not return -EAGAIN");
        }
        if (sys3(NR_WRITE, ev_wr, (long)&in_ev, sizeof(in_ev)) != (long)sizeof(in_ev)) {
            fail(290, "write InputEvent to /dev/input/event0 failed");
        }
        struct {
            int32_t fd;
            int16_t events;
            int16_t revents;
        } ev_pfd[1] = {{(int32_t)ev_rd, 0x001 /* POLLIN */, 0}};
        struct {
            int64_t tv_sec;
            int64_t tv_nsec;
        } ev_to = {0, 0};
        if (sys5(NR_PPOLL, (long)ev_pfd, 1, (long)&ev_to, 0, 8) != 1 ||
            (ev_pfd[0].revents & 0x001) == 0) {
            fail(291, "ppoll on /dev/input/event0 did not report POLLIN");
        }
        if (sys3(NR_READ, ev_rd, (long)&out_ev, sizeof(out_ev)) != (long)sizeof(out_ev) ||
            out_ev.type != 1 || out_ev.code != 30 || out_ev.value != 1) {
            fail(292, "read InputEvent from /dev/input/event0 mismatch");
        }

        /* Blocking ppoll + blocking read (without O_NONBLOCK): child enters
         * wait BEFORE parent injects events, verifying post_fevent wakeup and
         * deferred blocking reads in devfsd. */
        int sync_p[2] = {-1, -1};
        if (sys2(NR_PIPE2, (long)sync_p, 02000000) != 0) {
            fail(292, "pipe2 for blocking evdev test failed");
        }
        long ev_blk = sys4(NR_OPENAT, -100, (long)"/dev/input/event0", 02000000 /* O_RDONLY|O_CLOEXEC (blocking) */, 0);
        if (ev_blk < 0) {
            fail(292, "open blocking /dev/input/event0 failed");
        }
        long ev_child = sys5(NR_CLONE, 17 /* SIGCHLD */, 0, 0, 0, 0);
        if (ev_child < 0) {
            fail(292, "clone for blocking evdev test failed");
        }
        if (ev_child == 0) {
            (void)sys1(NR_CLOSE, sync_p[0]);
            /* Signal parent we are about to block in ppoll */
            (void)sys3(NR_WRITE, sync_p[1], (long)"1", 1);
            struct {
                int32_t fd;
                int16_t events;
                int16_t revents;
            } bpfd[1] = {{(int32_t)ev_blk, 0x001 /* POLLIN */, 0}};
            struct {
                int64_t tv_sec;
                int64_t tv_nsec;
            } bto = {2, 0};
            if (sys5(NR_PPOLL, (long)bpfd, 1, (long)&bto, 0, 8) != 1 ||
                (bpfd[0].revents & 0x001) == 0) {
                sys1(NR_EXIT_GROUP, 11);
            }
            struct {
                int64_t tv_sec;
                int64_t tv_usec;
                uint16_t type;
                uint16_t code;
                int32_t value;
            } bev = {0, 0, 0, 0, 0};
            if (sys3(NR_READ, ev_blk, (long)&bev, sizeof(bev)) != (long)sizeof(bev) ||
                bev.code != 31) {
                sys1(NR_EXIT_GROUP, 12);
            }
            /* Signal parent we are about to block directly in read() */
            (void)sys3(NR_WRITE, sync_p[1], (long)"2", 1);
            if (sys3(NR_READ, ev_blk, (long)&bev, sizeof(bev)) != (long)sizeof(bev) ||
                bev.code != 32) {
                sys1(NR_EXIT_GROUP, 13);
            }
            sys1(NR_EXIT_GROUP, 0);
        }
        (void)sys1(NR_CLOSE, sync_p[1]);
        char sync_b = 0;
        if (sys3(NR_READ, sync_p[0], (long)&sync_b, 1) != 1 || sync_b != '1') {
            fail(292, "blocking evdev sync 1 failed");
        }
        struct {
            int64_t tv_sec;
            int64_t tv_usec;
            uint16_t type;
            uint16_t code;
            int32_t value;
        } ev_sleep_req = {0, 0, 1, 31, 1};
        struct {
            int64_t tv_sec;
            int64_t tv_nsec;
        } short_nap = {0, 20000000L /* 20ms */};
        (void)sys5(NR_PPOLL, 0, 0, (long)&short_nap, 0, 8);
        if (sys3(NR_WRITE, ev_wr, (long)&ev_sleep_req, sizeof(ev_sleep_req)) != (long)sizeof(ev_sleep_req)) {
            fail(292, "parent evdev write 1 failed");
        }
        if (sys3(NR_READ, sync_p[0], (long)&sync_b, 1) != 1 || sync_b != '2') {
            fail(292, "blocking evdev sync 2 failed");
        }
        (void)sys5(NR_PPOLL, 0, 0, (long)&short_nap, 0, 8);
        ev_sleep_req.code = 32;
        if (sys3(NR_WRITE, ev_wr, (long)&ev_sleep_req, sizeof(ev_sleep_req)) != (long)sizeof(ev_sleep_req)) {
            fail(292, "parent evdev write 2 failed");
        }
        int ev_wstatus = 0;
        if (sys4(NR_WAIT4, ev_child, (long)&ev_wstatus, 0, 0) != ev_child ||
            ((ev_wstatus >> 8) & 0xff) != 0) {
            fail(292, "blocking evdev child ppoll/read test failed");
        }
        (void)sys1(NR_CLOSE, sync_p[0]);
        (void)sys1(NR_CLOSE, ev_blk);
        (void)sys1(NR_CLOSE, ev_rd);
        (void)sys1(NR_CLOSE, ev_wr);

        /* /dev/dri/card0 DRM/KMS ioctl + dumb buffer mmap + page flip (runs whenever a display driver is active) */
        long drm_fd = sys4(NR_OPENAT, -100, (long)"/dev/dri/card0", 2 | 02000000 /* O_RDWR|O_CLOEXEC */, 0);
        if (drm_fd >= 0) {
            struct linux_stat drm_st;
            if (sys2(NR_FSTAT, drm_fd, (long)&drm_st) != 0 ||
                (drm_st.st_mode & 0170000) != 0020000 ||
                (drm_st.st_rdev >> 8) != 226ULL) {
                fail(293, "fstat(/dev/dri/card0) did not report S_IFCHR major 226");
            }
            /* Unsupported DRM ioctl (MODE_SET_PROPERTY 0xAB) must return -EOPNOTSUPP (-95) */
            uint8_t dummy_prop[16] = {0};
            if (sys3(NR_IOCTL, drm_fd, 0xC01064ABUL, (long)dummy_prop) != -95 /* -EOPNOTSUPP */) {
                fail(293, "unimplemented DRM_IOCTL_MODE_SET_PROPERTY did not return -EOPNOTSUPP");
            }
            char drm_name[32] = {0};
            char drm_date[32] = {0};
            char drm_desc[64] = {0};
            struct {
                int32_t major;
                int32_t minor;
                int32_t patchlevel;
                int32_t _pad;
                uint64_t name_len;
                uint64_t name;
                uint64_t date_len;
                uint64_t date;
                uint64_t desc_len;
                uint64_t desc;
            } dver = {0, 0, 0, 0, sizeof(drm_name), (uint64_t)(uintptr_t)drm_name,
                      sizeof(drm_date), (uint64_t)(uintptr_t)drm_date,
                      sizeof(drm_desc), (uint64_t)(uintptr_t)drm_desc};
            /* DRM_IOCTL_VERSION = _IOWR('d', 0x00, 64) = 0xC0406400 */
            if (sys3(NR_IOCTL, drm_fd, 0xC0406400UL, (long)&dver) != 0 || dver.name_len == 0) {
                fail(294, "DRM_IOCTL_VERSION on /dev/dri/card0 failed");
            }
            struct {
                uint64_t capability;
                uint64_t value;
            } dcap = {1 /* DRM_CAP_DUMB_BUFFER */, 0};
            /* DRM_IOCTL_GET_CAP = _IOWR('d', 0x0C, 16) = 0xC010640C */
            if (sys3(NR_IOCTL, drm_fd, 0xC010640CUL, (long)&dcap) != 0 || dcap.value != 1) {
                fail(295, "DRM_IOCTL_GET_CAP(DUMB_BUFFER) did not return 1");
            }
            struct {
                uint32_t height;
                uint32_t width;
                uint32_t bpp;
                uint32_t flags;
                uint32_t handle;
                uint32_t pitch;
                uint64_t size;
            } cdumb = {64, 64, 32, 0, 0, 0, 0};
            /* DRM_IOCTL_MODE_CREATE_DUMB = _IOWR('d', 0xB2, 32) = 0xC02064B2 */
            if (sys3(NR_IOCTL, drm_fd, 0xC02064B2UL, (long)&cdumb) != 0 ||
                cdumb.handle == 0 || cdumb.size < 64 * 64 * 4) {
                fail(296, "DRM_IOCTL_MODE_CREATE_DUMB failed");
            }
            struct {
                uint32_t handle;
                uint32_t pad;
                uint64_t offset;
            } mdumb = {cdumb.handle, 0, 0};
            /* DRM_IOCTL_MODE_MAP_DUMB = _IOWR('d', 0xB3, 16) = 0xC01064B3 */
            if (sys3(NR_IOCTL, drm_fd, 0xC01064B3UL, (long)&mdumb) != 0 || mdumb.offset == 0) {
                fail(297, "DRM_IOCTL_MODE_MAP_DUMB failed");
            }
            uint32_t *fb_px = (uint32_t *)sys6(
                NR_MMAP, 0, (long)cdumb.size, 3 /* PROT_READ|PROT_WRITE */, 1 /* MAP_SHARED */, drm_fd, (long)mdumb.offset
            );
            if ((long)fb_px < 0 && (long)fb_px >= -4095) {
                fail(298, "mmap of DRM dumb buffer failed");
            }
            fb_px[0] = 0x00FF5500u;
            if (fb_px[0] != 0x00FF5500u) {
                fail(299, "DRM dumb buffer write/readback failed");
            }
            /* Query KMS resources and exercise MODE_ADDFB + MODE_PAGE_FLIP + flip event read */
            uint32_t fb_ids[8] = {0}, crtc_ids[8] = {0}, conn_ids[8] = {0}, enc_ids[8] = {0};
            struct {
                uint64_t fb_id_ptr;
                uint64_t crtc_id_ptr;
                uint64_t connector_id_ptr;
                uint64_t encoder_id_ptr;
                uint32_t count_fbs;
                uint32_t count_crtcs;
                uint32_t count_connectors;
                uint32_t count_encoders;
                uint32_t min_width;
                uint32_t max_width;
                uint32_t min_height;
                uint32_t max_height;
            } cres = {
                (uint64_t)(uintptr_t)fb_ids,
                (uint64_t)(uintptr_t)crtc_ids,
                (uint64_t)(uintptr_t)conn_ids,
                (uint64_t)(uintptr_t)enc_ids,
                8, 8, 8, 8, 0, 0, 0, 0
            };
            /* DRM_IOCTL_MODE_GETRESOURCES = _IOWR('d', 0xA0, 64) = 0xC04064A0 */
            if (sys3(NR_IOCTL, drm_fd, 0xC04064A0UL, (long)&cres) == 0 &&
                cres.count_crtcs > 0 && cres.count_connectors > 0) {
                struct {
                    uint32_t fb_id;
                    uint32_t width;
                    uint32_t height;
                    uint32_t pitch;
                    uint32_t bpp;
                    uint32_t depth;
                    uint32_t handle;
                } addfb = {0, 64, 64, cdumb.pitch, 32, 24, cdumb.handle};
                /* DRM_IOCTL_MODE_ADDFB = _IOWR('d', 0xAE, 28) = 0xC01C64AE */
                if (sys3(NR_IOCTL, drm_fd, 0xC01C64AEUL, (long)&addfb) == 0 && addfb.fb_id != 0) {
                    struct {
                        uint32_t crtc_id;
                        uint32_t fb_id;
                        uint32_t flags;
                        uint32_t reserved;
                        uint64_t user_data;
                    } flip = {crtc_ids[0], addfb.fb_id, 1 /* DRM_MODE_PAGE_FLIP_EVENT */, 0, 0x1122334455667788ULL};
                    /* Unconfigured CRTC must reject MODE_PAGE_FLIP with -EINVAL (-22) */
                    long uncfg_flip = sys3(NR_IOCTL, drm_fd, 0xC01864B0UL, (long)&flip);
                    if (uncfg_flip != -22 /* -EINVAL */ && uncfg_flip != -13 /* -EACCES */) {
                        fail(299, "MODE_PAGE_FLIP on unconfigured CRTC did not fail cleanly");
                    }
                    /* Probe connector modes, configure CRTC via MODE_SETCRTC, then flip
                     * and check CLOCK_MONOTONIC timestamp bracket. */
                    uint8_t mode_buf[68 * 4] = {0};
                    uint32_t enc_buf[4] = {0};
                    uint32_t prop_buf[8] = {0};
                    uint64_t pval_buf[8] = {0};
                    struct {
                        uint64_t encoders_ptr;
                        uint64_t modes_ptr;
                        uint64_t props_ptr;
                        uint64_t prop_values_ptr;
                        uint32_t count_modes;
                        uint32_t count_props;
                        uint32_t count_encoders;
                        uint32_t encoder_id;
                        uint32_t connector_id;
                        uint32_t connector_type;
                        uint32_t connector_type_id;
                        uint32_t connection;
                        uint32_t mm_width;
                        uint32_t mm_height;
                        uint32_t subpixel;
                        uint32_t pad;
                    } gconn = {
                        (uint64_t)(uintptr_t)enc_buf,
                        (uint64_t)(uintptr_t)mode_buf,
                        (uint64_t)(uintptr_t)prop_buf,
                        (uint64_t)(uintptr_t)pval_buf,
                        4, 8, 4, 0, conn_ids[0], 0, 0, 0, 0, 0, 0, 0
                    };
                    /* DRM_IOCTL_MODE_GETCONNECTOR = _IOWR('d', 0xA7, 80) = 0xC05064A7 */
                    if (sys3(NR_IOCTL, drm_fd, 0xC05064A7UL, (long)&gconn) == 0 && gconn.count_modes > 0) {
                        struct {
                            uint64_t set_connectors_ptr;
                            uint32_t count_connectors;
                            uint32_t crtc_id;
                            uint32_t fb_id;
                            uint32_t x;
                            uint32_t y;
                            uint32_t gamma_size;
                            uint32_t mode_valid;
                            uint8_t mode[68];
                        } scrtc;
                        for (size_t i = 0; i < sizeof(scrtc); i++) {
                            ((uint8_t *)&scrtc)[i] = 0;
                        }
                        scrtc.set_connectors_ptr = (uint64_t)(uintptr_t)&conn_ids[0];
                        scrtc.count_connectors = 1;
                        scrtc.crtc_id = crtc_ids[0];
                        scrtc.fb_id = addfb.fb_id;
                        scrtc.mode_valid = 1;
                        for (size_t i = 0; i < 68; i++) {
                            scrtc.mode[i] = mode_buf[i];
                        }
                        /* DRM_IOCTL_MODE_SETCRTC = _IOWR('d', 0xA2, 104) = 0xC06864A2 */
                        if (sys3(NR_IOCTL, drm_fd, 0xC06864A2UL, (long)&scrtc) == 0) {
                            struct {
                                int64_t tv_sec;
                                int64_t tv_nsec;
                            } t_before = {0, 0}, t_after = {0, 0};
                            (void)sys2(NR_CLOCK_GETTIME, 1 /* CLOCK_MONOTONIC */, (long)&t_before);
                            long flip_rc = sys3(NR_IOCTL, drm_fd, 0xC01864B0UL, (long)&flip);
                            if (flip_rc == 0) {
                                struct {
                                    uint32_t type;
                                    uint32_t length;
                                    uint64_t user_data;
                                    uint32_t tv_sec;
                                    uint32_t tv_usec;
                                    uint32_t sequence;
                                    uint32_t crtc_id;
                                } vbl = {0, 0, 0, 0, 0, 0, 0};
                                if (sys3(NR_READ, drm_fd, (long)&vbl, sizeof(vbl)) != (long)sizeof(vbl) ||
                                    vbl.type != 2 /* DRM_EVENT_FLIP_COMPLETE */ ||
                                    vbl.user_data != 0x1122334455667788ULL) {
                                    fail(299, "DRM_EVENT_FLIP_COMPLETE readback failed");
                                }
                                (void)sys2(NR_CLOCK_GETTIME, 1 /* CLOCK_MONOTONIC */, (long)&t_after);
                                uint64_t ev_us = (uint64_t)vbl.tv_sec * 1000000ULL + (uint64_t)vbl.tv_usec;
                                uint64_t lo_us = (uint64_t)t_before.tv_sec * 1000000ULL + (uint64_t)(t_before.tv_nsec / 1000);
                                uint64_t hi_us = (uint64_t)t_after.tv_sec * 1000000ULL + (uint64_t)(t_after.tv_nsec / 1000) + 1000ULL;
                                if (ev_us + 1000ULL < lo_us || ev_us > hi_us) {
                                    fail(299, "DRM flip completion timestamp outside CLOCK_MONOTONIC bracket");
                                }
                            } else if (flip_rc != -13 /* -EACCES on inactive VT */) {
                                fail(299, "DRM_IOCTL_MODE_PAGE_FLIP returned unexpected error");
                            }
                        }
                    }
                    uint32_t rm_id = addfb.fb_id;
                    (void)sys3(NR_IOCTL, drm_fd, 0xC00464AFUL, (long)&rm_id);
                }
            }
            (void)sys2(NR_MUNMAP, (long)fb_px, (long)cdumb.size);
            uint32_t ddumb_handle = cdumb.handle;
            /* DRM_IOCTL_MODE_DESTROY_DUMB = _IOWR('d', 0xB4, 4) = 0xC00464B4 */
            if (sys3(NR_IOCTL, drm_fd, 0xC00464B4UL, (long)&ddumb_handle) != 0) {
                fail(300, "DRM_IOCTL_MODE_DESTROY_DUMB failed");
            }
            (void)sys1(NR_CLOSE, drm_fd);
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
