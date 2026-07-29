/* killmode_holder.c — synthetic stand-in for a cerastream process that holds a
 * UVC interface through libuvc's reattach guard.
 *
 * It reproduces libuvc/src/reattach_guard.c's helper shape byte-for-byte in the
 * ways that matter to systemd:
 *
 *   - pipe2(O_CLOEXEC); the WRITE end is held by the holder for its whole life,
 *     so the kernel closing it on holder death is the helper's wakeup (EOF).
 *   - the helper is created by a DOUBLE fork (reparented to init, ppid=1) and
 *     calls setsid(), so it leaves the process GROUP and SESSION ...
 *   - ... but nothing moves it out of the CGROUP. That is the defect under test.
 *   - after EOF the helper performs its repair work and exits.
 *
 * The only thing it does NOT do is touch USB: the "repair" is creating a marker
 * file. Whether the helper is alive to create that file is exactly the question
 * `KillMode=` decides, and it is decided identically for a marker file and for
 * a USBDEVFS_CONNECT ioctl.
 *
 * usage: killmode_holder <marker-dir> <helper-delay-ms> <ping|noping>
 */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE 1
#endif

#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <unistd.h>

#define FD_SCAN_CAP 4096

static void write_file(const char *dir, const char *name, const char *text) {
  char path[512];
  int fd;

  if (strlen(dir) + strlen(name) + 2 > sizeof(path))
    return;
  strcpy(path, dir);
  strcat(path, "/");
  strcat(path, name);

  fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0644);
  if (fd < 0)
    return;
  (void) !write(fd, text, strlen(text));
  close(fd);
}

static void uint_to_str(char *out, unsigned long v) {
  char tmp[32];
  int n = 0;
  if (v == 0) {
    out[0] = '0';
    out[1] = '\0';
    return;
  }
  while (v > 0 && n < (int) sizeof(tmp)) {
    tmp[n++] = (char) ('0' + (v % 10));
    v /= 10;
  }
  for (int i = 0; i < n; i++)
    out[i] = tmp[n - 1 - i];
  out[n] = '\0';
}

/* Snapshot of /proc/self/cgroup — the load-bearing evidence. */
static void record_cgroup(const char *dir, const char *name) {
  char buf[1024];
  ssize_t got;
  int fd = open("/proc/self/cgroup", O_RDONLY);

  if (fd < 0)
    return;
  got = read(fd, buf, sizeof(buf) - 1);
  close(fd);
  if (got <= 0)
    return;
  buf[got] = '\0';
  write_file(dir, name, buf);
}

static void close_inherited_fds(int keep_fd) {
  for (int fd = 0; fd < FD_SCAN_CAP; fd++)
    if (fd != keep_fd)
      close(fd);
}

static void helper_main(int notify_fd, const char *dir, int delay_ms) {
  char drain[64];
  char pid_text[32];
  char marker[256];

  /* A `kill -9` aimed at the whole process group must not take the repair with
   * it. (verbatim intent from reattach_guard.c:190-192) */
  setsid();
  close_inherited_fds(notify_fd);

  uint_to_str(pid_text, (unsigned long) getpid());
  write_file(dir, "helper.pid", pid_text);
  record_cgroup(dir, "helper.cgroup");

  for (;;) {
    ssize_t got = read(notify_fd, drain, sizeof(drain));
    if (got == 0)
      break; /* EOF: every write end is gone, so the arming process is too. */
    if (got < 0 && errno == EINTR)
      continue;
    if (got < 0)
      break;
  }

  /* Models the guard's EBUSY retry loop (25 ms x up to 80 attempts = up to
   * 2000 ms of post-death work). The repair is NOT instantaneous, and a helper
   * that is SIGKILLed during this window never rebinds the driver. */
  if (delay_ms > 0)
    poll(NULL, 0, delay_ms);

  strcpy(marker, "reattach.done: helper_pid=");
  strcat(marker, pid_text);
  strcat(marker, "\n");
  write_file(dir, "reattach.done", marker);
  _exit(0);
}

static void notify(const char *state) {
  const char *sock = getenv("NOTIFY_SOCKET");
  struct sockaddr_un addr;
  size_t len;
  int fd;

  if (sock == NULL || sock[0] == '\0')
    return;

  fd = socket(AF_UNIX, SOCK_DGRAM | SOCK_CLOEXEC, 0);
  if (fd < 0)
    return;

  memset(&addr, 0, sizeof(addr));
  addr.sun_family = AF_UNIX;
  len = strlen(sock);
  if (len >= sizeof(addr.sun_path))
    len = sizeof(addr.sun_path) - 1;
  memcpy(addr.sun_path, sock, len);
  if (addr.sun_path[0] == '@')
    addr.sun_path[0] = '\0'; /* abstract namespace */

  (void) !sendto(fd, state, strlen(state), MSG_NOSIGNAL,
                 (struct sockaddr *) &addr, sizeof(addr));
  close(fd);
}

int main(int argc, char **argv) {
  const char *dir = (argc > 1) ? argv[1] : "/tmp/killmode-probe";
  int delay_ms = (argc > 2) ? atoi(argv[2]) : 400;
  int do_ping = (argc > 3) ? (strcmp(argv[3], "ping") == 0) : 1;
  const char *wd_usec_env;
  unsigned long ping_interval_ms = 0;
  char pid_text[32];
  int notify_pipe[2];
  pid_t intermediate;

  mkdir(dir, 0755);

  if (pipe2(notify_pipe, O_CLOEXEC) != 0)
    return 1;

  intermediate = fork();
  if (intermediate == 0) {
    /* Double fork: the helper is reparented to init. */
    if (fork() == 0)
      helper_main(notify_pipe[0], dir, delay_ms); /* does not return */
    _exit(0);
  }
  close(notify_pipe[0]);
  if (intermediate < 0)
    return 1;
  while (waitpid(intermediate, NULL, 0) < 0 && errno == EINTR)
    continue;

  uint_to_str(pid_text, (unsigned long) getpid());
  write_file(dir, "holder.pid", pid_text);
  record_cgroup(dir, "holder.cgroup");

  notify("READY=1\n");

  wd_usec_env = getenv("WATCHDOG_USEC");
  if (wd_usec_env != NULL)
    ping_interval_ms = strtoul(wd_usec_env, NULL, 10) / 1000 / 2;
  if (ping_interval_ms == 0)
    ping_interval_ms = 1000;

  for (;;) {
    poll(NULL, 0, (int) ping_interval_ms);
    if (do_ping)
      notify("WATCHDOG=1\n");
  }
}
