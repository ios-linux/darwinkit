/* Clean-room minimal POSIX fcntl.h for Darwin nosdk mode. */
#ifndef _IOS_LINUX_NOSDK_FCNTL_H
#define _IOS_LINUX_NOSDK_FCNTL_H

#include <sys/types.h>

#define O_RDONLY   0x0000
#define O_WRONLY   0x0001
#define O_RDWR     0x0002
#define O_NONBLOCK 0x0004
#define O_APPEND   0x0008
#define O_CREAT    0x0200
#define O_TRUNC    0x0400
#define O_EXCL     0x0800
#define O_CLOEXEC  0x1000000

#ifdef __cplusplus
extern "C" {
#endif

int open(const char *path, int oflag, ...);
int fcntl(int fd, int cmd, ...);

#ifdef __cplusplus
}
#endif

#endif
