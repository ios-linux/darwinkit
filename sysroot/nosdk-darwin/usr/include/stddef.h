/* Clean-room POSIX/Darwin ABI supplement headers (stddef.h, stdbool.h, limits.h, pthread.h, etc.). */
#ifndef _IOS_LINUX_NOSDK_STDDEF_H
#define _IOS_LINUX_NOSDK_STDDEF_H

typedef unsigned long size_t;
typedef long          ptrdiff_t;
typedef long          ssize_t;

#ifndef NULL
#ifdef __cplusplus
#define NULL nullptr
#else
#define NULL ((void *)0)
#endif
#endif

#define offsetof(type, member) __builtin_offsetof(type, member)

#endif
