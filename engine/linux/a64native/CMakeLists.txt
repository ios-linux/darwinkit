cmake_minimum_required(VERSION 3.16)
project(a64native LANGUAGES C CXX ASM)

set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)

set(A64NATIVE_WARN_FLAGS -Wall -Wextra -Werror)

# Portable static library: ARM64 instruction codec + dyld shared cache scanner/patcher + SUD/Darwin dispatch tables.
set(A64NATIVE_RUNTIME_SRCS
    dyld_cache_scanner.cpp
    sud_trampoline.cpp
)
if(CMAKE_SYSTEM_PROCESSOR MATCHES "^(aarch64|arm64|ARM64)$" AND UNIX AND NOT APPLE)
    list(APPEND A64NATIVE_RUNTIME_SRCS sud_trampoline_aarch64.S)
endif()

add_library(a64native_runtime STATIC ${A64NATIVE_RUNTIME_SRCS})
target_compile_definitions(a64native_runtime PRIVATE A64NATIVE_LIBRARY_ONLY=1)
target_include_directories(a64native_runtime PUBLIC ${CMAKE_CURRENT_SOURCE_DIR})
target_compile_options(a64native_runtime PRIVATE
    $<$<COMPILE_LANGUAGE:C>:-O2 ${A64NATIVE_WARN_FLAGS}>
    $<$<COMPILE_LANGUAGE:CXX>:-O2 ${A64NATIVE_WARN_FLAGS}>
)

# Standalone CLI scanner & patcher for dyld_sim_shared_cache_arm64 (runs on x86_64 and aarch64).
add_executable(a64native_dyld_scan dyld_cache_scanner.cpp)
target_include_directories(a64native_dyld_scan PRIVATE ${CMAKE_CURRENT_SOURCE_DIR})
target_compile_options(a64native_dyld_scan PRIVATE -O2 ${A64NATIVE_WARN_FLAGS})

# Standalone ELF microbench for ubuntu-24.04-arm (SUD < 3us gate & >= 5x native vs emulated gate).
add_executable(a64native_microbench a64native_microbench.cpp)
target_link_libraries(a64native_microbench PRIVATE a64native_runtime)
target_compile_options(a64native_microbench PRIVATE -O2 ${A64NATIVE_WARN_FLAGS})
if(UNIX AND NOT APPLE)
    target_link_libraries(a64native_microbench PRIVATE pthread)
endif()

# Unit test suite (CTest; runs on x86_64 and aarch64, including live SUD/ASM test on aarch64 Linux).
enable_testing()
add_executable(a64native_test a64native_test.cpp)
target_link_libraries(a64native_test PRIVATE a64native_runtime)
target_compile_options(a64native_test PRIVATE -O2 ${A64NATIVE_WARN_FLAGS})
if(UNIX AND NOT APPLE)
    target_link_libraries(a64native_test PRIVATE pthread)
endif()
add_test(NAME a64native_unit_tests COMMAND a64native_test)
add_test(NAME a64native_dyld_scan_selftest COMMAND a64native_dyld_scan --self-test)
