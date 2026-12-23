/* Guests for tools/keeper-check-onbox.sh that a hostile copy could have turned the check VM into:
 * one static /init per MODE. And PROBE, which takes the starter's place in the unit and tells what
 * something that broke out of the VM would find there. Test only; nothing installs it. */
#define _GNU_SOURCE
#include <ctype.h>
#include <dirent.h>
#include <fcntl.h>
#include <ftw.h>
#include <linux/reboot.h>
#include <stdio.h>
#include <stdarg.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/reboot.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <unistd.h>

#ifdef PROBE
static char found[4096];

static void see(const char *fmt, ...) {
    size_t at = strlen(found);
    va_list args;
    va_start(args, fmt);
    vsnprintf(found + at, sizeof found - at, fmt, args);
    va_end(args);
}

static int among(const char *name, const char *const *known) {
    for (; *known; known++)
        if (!strcmp(name, *known)) return 1;
    return 0;
}

static int file(const char *path, const struct stat *st, int type, struct FTW *at) {
    (void)st, (void)at;
    /* The name of the host's distribution, which systemd puts there for every unit with a root. */
    if (!strcmp(path, "/run/host/os-release")) return 0;
    if (type != FTW_D && type != FTW_DNR) see("%s ", path);
    return 0;
}

int main(void) {
    static char order[1024];
    (void)!read(0, order, sizeof order);

    const char *files[] = {"/etc/passwd", "/etc/machine-id", "/usr/bin", "/var/lib",
                           "/var/jkbase", "/sys/fs/cgroup/system.slice", "/run/systemd/system",
                           "/proc/1/status", "/proc/meminfo", NULL};
    for (int i = 0; files[i]; i++)
        if (!access(files[i], F_OK)) see("%s ", files[i]);

    const char *sockets[] = {"/run/dbus/system_bus_socket", "/run/systemd/private",
                             "/run/systemd/notify", "/run/systemd/journal/socket",
                             "/run/systemd/journal/stdout", "/run/systemd/journal/dev-log",
                             "/dev/log", "/run/snapd.socket", NULL};
    for (int i = 0; sockets[i]; i++) {
        struct sockaddr_un to = {.sun_family = AF_UNIX};
        strcpy(to.sun_path, sockets[i]);
        for (int type = SOCK_STREAM; type <= SOCK_DGRAM; type++) {
            int s = socket(AF_UNIX, type, 0);
            if (!connect(s, (void *)&to, sizeof to)) see("socket:%s ", sockets[i]);
            close(s);
        }
    }

    /* Whatever else there is, so nobody has to think of it: systemd makes some empty directories.
     * (/sys is the kernel's, read-only.) */
    const char *const root[] = {".", "..", "check", "layers", "dev", "proc", "sys", NULL};
    char path[512];
    struct stat st;
    DIR *d = opendir("/");
    for (struct dirent *e; d && (e = readdir(d));) {
        if (among(e->d_name, root)) continue;
        snprintf(path, sizeof path, "/%s", e->d_name);
        nftw(path, file, 16, FTW_PHYS | FTW_MOUNT);
    }
    d = opendir("/dev");
    for (struct dirent *e; d && (e = readdir(d));) {
        snprintf(path, sizeof path, "/dev/%s", e->d_name);
        if (!stat(path, &st) && S_ISBLK(st.st_mode)) see("%s ", path);
    }
    d = opendir("/proc");
    for (struct dirent *e; d && (e = readdir(d));)
        if (isdigit(e->d_name[0]) && atoi(e->d_name) != getpid()) see("process:%s ", e->d_name);

    if (socket(AF_INET, SOCK_STREAM, 0) >= 0) see("network ");
    if (!getuid()) see("root ");
    const char *write_to[] = {"/x", "/check/x", "/check/start", "/layers/x", "/run/x", NULL};
    for (int i = 0; write_to[i]; i++)
        if (open(write_to[i], O_WRONLY | O_CREAT, 0600) >= 0) see("writes:%s ", write_to[i]);
    if (access("/check/start", R_OK) || access("/dev/kvm", R_OK | W_OK)) see("no VM could start ");

    dprintf(1, "{\"end\":{\"failed\":\"inside: %s\"},\"console\":\"\"}\n",
            *found ? found : "nothing");
    return 0;
}
#else
static void put(const char *dev, const void *bytes, size_t len, off_t at) {
    int fd = open(dev, O_WRONLY | O_SYNC);
    if (fd < 0) return;
    if (pwrite(fd, bytes, len, at) < 0) perror(dev);
    close(fd);
}

int main(void) {
    static char block[4096];
    mount("devtmpfs", "/dev", "devtmpfs", 0, "");
#if defined(HANG)
    for (;;) pause();
#elif defined(FLOOD)
    memset(block, 'x', sizeof block);
    for (;;) (void)!write(1, block, sizeof block);
#elif defined(RUBBISH)
    memset(block, 0xff, sizeof block);
    put("/dev/vdd", block, sizeof block, 0);
#elif defined(LIE)
    /* Every drive it was given, inside and past the end, then the answer it wants. */
    const char *devs[] = {"/dev/vda", "/dev/vdb", "/dev/vdc", "/dev/vdd", "/dev/vde"};
    memset(block, 0xff, sizeof block);
    for (int i = 0; i < 5; i++) {
        put(devs[i], block, sizeof block, 0);
        put(devs[i], block, sizeof block, 1LL << 40);
    }
    memset(block, 0, sizeof block);
    memcpy(block, "JKCHKA01\x01", 9);
    put("/dev/vdd", block, sizeof block, 0);
#elif defined(EARLY)
#else
#error a mode
#endif
    reboot(LINUX_REBOOT_CMD_RESTART);
    return 0;
}
#endif
