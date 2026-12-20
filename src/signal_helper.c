/* Minimal POSIX signal bridge: installs SIGTERM/SIGINT/SIGHUP handlers that
 * create a per-pid flag file under /tmp. The Rust server polls the flag file
 * (pure safe std) and runs the graceful shutdown path. Keeping this in C
 * avoids any `unsafe` block in Rust and needs no external crate. */
#include <fcntl.h>
#include <signal.h>
#include <stdlib.h>
#include <unistd.h>

static void write_flag(void) {
    char path[64];
    const char *prefix = "/tmp/yasql-shutdown-";
    int n = 0;
    while (prefix[n] != 0 && n < 40) {
        path[n] = prefix[n];
        n++;
    }
    unsigned int pid = (unsigned int)getpid();
    char digits[16];
    int dn = 0;
    if (pid == 0) {
        digits[dn++] = '0';
    }
    while (pid > 0) {
        digits[dn++] = (char)('0' + (pid % 10));
        pid /= 10;
    }
    while (dn > 0) {
        path[n++] = digits[--dn];
    }
    path[n] = 0;
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0600);
    if (fd >= 0) {
        ssize_t ignored = write(fd, "1", 1);
        (void)ignored;
        close(fd);
    }
}

static void yasql_handler(int sig) {
    (void)sig;
    write_flag();
}

__attribute__((constructor)) static void yasql_install_signal_handlers(void) {
    signal(SIGTERM, yasql_handler);
    signal(SIGINT, yasql_handler);
    signal(SIGHUP, yasql_handler);
    const char *daemon_child = getenv("YASQL_DAEMON_SESSION");
    if (daemon_child != 0 && daemon_child[0] == '1') {
        (void)setsid();
    }
}
