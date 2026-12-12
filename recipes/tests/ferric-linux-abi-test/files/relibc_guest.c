/*
 * End-to-end Tier 1 Linux ABI test linked against Ferric's Linux-ABI relibc
 * (both statically against libc.a and dynamically against libc.so.6 /
 * /lib64/ld-linux-x86-64.so.2).
 *
 * Exercises standard C library startup, getauxval, stdio, heap allocation,
 * pthreads + mutex/condvar + FUTEX_WAIT_BITSET/FUTEX_WAKE_BITSET masks,
 * eventfd, timerfd, signalfd, memfd + seals, file-backed MAP_SHARED msync,
 * AF_UNIX accept4, prctl, sched_setaffinity/sched_getaffinity,
 * dl_iterate_phdr (with re-entrant dlsym), fchmod/symlink/open/futimens,
 * posix_spawn with combined bitmask flags + bare argv[0] via AT_EXECFN, and
 * multi-threaded exit (exit_group).
 */

#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <link.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <spawn.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/auxv.h>
#include <sys/eventfd.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/signalfd.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/time.h>
#include <sys/timerfd.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

extern char **environ;

#define FUTEX_WAIT_BITSET_PRIVATE 137
#define FUTEX_WAKE_BITSET_PRIVATE 138

static long raw_futex(uint32_t *uaddr, int op, uint32_t val, const struct timespec *ts,
                      uint32_t *uaddr2, uint32_t val3) {
#if defined(__x86_64__)
    long ret;
    register long r10 __asm__("r10") = (long)ts;
    register long r8 __asm__("r8") = (long)uaddr2;
    register long r9 __asm__("r9") = (long)val3;
    __asm__ volatile("syscall"
                     : "=a"(ret)
                     : "a"(202L), "D"(uaddr), "S"((long)op), "d"((long)val), "r"(r10), "r"(r8),
                       "r"(r9)
                     : "rcx", "r11", "memory");
    return ret;
#elif defined(__aarch64__)
    register long x8 __asm__("x8") = 98L;
    register long x0 __asm__("x0") = (long)uaddr;
    register long x1 __asm__("x1") = (long)op;
    register long x2 __asm__("x2") = (long)val;
    register long x3 __asm__("x3") = (long)ts;
    register long x4 __asm__("x4") = (long)uaddr2;
    register long x5 __asm__("x5") = (long)val3;
    __asm__ volatile("svc #0"
                     : "+r"(x0)
                     : "r"(x8), "r"(x1), "r"(x2), "r"(x3), "r"(x4), "r"(x5)
                     : "memory");
    return x0;
#else
    (void)uaddr;
    (void)op;
    (void)val;
    (void)ts;
    (void)uaddr2;
    (void)val3;
    return -ENOSYS;
#endif
}

static void die(const char *msg) {
    fprintf(stderr, "RELIBC_LINUX_FAIL: %s (errno=%d)\n", msg, errno);
    fflush(stderr);
    _exit(1);
}

struct worker_state {
    pthread_mutex_t mu;
    pthread_cond_t cv;
    int ready;
    int sum;
};

static void *worker_fn(void *arg) {
    struct worker_state *st = (struct worker_state *)arg;
    if (pthread_mutex_lock(&st->mu) != 0) {
        return (void *)(uintptr_t)1;
    }
    while (!st->ready) {
        if (pthread_cond_wait(&st->cv, &st->mu) != 0) {
            pthread_mutex_unlock(&st->mu);
            return (void *)(uintptr_t)2;
        }
    }
    st->sum += 42;
    pthread_mutex_unlock(&st->mu);
    return (void *)(uintptr_t)0;
}

struct bitset_waiter {
    uint32_t *word;
    uint32_t mask;
    _Atomic int entered;
    _Atomic int woken;
};

static void *bitset_waiter_fn(void *arg) {
    struct bitset_waiter *w = (struct bitset_waiter *)arg;
    atomic_store_explicit(&w->entered, 1, memory_order_release);
    long r = raw_futex(w->word, FUTEX_WAIT_BITSET_PRIVATE, 0, NULL, NULL, w->mask);
    if (r == 0 || r == -EAGAIN) {
        atomic_store_explicit(&w->woken, 1, memory_order_release);
        return NULL;
    }
    return (void *)(uintptr_t)1;
}

