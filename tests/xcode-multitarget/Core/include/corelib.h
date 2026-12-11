// darwinkit fixture (xtool#16): C/C++ static library in its own project, consumed across the workspace
#ifndef CORELIB_H
#define CORELIB_H
#ifdef __cplusplus
extern "C" {
#endif
int corelib_sum(const int *values, int count);   // C++17 (core.cpp)
int corelib_scale(int value);                    // C (cvec.c)
const char *corelib_version(void);
#ifdef __cplusplus
}
#endif
#endif
