/* race MODE SECONDS: two threads flood one thread with SIGUSR1 and SIGUSR2
 * (each blocking both itself) through a trivial handler, while main toggles
 * both actions between that handler and, in MODE 0, SIG_IGN, or in MODE 1, a
 * second trivial handler. A SIGBUS or SIGSEGV prints a line and exits 9
 * through its own handler. Everything ends after SECONDS. */
#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

static atomic_long hits;
static atomic_int stop;
static pthread_t target;
static void handler(int s) { (void)s; atomic_fetch_add(&hits, 1); }
static void handler2(int s) { (void)s; atomic_fetch_add(&hits, 1); }
static void on_fault(int s) {
    char line[] = "fault: signal NN\n";
    line[14] = '0' + s / 10; line[15] = '0' + s % 10;
    write(1, line, sizeof line - 1);
    _exit(9);
}
static void set(int sig, void (*h)(int)) {
    struct sigaction a; memset(&a, 0, sizeof a);
    a.sa_handler = h; a.sa_flags = SA_RESTART; sigemptyset(&a.sa_mask);
    sigaction(sig, &a, 0);
}
static void *target_main(void *x) {
    (void)x;
    while (!atomic_load(&stop)) { struct timespec t = {0, 1000}; nanosleep(&t, 0); }
    return 0;
}
static void *sender(void *x) {
    sigset_t m; sigemptyset(&m); sigaddset(&m, SIGUSR1); sigaddset(&m, SIGUSR2);
    pthread_sigmask(SIG_BLOCK, &m, 0);
    while (!atomic_load(&stop)) pthread_kill(target, (int)(long)x);
    return 0;
}
int main(int argc, char **argv) {
    if (argc != 3) return 2;
    int mode = atoi(argv[1]); double seconds = atof(argv[2]);
    set(SIGBUS, on_fault); set(SIGSEGV, on_fault);
    set(SIGUSR1, handler); set(SIGUSR2, handler);
    pthread_create(&target, 0, target_main, 0);
    sigset_t m; sigemptyset(&m); sigaddset(&m, SIGUSR1); sigaddset(&m, SIGUSR2);
    pthread_sigmask(SIG_BLOCK, &m, 0);
    pthread_t a, b;
    pthread_create(&a, 0, sender, (void *)(long)SIGUSR1);
    pthread_create(&b, 0, sender, (void *)(long)SIGUSR2);
    struct timespec start, now; clock_gettime(CLOCK_MONOTONIC, &start);
    long toggles = 0;
    do {
        void (*other)(int) = mode == 0 ? SIG_IGN : handler2;
        set(SIGUSR1, other); set(SIGUSR2, other);
        set(SIGUSR1, handler); set(SIGUSR2, handler);
        toggles++;
        clock_gettime(CLOCK_MONOTONIC, &now);
    } while ((now.tv_sec - start.tv_sec) + (now.tv_nsec - start.tv_nsec) / 1e9 < seconds);
    atomic_store(&stop, 1);
    pthread_join(a, 0); pthread_join(b, 0); pthread_join(target, 0);
    printf("mode %d: %ld toggles, %ld handler runs, no fault\n", mode, toggles, atomic_load(&hits));
    return 0;
}
