/* Clean-room minimal C99 stdio.h for Darwin LP64 nosdk mode. */
#ifndef _IOS_LINUX_NOSDK_STDIO_H
#define _IOS_LINUX_NOSDK_STDIO_H

#include <stddef.h>
#include <stdarg.h>

typedef struct __sFILE FILE;

#ifdef __cplusplus
extern "C" {
#endif

extern FILE *__stdinp;
extern FILE *__stdoutp;
extern FILE *__stderrp;
#define stdin  __stdinp
#define stdout __stdoutp
#define stderr __stderrp

#define EOF (-1)

int printf(const char *fmt, ...);
int fprintf(FILE *stream, const char *fmt, ...);
int snprintf(char *buf, size_t size, const char *fmt, ...);
int vsnprintf(char *buf, size_t size, const char *fmt, va_list ap);
int puts(const char *s);
int fputs(const char *s, FILE *stream);
int fflush(FILE *stream);
FILE *fopen(const char *path, const char *mode);
int fclose(FILE *stream);
size_t fread(void *ptr, size_t size, size_t nmemb, FILE *stream);
size_t fwrite(const void *ptr, size_t size, size_t nmemb, FILE *stream);

#ifdef __cplusplus
}
#endif

#endif
