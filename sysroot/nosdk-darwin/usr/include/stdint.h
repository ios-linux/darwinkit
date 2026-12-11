/* Clean-room C99 stdint.h for Darwin LP64 targets (aarch64-apple-darwin / x86_64-apple-darwin / arm64-apple-ios). */
#ifndef _IOS_LINUX_NOSDK_STDINT_H
#define _IOS_LINUX_NOSDK_STDINT_H

typedef signed char        int8_t;
typedef short              int16_t;
typedef int                int32_t;
typedef long long          int64_t;

typedef unsigned char      uint8_t;
typedef unsigned short     uint16_t;
typedef unsigned int       uint32_t;
typedef unsigned long long uint64_t;

typedef int8_t             int_least8_t;
typedef int16_t            int_least16_t;
typedef int32_t            int_least32_t;
typedef int64_t            int_least64_t;

typedef uint8_t            uint_least8_t;
typedef uint16_t           uint_least16_t;
typedef uint32_t           uint_least32_t;
typedef uint64_t           uint_least64_t;

typedef int8_t             int_fast8_t;
typedef int16_t            int_fast16_t;
typedef int32_t            int_fast32_t;
typedef int64_t            int_fast64_t;

typedef uint8_t            uint_fast8_t;
typedef uint16_t           uint_fast16_t;
typedef uint32_t           uint_fast32_t;
typedef uint64_t           uint_fast64_t;

typedef long               intptr_t;
typedef unsigned long      uintptr_t;
typedef long               intmax_t;
typedef unsigned long      uintmax_t;

#define INT8_MIN           (-128)
#define INT16_MIN          (-32768)
#define INT32_MIN          (-2147483647 - 1)
#define INT64_MIN          (-9223372036854775807LL - 1)
#define INT8_MAX           127
#define INT16_MAX          32767
#define INT32_MAX          2147483647
#define INT64_MAX          9223372036854775807LL
#define UINT8_MAX          255
#define UINT16_MAX         65535
#define UINT32_MAX         4294967295U
#define UINT64_MAX         18446744073709551615ULL

#define INTPTR_MIN         (-9223372036854775807L - 1)
#define INTPTR_MAX         9223372036854775807L
#define UINTPTR_MAX        18446744073709551615UL
#define SIZE_MAX           UINTPTR_MAX
#define PTRDIFF_MIN        INTPTR_MIN
#define PTRDIFF_MAX        INTPTR_MAX

#define INT8_C(v)          (v)
#define INT16_C(v)         (v)
#define INT32_C(v)         (v)
#define INT64_C(v)         (v ## LL)
#define UINT8_C(v)         (v)
#define UINT16_C(v)        (v)
#define UINT32_C(v)        (v ## U)
#define UINT64_C(v)        (v ## ULL)
#define INTMAX_C(v)        (v ## L)
#define UINTMAX_C(v)       (v ## UL)

#endif
