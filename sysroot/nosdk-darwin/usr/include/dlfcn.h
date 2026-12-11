/* Clean-room minimal POSIX dlfcn.h for Darwin nosdk mode. */
#ifndef _IOS_LINUX_NOSDK_DLFCN_H
#define _IOS_LINUX_NOSDK_DLFCN_H

#define RTLD_LAZY    0x1
#define RTLD_NOW     0x2
#define RTLD_LOCAL   0x4
#define RTLD_GLOBAL  0x8
#define RTLD_DEFAULT ((void *)-2)
#define RTLD_NEXT    ((void *)-1)

#ifdef __cplusplus
extern "C" {
#endif

void *dlopen(const char *path, int mode);
void *dlsym(void *handle, const char *symbol);
int dlclose(void *handle);
char *dlerror(void);

#ifdef __cplusplus
}
#endif

#endif
