/* rngprobe - E3 investigation probe (throwaway branch e3-kernel-pool-investigation).
 *   rngprobe          print: RNG ready=<0|1> getrandom=<hex> urandom=<hex> up=<s> entropy_avail=<n>
 *   rngprobe reseed   RNDRESEEDCRNG now (prints the result)
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/random.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/random.h>
#include <unistd.h>

static void hex(const unsigned char *b, int n)
{
    for (int i = 0; i < n; i++)
        printf("%02x", b[i]);
}

static void slurp(const char *path, char *buf, size_t size)
{
    int fd = open(path, O_RDONLY);
    ssize_t n = fd >= 0 ? read(fd, buf, size - 1) : -1;
    buf[n > 0 ? n : 0] = 0;
    buf[strcspn(buf, " \n")] = 0;
    if (fd >= 0)
        close(fd);
}

int main(int argc, char **argv)
{
    if (argc > 1 && strcmp(argv[1], "reseed") == 0) {
        int fd = open("/dev/random", O_WRONLY);
        int r = ioctl(fd, RNDRESEEDCRNG);
        printf("RESEED rc=%d err=%s\n", r, r ? strerror(errno) : "none");
        return r != 0;
    }
    unsigned char a[16], b[16];
    int ready = getrandom(a, 1, GRND_NONBLOCK) == 1;
    if (getrandom(a, 16, 0) != 16)
        return 1;
    int fd = open("/dev/urandom", O_RDONLY);
    if (read(fd, b, 16) != 16)
        return 1;
    char up[64], ea[32];
    slurp("/proc/uptime", up, sizeof up);
    slurp("/proc/sys/kernel/random/entropy_avail", ea, sizeof ea);
    printf("RNG ready=%d getrandom=", ready);
    hex(a, 16);
    printf(" urandom=");
    hex(b, 16);
    printf(" up=%s entropy_avail=%s\n", up, ea);
    return 0;
}
