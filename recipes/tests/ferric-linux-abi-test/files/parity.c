/*
 * Freestanding Linux ELF64 behavioral parity probe (x86_64 and aarch64).
 *
 * The exact same static binary runs unmodified on BOTH native Linux (CI host)
 * and Ferric Oxide KVM (via `ferric-linux-abi-test`), verifying behavioral
 * parity across core syscalls, signals, epoll/EPOLLET/EPOLLONESHOT, eventfd,
 * timerfd, signalfd, memfd sealing/mmap, AF_UNIX + SCM_RIGHTS + SO_PEERCRED,
 * /proc/self/status, and /dev/null st_rdev.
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
#define NR_MMAP 9
#define NR_MPROTECT 10
#define NR_MUNMAP 11
#define NR_RT_SIGPROCMASK 14
#define NR_GETPID 39
#define NR_SOCKET 41
#define NR_CONNECT 42
#define NR_SENDMSG 46
#define NR_RECVMSG 47
#define NR_BIND 49
#define NR_LISTEN 50
#define NR_SOCKETPAIR 53
#define NR_GETSOCKOPT 55
#define NR_CLONE 56
#define NR_WAIT4 61
#define NR_KILL 62
#define NR_UNAME 63
#define NR_FCNTL 72
#define NR_FTRUNCATE 77
#define NR_GETTID 186
#define NR_EXIT_GROUP 231
#define NR_EPOLL_CTL 233
#define NR_OPENAT 257
#define NR_NEWFSTATAT 262
#define NR_PPOLL 271
#define NR_EPOLL_PWAIT 281
#define NR_TIMERFD_CREATE 283
#define NR_TIMERFD_SETTIME 286
#define NR_ACCEPT4 288
#define NR_SIGNALFD4 289
#define NR_EVENTFD2 290
#define NR_EPOLL_CREATE1 291
#define NR_PIPE2 293
#define NR_MEMFD_CREATE 319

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
    int64_t st_atime_s;
    int64_t st_atime_ns;
    int64_t st_mtime_s;
    int64_t st_mtime_ns;
    int64_t st_ctime_s;
    int64_t st_ctime_ns;
    int64_t _unused[3];
};

struct __attribute__((packed)) linux_epoll_event {
    uint32_t events;
    uint64_t data;
};

static inline long sys6(long nr, long a1, long a2, long a3, long a4, long a5, long a6) {
    long ret;
    register long r10 __asm__("r10") = a4;
    register long r8 __asm__("r8") = a5;
    register long r9 __asm__("r9") = a6;
    __asm__ volatile(
        "syscall"
        : "=a"(ret)
        : "a"(nr), "D"(a1), "S"(a2), "d"(a3), "r"(r10), "r"(r8), "r"(r9)
        : "rcx", "r11", "memory"
    );
    return ret;
}
#elif defined(__aarch64__)
#define NR_EPOLL_CREATE1 20
#define NR_EPOLL_CTL 21
#define NR_EPOLL_PWAIT 22
#define NR_EVENTFD2 19
#define NR_FCNTL 25
#define NR_FTRUNCATE 46
#define NR_OPENAT 56
#define NR_CLOSE 57
#define NR_PIPE2 59
#define NR_READ 63
#define NR_WRITE 64
#define NR_PPOLL 73
#define NR_SIGNALFD4 74
#define NR_NEWFSTATAT 79
#define NR_TIMERFD_CREATE 85
#define NR_TIMERFD_SETTIME 86
#define NR_EXIT_GROUP 94
#define NR_KILL 129
#define NR_RT_SIGPROCMASK 135
#define NR_UNAME 160
#define NR_GETPID 172
#define NR_GETTID 178
#define NR_SOCKET 198
#define NR_SOCKETPAIR 199
#define NR_BIND 200
#define NR_LISTEN 201
#define NR_CONNECT 203
#define NR_GETSOCKOPT 209
#define NR_SENDMSG 211
#define NR_RECVMSG 212
#define NR_MUNMAP 215
#define NR_CLONE 220
#define NR_MMAP 222
#define NR_MPROTECT 226
#define NR_ACCEPT4 242
#define NR_WAIT4 260
#define NR_MEMFD_CREATE 279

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
    int64_t st_atime_s;
    int64_t st_atime_ns;
    int64_t st_mtime_s;
    int64_t st_mtime_ns;
    int64_t st_ctime_s;
    int64_t st_ctime_ns;
    uint32_t _unused[2];
};

struct linux_epoll_event {
    uint32_t events;
    uint32_t _pad;
    uint64_t data;
};

static inline long sys6(long nr, long a1, long a2, long a3, long a4, long a5, long a6) {
    register long x8 __asm__("x8") = nr;
    register long x0 __asm__("x0") = a1;
    register long x1 __asm__("x1") = a2;
    register long x2 __asm__("x2") = a3;
    register long x3 __asm__("x3") = a4;
    register long x4 __asm__("x4") = a5;
    register long x5 __asm__("x5") = a6;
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

static inline long sys1(long nr, long a1) { return sys6(nr, a1, 0, 0, 0, 0, 0); }
static inline long sys2(long nr, long a1, long a2) { return sys6(nr, a1, a2, 0, 0, 0, 0); }
static inline long sys3(long nr, long a1, long a2, long a3) { return sys6(nr, a1, a2, a3, 0, 0, 0); }
static inline long sys4(long nr, long a1, long a2, long a3, long a4) { return sys6(nr, a1, a2, a3, a4, 0, 0); }
static inline long sys5(long nr, long a1, long a2, long a3, long a4, long a5) { return sys6(nr, a1, a2, a3, a4, a5, 0); }

struct iovec {
    void *iov_base;
    size_t iov_len;
};

static size_t cstrlen(const char *s) {
    size_t n = 0;
    while (s[n]) n++;
    return n;
}

static int cstreq(const char *a, const char *b) {
    while (*a && *a == *b) { a++; b++; }
    return *a == *b;
}

static int cstrcontains(const char *hay, const char *needle) {
    size_t nlen = cstrlen(needle);
    if (nlen == 0) return 1;
    for (size_t i = 0; hay[i]; i++) {
        size_t j = 0;
        while (j < nlen && hay[i + j] == needle[j]) j++;
        if (j == nlen) return 1;
    }
    return 0;
}

static void fail(int code, const char *msg) {
    (void)sys3(NR_WRITE, 2, (long)"PARITY_FAIL: ", 13);
    (void)sys3(NR_WRITE, 2, (long)msg, (long)cstrlen(msg));
    (void)sys3(NR_WRITE, 2, (long)"\n", 1);
    sys1(NR_EXIT_GROUP, code);
    for (;;) {}
}

void parity_main(void) {
    /* 1. Identity & uname */
    long pid = sys1(NR_GETPID, 0);
    long tid = sys1(NR_GETTID, 0);
    if (pid <= 0 || tid != pid) fail(1, "getpid/gettid mismatch");

    char uts[390] = {0};
    if (sys1(NR_UNAME, (long)uts) != 0 || uts[0] == '\0') fail(2, "uname failed");

    /* 2. Anonymous mmap + mprotect + munmap */
    char *anon = (char *)sys6(NR_MMAP, 0, 4096, 3, 0x22 /* MAP_PRIVATE|MAP_ANONYMOUS */, -1, 0);
    if ((long)anon < 0 && (long)anon >= -4095) fail(3, "mmap anonymous failed");
    anon[0] = 'P';
    if (sys3(NR_MPROTECT, (long)anon, 4096, 1 /* PROT_READ */) != 0 || anon[0] != 'P') {
        fail(4, "mprotect failed");
    }
    if (sys2(NR_MUNMAP, (long)anon, 4096) != 0) fail(5, "munmap failed");

    /* 3. pipe2 + EPOLLET isolation + EPOLLONESHOT */
    int pa[2] = {-1, -1}, pb[2] = {-1, -1};
    if (sys2(NR_PIPE2, (long)pa, 02000000) != 0 || sys2(NR_PIPE2, (long)pb, 02000000) != 0) {
        fail(6, "pipe2 failed");
    }
    long ep = sys1(NR_EPOLL_CREATE1, 02000000);
    if (ep < 0) fail(7, "epoll_create1 failed");
    struct linux_epoll_event ev_a = {0};
    ev_a.events = 0x001u | 0x80000000u; /* EPOLLIN | EPOLLET */
    ev_a.data = 0x1111ULL;
    if (sys4(NR_EPOLL_CTL, ep, 1, pa[0], (long)&ev_a) != 0) fail(8, "epoll_ctl ADD pipe failed");
    if (sys3(NR_WRITE, pa[1], (long)"A", 1) != 1) fail(9, "pipe A write failed");
    struct linux_epoll_event out[4];
    if (sys6(NR_EPOLL_PWAIT, ep, (long)out, 4, 0, 0, 8) != 1 || out[0].data != 0x1111ULL) {
        fail(10, "epoll_pwait initial pipe A edge failed");
    }
    if (sys3(NR_WRITE, pb[1], (long)"B", 1) != 1) fail(11, "pipe B write failed");
    if (sys6(NR_EPOLL_PWAIT, ep, (long)out, 4, 0, 0, 8) != 0) {
        fail(12, "unrelated pipe B write caused spurious EPOLLET edge");
    }
    char ch = 0;
    if (sys3(NR_READ, pa[0], (long)&ch, 1) != 1 || ch != 'A') fail(13, "pipe A read failed");
    if (sys3(NR_WRITE, pa[1], (long)"C", 1) != 1) fail(14, "pipe A refill failed");
    if (sys6(NR_EPOLL_PWAIT, ep, (long)out, 4, 0, 0, 8) != 1 || out[0].data != 0x1111ULL) {
        fail(15, "pipe A EPOLLET refill edge missed");
    }
    (void)sys1(NR_CLOSE, pa[0]); (void)sys1(NR_CLOSE, pa[1]);
    (void)sys1(NR_CLOSE, pb[0]); (void)sys1(NR_CLOSE, pb[1]);

    /* 4. eventfd2 + timerfd */
    long efd = sys2(NR_EVENTFD2, 0, 02000000 | 04000);
    if (efd < 0) fail(16, "eventfd2 failed");
    uint64_t val = 7, rval = 0;
    if (sys3(NR_READ, efd, (long)&rval, 8) != -11) fail(17, "empty eventfd did not return -EAGAIN");
    if (sys3(NR_WRITE, efd, (long)&val, 8) != 8) fail(18, "eventfd write failed");
    if (sys3(NR_READ, efd, (long)&rval, 8) != 8 || rval != 7) fail(19, "eventfd read mismatch");
    (void)sys1(NR_CLOSE, efd);

    long tfd = sys2(NR_TIMERFD_CREATE, 1 /* CLOCK_MONOTONIC */, 02000000 | 04000);
    if (tfd < 0) fail(20, "timerfd_create failed");
    struct { int64_t isec, insec, vsec, vnsec; } its = {0, 0, 0, 5000000};
    if (sys4(NR_TIMERFD_SETTIME, tfd, 0, (long)&its, 0) != 0) fail(21, "timerfd_settime failed");
    struct linux_epoll_event ev_t = {0};
    ev_t.events = 0x001u | 0x40000000u; /* EPOLLIN | EPOLLONESHOT */
    ev_t.data = 0x2222ULL;
    if (sys4(NR_EPOLL_CTL, ep, 1, tfd, (long)&ev_t) != 0) fail(22, "epoll_ctl ADD timerfd failed");
    if (sys6(NR_EPOLL_PWAIT, ep, (long)out, 4, 2000, 0, 8) != 1 || out[0].data != 0x2222ULL) {
        fail(23, "epoll_pwait timerfd failed");
    }
    if (sys6(NR_EPOLL_PWAIT, ep, (long)out, 4, 0, 0, 8) != 0) {
        fail(24, "EPOLLONESHOT did not disarm timerfd");
    }
    uint64_t ticks = 0;
    if (sys3(NR_READ, tfd, (long)&ticks, 8) != 8 || ticks < 1) fail(25, "timerfd read failed");
    (void)sys1(NR_CLOSE, tfd);
    (void)sys1(NR_CLOSE, ep);

    /* 5. signalfd4 + ppoll */
    uint64_t smask = 1ULL << (10 - 1), old_mask = 0;
    if (sys4(NR_RT_SIGPROCMASK, 0 /* SIG_BLOCK */, (long)&smask, (long)&old_mask, 8) != 0) {
        fail(26, "sigprocmask failed");
    }
    long sfd = sys4(NR_SIGNALFD4, -1, (long)&smask, 8, 02000000 | 04000);
    if (sfd < 0) fail(27, "signalfd4 failed");
    if (sys2(NR_KILL, pid, 10) != 0) fail(28, "kill(SIGUSR1) failed");
    struct { int32_t fd; int16_t events; int16_t revents; } pfd[1] = {{(int32_t)sfd, 1, 0}};
    struct { int64_t sec, nsec; } pto = {0, 100000000};
    if (sys5(NR_PPOLL, (long)pfd, 1, (long)&pto, 0, 8) != 1 || (pfd[0].revents & 1) == 0) {
        fail(29, "ppoll signalfd4 failed");
    }
    uint8_t sinfo[128] = {0};
    if (sys3(NR_READ, sfd, (long)sinfo, sizeof(sinfo)) != 128) fail(30, "signalfd4 read failed");
    uint32_t signo = (uint32_t)sinfo[0] | ((uint32_t)sinfo[1] << 8) |
                     ((uint32_t)sinfo[2] << 16) | ((uint32_t)sinfo[3] << 24);
    if (signo != 10) fail(31, "signalfd4 ssi_signo != SIGUSR1");
    (void)sys1(NR_CLOSE, sfd);
    (void)sys4(NR_RT_SIGPROCMASK, 2 /* SIG_SETMASK */, (long)&old_mask, 0, 8);

    /* 6. memfd_create + seals + MAP_SHARED + MAP_PRIVATE + AF_UNIX SCM_RIGHTS + fork */
    long mfd = sys2(NR_MEMFD_CREATE, (long)"parity-mfd", 1 | 2);
    if (mfd < 0 || sys2(NR_FTRUNCATE, mfd, 4096) != 0) fail(32, "memfd_create/ftruncate failed");
    if (sys3(NR_FCNTL, mfd, 1033, 2 | 4) != 0 || sys3(NR_FCNTL, mfd, 1034, 0) != (2 | 4)) {
        fail(33, "memfd seals failed");
    }
    char *smap = (char *)sys6(NR_MMAP, 0, 4096, 3, 1 /* MAP_SHARED */, mfd, 0);
    if ((long)smap < 0 && (long)smap >= -4095) fail(34, "memfd MAP_SHARED failed");
    smap[0] = 'O'; smap[1] = 'K'; smap[2] = '\0';
    if (sys3(NR_FCNTL, mfd, 1033, 8 /* F_SEAL_WRITE */) != -16) {
        fail(35, "F_SEAL_WRITE did not fail with -EBUSY while mapped writable");
    }
    char *pmap = (char *)sys6(NR_MMAP, 0, 4096, 3, 2 /* MAP_PRIVATE */, mfd, 0);
    if ((long)pmap < 0 && (long)pmap >= -4095) fail(36, "memfd MAP_PRIVATE failed");
    if (pmap[0] != 'O' || pmap[1] != 'K') fail(37, "memfd MAP_PRIVATE content mismatch");
    pmap[0] = 'X';
    if (smap[0] != 'O') fail(38, "memfd MAP_PRIVATE mutated shared backing");
    (void)sys2(NR_MUNMAP, (long)pmap, 4096);

    int sv[2] = {-1, -1};
    if (sys4(NR_SOCKETPAIR, 1, 1 | 02000000, 0, (long)sv) != 0) fail(39, "socketpair failed");
    long cpid = sys5(NR_CLONE, 17 /* SIGCHLD */, 0, 0, 0, 0);
    if (cpid < 0) fail(40, "fork failed");
    if (cpid == 0) {
        (void)sys1(NR_CLOSE, sv[0]);
        (void)sys1(NR_CLOSE, mfd);
        char rb[4] = {0};
        struct iovec riov = {rb, sizeof(rb)};
        union { uint8_t b[32]; uint64_t a; } cb = {{0}};
        struct {
            void *n; uint32_t nl; uint32_t p0;
            struct iovec *iv; size_t il;
            void *c; size_t cl; int32_t f; int32_t p1;
        } rm = {NULL, 0, 0, &riov, 1, cb.b, sizeof(cb.b), 0, 0};
        if (sys3(NR_RECVMSG, sv[1], (long)&rm, 0) != 1 || rb[0] != '!') sys1(NR_EXIT_GROUP, 61);
        int32_t rfd = -1;
        for (size_t i = 0; i < 4; i++) ((uint8_t *)&rfd)[i] = cb.b[16 + i];
        if (rfd < 0) sys1(NR_EXIT_GROUP, 62);
        char *cm = (char *)sys6(NR_MMAP, 0, 4096, 3, 1, rfd, 0);
        if ((long)cm < 0 && (long)cm >= -4095) sys1(NR_EXIT_GROUP, 63);
        cm[32] = 'C'; cm[33] = 'H'; cm[34] = '\0';
        (void)sys2(NR_MUNMAP, (long)cm, 4096);
        (void)sys1(NR_CLOSE, rfd);
        (void)sys1(NR_CLOSE, sv[1]);
        sys1(NR_EXIT_GROUP, 0);
    }
    (void)sys1(NR_CLOSE, sv[1]);
    char sb[1] = {'!'};
    struct iovec siov = {sb, 1};
    union { uint8_t b[24]; uint64_t a; } sc = {{0}};
    uint64_t clen = 20; int32_t clvl = 1, ctyp = 1, sfd32 = (int32_t)mfd;
    for (size_t i = 0; i < 8; i++) sc.b[i] = ((const uint8_t *)&clen)[i];
    for (size_t i = 0; i < 4; i++) sc.b[8 + i] = ((const uint8_t *)&clvl)[i];
    for (size_t i = 0; i < 4; i++) sc.b[12 + i] = ((const uint8_t *)&ctyp)[i];
    for (size_t i = 0; i < 4; i++) sc.b[16 + i] = ((const uint8_t *)&sfd32)[i];
    struct {
        void *n; uint32_t nl; uint32_t p0;
        struct iovec *iv; size_t il;
        void *c; size_t cl; int32_t f; int32_t p1;
    } sm = {NULL, 0, 0, &siov, 1, sc.b, 20, 0, 0};
    if (sys3(NR_SENDMSG, sv[0], (long)&sm, 0) != 1) fail(41, "sendmsg SCM_RIGHTS failed");
    int wstatus = 0;
    if (sys4(NR_WAIT4, cpid, (long)&wstatus, 0, 0) != cpid || wstatus != 0) {
        fail(42, "SCM_RIGHTS child failed");
    }
    if (!cstreq(smap + 32, "CH")) fail(43, "parent missed child MAP_SHARED write");
    if (sys3(NR_MPROTECT, (long)smap, 4096, 1) != 0) fail(44, "mprotect(PROT_READ) memfd failed");
    (void)sys2(NR_MUNMAP, (long)smap, 4096);
    if (sys3(NR_FCNTL, mfd, 1033, 8 /* F_SEAL_WRITE */) != 0) {
        fail(45, "F_SEAL_WRITE failed after unmap");
    }
    (void)sys1(NR_CLOSE, mfd);
    (void)sys1(NR_CLOSE, sv[0]);

    /* 7. Abstract AF_UNIX SOCK_SEQPACKET + SO_PEERCRED */
    struct { uint16_t fam; char path[108]; } asun = {1, {0}};
    const char *aname = "ferric-parity-seq";
    for (size_t i = 0; i < 17; i++) asun.path[1 + i] = aname[i];
    long ss = sys3(NR_SOCKET, 1, 5 | 02000000, 0);
    long sc_fd = sys3(NR_SOCKET, 1, 5 | 02000000, 0);
    if (ss < 0 || sc_fd < 0 ||
        sys3(NR_BIND, ss, (long)&asun, 2 + 1 + 17) != 0 ||
        sys2(NR_LISTEN, ss, 4) != 0 ||
        sys3(NR_CONNECT, sc_fd, (long)&asun, 2 + 1 + 17) != 0) {
        fail(46, "abstract SEQPACKET setup failed");
    }
    long sa = sys4(NR_ACCEPT4, ss, 0, 0, 02000000);
    if (sa < 0) fail(47, "accept4 failed");
    struct { int32_t pid; uint32_t uid; uint32_t gid; } cred = {0, 0, 0};
    uint32_t crlen = sizeof(cred);
    if (sys5(NR_GETSOCKOPT, sa, 1, 17, (long)&cred, (long)&crlen) != 0 || cred.pid != pid) {
        fail(48, "SO_PEERCRED mismatch");
    }
    if (sys3(NR_WRITE, sc_fd, (long)"m1", 2) != 2 || sys3(NR_WRITE, sc_fd, (long)"m2", 2) != 2) {
        fail(49, "SEQPACKET write failed");
    }
    char mrb[8] = {0};
    if (sys3(NR_READ, sa, (long)mrb, sizeof(mrb)) != 2 || !cstreq(mrb, "m1")) {
        fail(50, "SEQPACKET msg1 mismatch");
    }
    (void)sys1(NR_CLOSE, sa); (void)sys1(NR_CLOSE, sc_fd); (void)sys1(NR_CLOSE, ss);

    /* 8. /proc/self/status, /dev/null st_rdev == 1:3, unknown syscall -ENOSYS */
    long st_fd = sys4(NR_OPENAT, -100, (long)"/proc/self/status", 02000000, 0);
    if (st_fd < 0) fail(51, "open /proc/self/status failed");
    char stbuf[512] = {0};
    long stn = sys3(NR_READ, st_fd, (long)stbuf, sizeof(stbuf) - 1);
    (void)sys1(NR_CLOSE, st_fd);
    if (stn <= 0 || !cstrcontains(stbuf, "Tgid:\t")) fail(52, "/proc/self/status missing Tgid");

    struct linux_stat nst;
    if (sys4(NR_NEWFSTATAT, -100, (long)"/dev/null", (long)&nst, 0) != 0 ||
        (nst.st_mode & 0170000) != 0020000 ||
        nst.st_rdev != ((1ULL << 8) | 3ULL)) {
        fail(53, "/dev/null st_rdev != 1:3");
    }

    if (sys1(9999, 0) != -38) fail(54, "unknown syscall did not return -ENOSYS");

    const char *ok = "FERRIC_LINUX_PARITY_OK\n";
    (void)sys3(NR_WRITE, 1, (long)ok, (long)cstrlen(ok));
    sys1(NR_EXIT_GROUP, 0);
    for (;;) {}
}

#if defined(__x86_64__)
__attribute__((naked)) void _start(void) {
    __asm__ volatile(
        "andq $-16, %rsp\n"
        "call parity_main\n"
        "ud2\n"
    );
}
#elif defined(__aarch64__)
__attribute__((naked)) void _start(void) {
    __asm__ volatile(
        "bl parity_main\n"
        "brk #0\n"
    );
}
#endif
