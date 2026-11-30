/* selfblock SECONDS: two threads flood one thread with SIGUSR1 and SIGUSR2
 * through an SA_SIGINFO handler that, once `ended` is set, adds both to the
 * mask the interrupted code resumes with (uc_sigmask). The actions are never
 * changed. Prints the handler runs in the half second before `ended` and in
 * the SECONDS after it, and whether the flooded thread ends with both
 * blocked. Everything ends by itself. */
#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ucontext.h>
#include <time.h>
#include <unistd.h>

static atomic_long hits;
static atomic_int ended, stop, blocked_at_exit;
static pthread_t target;
static void handler(int s, siginfo_t *info, void *context) {
    (void)s; (void)info;
    atomic_fetch_add(&hits, 1);
    if (atomic_load(&ended)) {
        ucontext_t *uc = context;
        sigaddset(&uc->uc_sigmask, SIGUSR1);
        sigaddset(&uc->uc_sigmask, SIGUSR2);
    }
}
static void *target_main(void *x) {
    (void)x;
    while (!atomic_load(&stop)) { struct timespec t = {0, 1000}; nanosleep(&t, 0); }
    sigset_t now; pthread_sigmask(SIG_BLOCK, 0, &now);
    atomic_store(&blocked_at_exit, sigismember(&now, SIGUSR1) && sigismember(&now, SIGUSR2));
    return 0;
}
static void *sender(void *x) {
    sigset_t m; sigemptyset(&m); sigaddset(&m, SIGUSR1); sigaddset(&m, SIGUSR2);
    pthread_sigmask(SIG_BLOCK, &m, 0);
    while (!atomic_load(&stop)) pthread_kill(target, (int)(long)x);
    return 0;
}
int main(int argc, char **argv) {
    if (argc != 2) return 2;
    double seconds = atof(argv[1]);
    struct sigaction a; memset(&a, 0, sizeof a);
    a.sa_sigaction = handler; a.sa_flags = SA_SIGINFO | SA_RESTART; sigemptyset(&a.sa_mask);
    sigaction(SIGUSR1, &a, 0); sigaction(SIGUSR2, &a, 0);
    pthread_create(&target, 0, target_main, 0);
    sigset_t m; sigemptyset(&m); sigaddset(&m, SIGUSR1); sigaddset(&m, SIGUSR2);
    pthread_sigmask(SIG_BLOCK, &m, 0);
    pthread_t s1, s2;
    pthread_create(&s1, 0, sender, (void *)(long)SIGUSR1);
    pthread_create(&s2, 0, sender, (void *)(long)SIGUSR2);
    struct timespec half = {0, 500000000}; nanosleep(&half, 0);
    long before = atomic_load(&hits);
    atomic_store(&ended, 1);
    struct timespec t = {(time_t)seconds, (long)((seconds - (time_t)seconds) * 1e9)}; nanosleep(&t, 0);
    long after = atomic_load(&hits) - before;
    atomic_store(&stop, 1);
    pthread_join(s1, 0); pthread_join(s2, 0); pthread_join(target, 0);
    printf("handler runs: %ld in the half second before, %ld in the %.1f s after; both blocked at exit: %d\n",
           before, after, seconds, atomic_load(&blocked_at_exit));
    return 0;
}
