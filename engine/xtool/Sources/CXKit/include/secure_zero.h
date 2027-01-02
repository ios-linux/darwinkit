#ifndef xkit_secure_zero_h
#define xkit_secure_zero_h

#include <stddef.h>

/// Securely zeroes `len` bytes at `ptr` in a way the compiler optimizer cannot eliminate.
void xkit_secure_zero(void * _Nullable ptr, size_t len);

#endif /* xkit_secure_zero_h */
