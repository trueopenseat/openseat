/* Moves the clock of one program by a fixed time: for the tests that need a
 * database server whose clock is wrong.
 *
 *   cc -shared -fPIC -O2 -o shifted-clock.so scripts/shifted-clock.c
 *   CLOCK_SHIFT_SECONDS=-60 LD_PRELOAD=$PWD/shifted-clock.so program
 *
 * Why not libfaketime: when a signal comes while it answers, a call from the
 * signal's handler gets the real time. PostgreSQL's handler reads the clock to
 * see which of its time limits has passed. On a server 60 seconds behind, the
 * real time is 60 seconds later, so a limit of 2 seconds ended a transaction
 * that was not idle. This file keeps no state after its start, and each answer
 * is one system call, so a handler gets the moved time too.
 */
#define _GNU_SOURCE
#include <stdlib.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <time.h>
#include <unistd.h>

static long shift;

__attribute__((constructor)) static void read_shift(void) {
    const char *text = getenv("CLOCK_SHIFT_SECONDS");
    shift = text ? strtol(text, NULL, 10) : 0;
}

int clock_gettime(clockid_t clock, struct timespec *at) {
    int result = (int)syscall(SYS_clock_gettime, clock, at);
    if (result == 0 && (clock == CLOCK_REALTIME || clock == CLOCK_REALTIME_COARSE))
        at->tv_sec += shift;
    return result;
}

int gettimeofday(struct timeval *restrict at, void *restrict zone) {
    struct timespec now;
    (void)zone;
    if (clock_gettime(CLOCK_REALTIME, &now) != 0)
        return -1;
    at->tv_sec = now.tv_sec;
    at->tv_usec = now.tv_nsec / 1000;
    return 0;
}

time_t time(time_t *at) {
    struct timespec now;
    if (clock_gettime(CLOCK_REALTIME, &now) != 0)
        return (time_t)-1;
    if (at)
        *at = now.tv_sec;
    return now.tv_sec;
}