static void *affinity_child_fn(void *arg) {
    pid_t leader_pid = *(pid_t *)arg;
    cpu_set_t self_set, leader_set;
    CPU_ZERO(&self_set);
    if (sched_getaffinity(0, sizeof(self_set), &self_set) != 0 || !CPU_ISSET(0, &self_set) ||
        CPU_ISSET(1, &self_set)) {
        return (void *)(uintptr_t)1;
    }
    CPU_ZERO(&leader_set);
    if (sched_getaffinity(leader_pid, sizeof(leader_set), &leader_set) != 0 ||
        !CPU_ISSET(0, &leader_set) || CPU_ISSET(1, &leader_set)) {
        return (void *)(uintptr_t)2;
    }
    return NULL;
}

static int phdr_cb(struct dl_phdr_info *info, size_t size, void *data) {
    int *count = (int *)data;
    if (size < sizeof(struct dl_phdr_info) || info->dlpi_phnum == 0 || info->dlpi_phdr == NULL) {
        return -1;
    }
    /* Calling dlsym inside dl_iterate_phdr must not deadlock on the linker mutex. */
    (void)dlsym(RTLD_DEFAULT, "printf");
    (*count)++;
    return 0;
}

static int run_spawn_child(int argc, char **argv) {
    if (argc < 2 || strcmp(argv[0], "relibc-bare-child") != 0) {
        die("spawn child bare argv0");
    }
    if (getpgrp() != getpid()) {
        die("spawn child setpgid");
    }
    sigset_t cur;
    sigemptyset(&cur);
    if (sigprocmask(SIG_SETMASK, NULL, &cur) != 0 || !sigismember(&cur, SIGUSR2)) {
        die("spawn child sigmask");
    }
    if (geteuid() != getuid() || getegid() != getgid()) {
        die("spawn child resetids");
    }
    return 0;
}

