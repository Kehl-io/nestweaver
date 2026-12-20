#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

/* Every injection is opt-in, restricted to the caller's exact disposable
 * database WAL, and recorded independently of the engine's error message. */
static int fault_active(int fd, int short_write) {
    const char *target = getenv("NW_FAULT_ACTIVE_WAL");
    const char *flag = getenv("NW_FAULT_FLAG");
    const char *mode = getenv("NW_FAULT_MODE");
    if (!target || !flag || !getenv("NW_FAULT_LOG") || access(flag, F_OK) != 0) {
        return 0;
    }
    if (short_write != (mode != NULL && strcmp(mode, "short-write") == 0)) {
        return 0;
    }
    char proc[64], path[4096];
    snprintf(proc, sizeof(proc), "/proc/self/fd/%d", fd);
    ssize_t count = readlink(proc, path, sizeof(path) - 1);
    if (count < 0) {
        return 0;
    }
    path[count] = 0;
    return strcmp(path, target) == 0;
}

static void record_fault(const char *message) {
    int output = open(getenv("NW_FAULT_LOG"), O_WRONLY | O_CREAT | O_APPEND, 0600);
    if (output >= 0) {
        write(output, message, strlen(message));
        close(output);
    }
    if (getenv("NW_FAULT_ONCE")) {
        unlink(getenv("NW_FAULT_FLAG"));
    }
}

int fsync(int fd) {
    int (*real)(int) = dlsym(RTLD_NEXT, "fsync");
    if (fault_active(fd, 0)) {
        const char *mode = getenv("NW_FAULT_MODE");
        record_fault(mode && strcmp(mode, "directory-sync") == 0
                         ? "directory sync EIO\n"
                         : "WAL sync EIO\n");
        errno = EIO;
        return -1;
    }
    return real(fd);
}

int fdatasync(int fd) {
    int (*real)(int) = dlsym(RTLD_NEXT, "fdatasync");
    if (fault_active(fd, 0)) {
        const char *mode = getenv("NW_FAULT_MODE");
        record_fault(mode && strcmp(mode, "directory-sync") == 0
                         ? "directory sync EIO\n"
                         : "WAL sync EIO\n");
        errno = EIO;
        return -1;
    }
    return real(fd);
}

ssize_t pwrite(int fd, const void *buffer, size_t size, off_t offset) {
    ssize_t (*real)(int, const void *, size_t, off_t) = dlsym(RTLD_NEXT, "pwrite");
    if (size > 1 && fault_active(fd, 1)) {
        ssize_t written = real(fd, buffer, size / 2, offset);
        char log[128];
        snprintf(log, sizeof(log), "WAL short write offset=%lld requested=%zu wrote=%zd\n",
                 (long long)offset, size, written);
        record_fault(log);
        errno = EIO;
        return written;
    }
    return real(fd, buffer, size, offset);
}

ssize_t pwrite64(int fd, const void *buffer, size_t size, off64_t offset) {
    ssize_t (*real)(int, const void *, size_t, off64_t) = dlsym(RTLD_NEXT, "pwrite64");
    if (size > 1 && fault_active(fd, 1)) {
        ssize_t written = real(fd, buffer, size / 2, offset);
        char log[128];
        snprintf(log, sizeof(log), "WAL short write offset=%lld requested=%zu wrote=%zd\n",
                 (long long)offset, size, written);
        record_fault(log);
        errno = EIO;
        return written;
    }
    return real(fd, buffer, size, offset);
}
