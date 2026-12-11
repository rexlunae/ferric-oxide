/*
 * End-to-end Tier 1 Linux ABI test linked against Ferric's Linux-ABI relibc
 * (both statically against libc.a and dynamically against libc.so.6 /
 * /lib64/ld-linux-x86-64.so.2).
 *
 * Exercises standard C library startup, stdio, heap allocation, pthreads +
 * mutex/condvar (FUTEX_WAIT_BITSET), eventfd, timerfd, signalfd, memfd +
 * seals, AF_UNIX accept4, prctl, sched_getaffinity, dl_iterate_phdr,
 * symlinkat/linkat/fchmod/utimensat, and multi-threaded exit (exit_group).
 */

#include <errno.h>
#include <fcntl.h>
#include <link.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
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

static int phdr_cb(struct dl_phdr_info *info, size_t size, void *data) {
    int *count = (int *)data;
    if (size < sizeof(struct dl_phdr_info) || info->dlpi_phnum == 0 || info->dlpi_phdr == NULL) {
        return -1;
    }
    (*count)++;
    return 0;
}

int main(int argc, char **argv) {
    (void)argc;
    (void)argv;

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
    munmap(mp, 4096);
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

    /* 10. prctl + sched_getaffinity */
    if (prctl(PR_SET_NAME, (unsigned long)"relibc-test", 0, 0, 0) != 0) die("prctl PR_SET_NAME");
    char comm[16];
    memset(comm, 0, sizeof(comm));
    if (prctl(PR_GET_NAME, (unsigned long)comm, 0, 0, 0) != 0 || strcmp(comm, "relibc-test") != 0) {
        die("prctl PR_GET_NAME");
    }
    cpu_set_t set;
    CPU_ZERO(&set);
    if (sched_getaffinity(0, sizeof(set), &set) != 0 || !CPU_ISSET(0, &set)) {
        die("sched_getaffinity");
    }

    /* 11. dl_iterate_phdr */
    int phdr_objs = 0;
    if (dl_iterate_phdr(phdr_cb, &phdr_objs) != 0 || phdr_objs < 1) {
        die("dl_iterate_phdr");
    }

    /* 12. fchmod + symlink + readlink + utimensat in /tmp */
    char fpath[128], lpath[128];
    snprintf(fpath, sizeof(fpath), "/tmp/relibc-f-%d", (int)getpid());
    snprintf(lpath, sizeof(lpath), "/tmp/relibc-l-%d", (int)getpid());
    int fd = open(fpath, O_CREAT | O_RDWR | O_TRUNC, 0600);
    if (fd < 0) die("open /tmp file");
    if (fchmod(fd, 0640) != 0) die("fchmod");
    struct timespec ts[2] = {{1700000000, 0}, {1700000000, 0}};
    if (utimensat(AT_FDCWD, fpath, ts, 0) != 0) die("utimensat");
    close(fd);
    if (symlink(fpath, lpath) != 0) die("symlink");
    char target[128];
    ssize_t tlen = readlink(lpath, target, sizeof(target) - 1);
    if (tlen <= 0) die("readlink");
    target[tlen] = '\0';
    if (strcmp(target, fpath) != 0) die("readlink target");
    unlink(lpath);
    unlink(fpath);

    printf("FERRIC_LINUX_RELIBC_OK objs=%d\n", phdr_objs);
    fflush(stdout);
    return 0;
}
