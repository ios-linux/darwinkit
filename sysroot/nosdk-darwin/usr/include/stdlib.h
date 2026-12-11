/* Clean-room minimal C99 stdlib.h for Darwin LP64 nosdk mode. */
#ifndef _IOS_LINUX_NOSDK_STDLIB_H
#define _IOS_LINUX_NOSDK_STDLIB_H

#include <stddef.h>

#define EXIT_SUCCESS 0
#define EXIT_FAILURE 1

#ifdef __cplusplus
extern "C" {
#endif

void *malloc(size_t size);
void *calloc(size_t count, size_t size);
void *realloc(void *ptr, size_t size);
void free(void *ptr);
void abort(void);
void exit(int status);
char *getenv(const char *name);
long strtol(const char *nptr, char **endptr, int base);
unsigned long strtoul(const char *nptr, char **endptr, int base);

#ifdef __cplusplus
}
#endif

#endif
