/* Clean-room C Blocks runtime declarations (LLVM compiler-rt ABI). */
#ifndef _IOS_LINUX_NOSDK_BLOCK_H
#define _IOS_LINUX_NOSDK_BLOCK_H

#ifdef __cplusplus
extern "C" {
#endif

void *_Block_copy(const void *aBlock);
void _Block_release(const void *aBlock);

#ifdef __cplusplus
}
#endif

#define Block_copy(...)    ((__typeof(__VA_ARGS__))_Block_copy((const void *)(__VA_ARGS__)))
#define Block_release(...) _Block_release((const void *)(__VA_ARGS__))

#endif