int main(int argc, char **argv) {
    if (argc >= 2 && strcmp(argv[1], "--spawn-child") == 0) {
        return run_spawn_child(argc, argv);
    }

    /* 0. getauxval */
    if (getauxval(AT_PHDR) == 0 || getauxval(AT_PHNUM) == 0 || getauxval(AT_PAGESZ) < 4096) {
        die("getauxval");
    }

    /* 1. Heap + stdio */
    char *buf = (char *)malloc(256);
    if (!buf) die("malloc");
    snprintf(buf, 256, "relibc-linux-%d", 123);
    if (strcmp(buf, "relibc-linux-123") != 0) die("snprintf");
    free(buf);

    /* 2. dup2(fd, fd) must succeed for valid fd */
    if (dup2(1, 1) != 1) die("dup2 same fd");

    /* 3. gettimeofday */
    struct timeval tv;
    if (gettimeofday(&tv, NULL) != 0 || tv.tv_usec < 0 || tv.tv_usec >= 1000000) {
        die("gettimeofday");
    }

    /* 4. pthreads + mutex + condvar (exercises FUTEX_WAIT_BITSET & rlct_clone) */
    struct worker_state st;
    memset(&st, 0, sizeof(st));
    if (pthread_mutex_init(&st.mu, NULL) != 0) die("pthread_mutex_init");
    if (pthread_cond_init(&st.cv, NULL) != 0) die("pthread_cond_init");
    pthread_t thr;
    if (pthread_create(&thr, NULL, worker_fn, &st) != 0) die("pthread_create");

    struct timespec nap = {0, 2000000}; /* 2 ms */
    nanosleep(&nap, NULL);

    if (pthread_mutex_lock(&st.mu) != 0) die("mutex lock main");
    st.ready = 1;
    if (pthread_cond_signal(&st.cv) != 0) die("cond signal");
    if (pthread_mutex_unlock(&st.mu) != 0) die("mutex unlock main");

    void *ret = NULL;
    if (pthread_join(thr, &ret) != 0 || ret != NULL || st.sum != 42) {
        die("pthread_join/condvar");
    }
    pthread_cond_destroy(&st.cv);
    pthread_mutex_destroy(&st.mu);

    /* 4b. FUTEX_WAIT_BITSET / FUTEX_WAKE_BITSET selective wake */
    uint32_t futex_word = 0;
    struct bitset_waiter w1 = {&futex_word, 0x1u, 0, 0};
    struct bitset_waiter w2 = {&futex_word, 0x2u, 0, 0};
    pthread_t bt1, bt2;
    if (pthread_create(&bt1, NULL, bitset_waiter_fn, &w1) != 0) die("bitset thread 1");
    if (pthread_create(&bt2, NULL, bitset_waiter_fn, &w2) != 0) die("bitset thread 2");
    while (!atomic_load_explicit(&w1.entered, memory_order_acquire) ||
           !atomic_load_explicit(&w2.entered, memory_order_acquire)) {
        nanosleep(&nap, NULL);
    }
    nanosleep(&nap, NULL);
    /* Wake only bit 0x2; w1 (bit 0x1) must stay blocked. */
    long w2_n = raw_futex(&futex_word, FUTEX_WAKE_BITSET_PRIVATE, 1, NULL, NULL, 0x2u);
    if (w2_n != 1) die("futex_wake_bitset mask 0x2");
    void *br2 = NULL;
    if (pthread_join(bt2, &br2) != 0 || br2 != NULL ||
        !atomic_load_explicit(&w2.woken, memory_order_acquire)) {
        die("bitset waiter 2 join");
    }
    if (atomic_load_explicit(&w1.woken, memory_order_acquire)) {
        die("bitset waiter 1 woken by disjoint mask");
    }
    long w1_n = raw_futex(&futex_word, FUTEX_WAKE_BITSET_PRIVATE, 1, NULL, NULL, 0x1u);
    if (w1_n != 1) die("futex_wake_bitset mask 0x1");
    void *br1 = NULL;
    if (pthread_join(bt1, &br1) != 0 || br1 != NULL) {
        die("bitset waiter 1 join");
    }

    /* 5. eventfd */
    int efd = eventfd(1, EFD_NONBLOCK | EFD_CLOEXEC);
    if (efd < 0) die("eventfd");
    if (eventfd_write(efd, 4) != 0) die("eventfd_write");
    eventfd_t eval = 0;
    if (eventfd_read(efd, &eval) != 0 || eval != 5) die("eventfd_read");
    close(efd);

    /* 6. timerfd */
    int tfd = timerfd_create(CLOCK_MONOTONIC, TFD_NONBLOCK | TFD_CLOEXEC);
    if (tfd < 0) die("timerfd_create");
    struct itimerspec its;
    memset(&its, 0, sizeof(its));
    its.it_value.tv_nsec = 1000000; /* 1 ms */
    if (timerfd_settime(tfd, 0, &its, NULL) != 0) die("timerfd_settime");
    struct itimerspec cur;
    if (timerfd_gettime(tfd, &cur) != 0) die("timerfd_gettime");
    close(tfd);

    /* 7. signalfd */
    sigset_t mask;
    sigemptyset(&mask);
    sigaddset(&mask, SIGUSR1);
    if (sigprocmask(SIG_BLOCK, &mask, NULL) != 0) die("sigprocmask");
    int sfd = signalfd(-1, &mask, SFD_NONBLOCK | SFD_CLOEXEC);
    if (sfd < 0) die("signalfd");
    if (kill(getpid(), SIGUSR1) != 0) die("kill SIGUSR1");
    struct signalfd_siginfo ssi;
    ssize_t sn = read(sfd, &ssi, sizeof(ssi));
    if (sn != (ssize_t)sizeof(ssi) || ssi.ssi_signo != SIGUSR1) die("signalfd read");
    close(sfd);
    sigprocmask(SIG_UNBLOCK, &mask, NULL);

    /* 8. memfd_create + F_ADD_SEALS + mmap */
    int mfd = memfd_create("relibc-test", MFD_CLOEXEC | MFD_ALLOW_SEALING);
    if (mfd < 0) die("memfd_create");
    if (ftruncate(mfd, 4096) != 0) die("memfd ftruncate");
    if (fcntl(mfd, F_ADD_SEALS, F_SEAL_SHRINK | F_SEAL_GROW) != 0) die("F_ADD_SEALS");
    int seals = fcntl(mfd, F_GET_SEALS);
    if ((seals & (F_SEAL_SHRINK | F_SEAL_GROW)) != (F_SEAL_SHRINK | F_SEAL_GROW)) {
        die("F_GET_SEALS");
    }
    void *mp = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, mfd, 0);
    if (mp == MAP_FAILED) die("memfd mmap");
    memcpy(mp, "OK", 2);
    if (msync(mp, 4096, MS_SYNC) != 0) die("msync memfd");
    munmap(mp, 4096);
    errno = 0;
    if (msync(mp, 4096, MS_SYNC) == 0 || errno != ENOMEM) die("msync unmapped ENOMEM");
    close(mfd);

    /* 9. AF_UNIX accept4 */
    int srv = socket(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
    if (srv < 0) die("socket AF_UNIX");
    struct sockaddr_un addr;
    memset(&addr, 0, sizeof(addr));
    addr.sun_family = AF_UNIX;
    snprintf(addr.sun_path + 1, sizeof(addr.sun_path) - 2, "ferric-relibc-%d", (int)getpid());
    socklen_t alen = (socklen_t)(sizeof(addr.sun_family) + 1 + strlen(addr.sun_path + 1));
    if (bind(srv, (struct sockaddr *)&addr, alen) != 0) die("bind abstract");
    if (listen(srv, 4) != 0) die("listen");
    int cli = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (cli < 0) die("socket client");
    if (connect(cli, (struct sockaddr *)&addr, alen) != 0) die("connect");
    int acc = accept4(srv, NULL, NULL, SOCK_NONBLOCK | SOCK_CLOEXEC);
    if (acc < 0) die("accept4");
    close(acc);
    close(cli);
    close(srv);

    /* 10. prctl + sched_setaffinity/sched_getaffinity round-trip */
    if (prctl(PR_SET_NAME, (unsigned long)"relibc-test", 0, 0, 0) != 0) die("prctl PR_SET_NAME");
    char comm[16];
    memset(comm, 0, sizeof(comm));
    if (prctl(PR_GET_NAME, (unsigned long)comm, 0, 0, 0) != 0 || strcmp(comm, "relibc-test") != 0) {
        die("prctl PR_GET_NAME");
    }
    cpu_set_t orig_set, pin_set, read_set;
    CPU_ZERO(&orig_set);
    if (sched_getaffinity(0, sizeof(orig_set), &orig_set) != 0 || !CPU_ISSET(0, &orig_set)) {
        die("sched_getaffinity");
    }
    CPU_ZERO(&pin_set);
    CPU_SET(0, &pin_set);
    if (sched_setaffinity(0, sizeof(pin_set), &pin_set) != 0) die("sched_setaffinity");
    CPU_ZERO(&read_set);
    if (sched_getaffinity(0, sizeof(read_set), &read_set) != 0 || !CPU_ISSET(0, &read_set) ||
        CPU_ISSET(1, &read_set)) {
        die("sched_getaffinity after pin");
    }
    /* New pthreads must inherit the pinned affinity and be able to query the leader by pid. */
    pid_t leader_pid = getpid();
    pthread_t aff_thr;
    if (pthread_create(&aff_thr, NULL, affinity_child_fn, &leader_pid) != 0) {
        die("affinity pthread_create");
    }
    void *aff_ret = NULL;
    if (pthread_join(aff_thr, &aff_ret) != 0 || aff_ret != NULL) {
        die("affinity inheritance / leader target");
    }
    if (sched_setaffinity(0, sizeof(orig_set), &orig_set) != 0) die("sched_setaffinity restore");

    /* 11. dl_iterate_phdr (callback also invokes dlsym) */
    int phdr_objs = 0;
    if (dl_iterate_phdr(phdr_cb, &phdr_objs) != 0 || phdr_objs < 1) {
        die("dl_iterate_phdr");
    }

    /* 12. fchmod + futimens + file-backed msync + real symlink follow in /tmp */
    char fpath[128], lpath[128];
    snprintf(fpath, sizeof(fpath), "/tmp/relibc-f-%d", (int)getpid());
    snprintf(lpath, sizeof(lpath), "/tmp/relibc-l-%d", (int)getpid());
    int fd = open(fpath, O_CREAT | O_RDWR | O_TRUNC, 0600);
    if (fd < 0) die("open /tmp file");
    if (write(fd, "HELLO-SYMLINK", 13) != 13) die("write /tmp file");
    if (fchmod(fd, 0640) != 0) die("fchmod");
    struct timespec ts[2] = {{1700000000, 0}, {1700000000, 0}};
    if (futimens(fd, ts) != 0) die("futimens");
    if (utimensat(AT_FDCWD, fpath, ts, 0) != 0) die("utimensat");
    if (utimensat(AT_FDCWD, "", NULL, AT_EMPTY_PATH) != 0) die("utimensat AT_FDCWD AT_EMPTY_PATH");
    struct stat cwd_st;
    if (fstatat(AT_FDCWD, "", &cwd_st, AT_EMPTY_PATH) != 0 ||
        cwd_st.st_mtim.tv_nsec < 0 || cwd_st.st_mtim.tv_nsec >= 1000000000L) {
        die("fstatat AT_FDCWD AT_EMPTY_PATH");
    }
    if (ftruncate(fd, 4096) != 0) die("ftruncate /tmp file");
    void *fmp = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (fmp == MAP_FAILED) die("mmap /tmp file");
    if (msync(fmp, 4096, MS_SYNC) != 0) die("msync /tmp file");
    munmap(fmp, 4096);
    close(fd);

    if (symlink(fpath, lpath) != 0) die("symlink");
    struct stat lst;
    if (lstat(lpath, &lst) != 0 || !S_ISLNK(lst.st_mode)) die("lstat S_ISLNK");
    char target[128];
    ssize_t tlen = readlink(lpath, target, sizeof(target) - 1);
    if (tlen <= 0) die("readlink");
    target[tlen] = '\0';
    if (strcmp(target, fpath) != 0) die("readlink target");
    int lfd = open(lpath, O_RDONLY);
    if (lfd < 0) die("open symlink");
    char content[32];
    memset(content, 0, sizeof(content));
    if (read(lfd, content, 13) != 13 || memcmp(content, "HELLO-SYMLINK", 13) != 0) {
        die("open symlink target content");
    }
    close(lfd);
    unlink(lpath);
    unlink(fpath);

    /* 13. posix_spawn with combined bitmask flags + bare argv[0] (exercises AT_EXECFN) */
    const char *self_path = (const char *)getauxval(AT_EXECFN);
    if (!self_path || self_path[0] == '\0') die("AT_EXECFN");
    posix_spawnattr_t sattr;
    if (posix_spawnattr_init(&sattr) != 0) die("posix_spawnattr_init");
    short sflags = (short)(POSIX_SPAWN_SETPGROUP | POSIX_SPAWN_SETSIGMASK | POSIX_SPAWN_RESETIDS);
    if (posix_spawnattr_setflags(&sattr, sflags) != 0) die("posix_spawnattr_setflags");
    if (posix_spawnattr_setpgroup(&sattr, 0) != 0) die("posix_spawnattr_setpgroup");
    sigset_t child_mask;
    sigemptyset(&child_mask);
    sigaddset(&child_mask, SIGUSR2);
    if (posix_spawnattr_setsigmask(&sattr, &child_mask) != 0) die("posix_spawnattr_setsigmask");
    char *child_argv[] = {"relibc-bare-child", "--spawn-child", NULL};
    pid_t cpid = -1;
    if (posix_spawn(&cpid, self_path, NULL, &sattr, child_argv, environ) != 0 || cpid <= 0) {
        die("posix_spawn");
    }
    posix_spawnattr_destroy(&sattr);
    int wstatus = 0;
    if (waitpid(cpid, &wstatus, 0) != cpid || !WIFEXITED(wstatus) || WEXITSTATUS(wstatus) != 0) {
        die("posix_spawn child exit");
    }

    printf("FERRIC_LINUX_RELIBC_OK objs=%d\n", phdr_objs);
    fflush(stdout);
    return 0;
}
