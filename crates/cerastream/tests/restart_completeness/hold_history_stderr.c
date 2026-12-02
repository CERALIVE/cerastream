/* Park only the history diagnostic, both on stderr (the regression) and on
 * the separate journal socket. The parent reaps the real service. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <poll.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

static void park(void) {
    for (;;)
        poll(NULL, 0, -1);
}

ssize_t write(int fd, const void *buf, size_t count) {
    ssize_t (*next)(int, const void *, size_t) = dlsym(RTLD_NEXT, "write");
    char name[16];
    if (fd == STDERR_FILENO && prctl(PR_GET_NAME, name, 0L, 0L, 0L) == 0 &&
        strcmp(name, "last-stream-wri") == 0) {
        const char marker[] = "history stderr write parked\n";
        next(fd, marker, sizeof marker - 1);
        park();
    }
    return next(fd, buf, count);
}

ssize_t sendto(int fd, const void *buf, size_t count, int flags,
               const struct sockaddr *addr, socklen_t len) {
    ssize_t (*next)(int, const void *, size_t, int, const struct sockaddr *,
                    socklen_t) = dlsym(RTLD_NEXT, "sendto");
    if (addr && addr->sa_family == AF_UNIX &&
        len >= sizeof(sa_family_t) + sizeof("/run/systemd/journal/socket") &&
        strcmp(((const struct sockaddr_un *)addr)->sun_path,
               "/run/systemd/journal/socket") == 0 &&
        memmem(buf, count, "MESSAGE=last-stream: ", sizeof("MESSAGE=last-stream: ") - 1)) {
        const char marker[] = "history journal datagram parked\n";
        write(STDERR_FILENO, marker, sizeof marker - 1);
        write(STDERR_FILENO, buf, count);
        park();
    }
    return next(fd, buf, count, flags, addr, len);
}
