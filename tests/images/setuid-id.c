/* The set-user-id program of the `podman` kind's test image (piece 4.3-F,
 * F17 of its review): prints its real and effective user ids. Installed
 * set-user-id root; inside an instance (no new privileges) the two stay
 * the same. */
#include <stdio.h>
#include <unistd.h>

int main(void) {
    printf("%u %u\n", (unsigned)getuid(), (unsigned)geteuid());
    return 0;
}
