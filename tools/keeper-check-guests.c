/* Guests for tools/keeper-check-onbox.sh that a hostile copy could have turned the check VM into:
 * one static /init per MODE. Test only; nothing installs it. */
#define _GNU_SOURCE
#include <fcntl.h>
#include <linux/reboot.h>
#include <stdio.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/reboot.h>
#include <unistd.h>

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
