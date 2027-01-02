# Standalone C++20 unit tests for Wave O2 (E1) + Wave R (E2, E4, SIMD) arm64jit components.
# Runs on Linux (x86_64 & aarch64) and Windows (x86_64 & aarch64) with zero Dynarmic/Darling runtime dependency.
cmake_minimum_required(VERSION 3.20)
project(arm64jit_tests CXX)
set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
enable_testing()

set(ARM64JIT_DIR ${CMAKE_CURRENT_SOURCE_DIR}/../../linux/arm64jit)

function(add_jit_unit_test target_name)
    add_executable(${target_name} ${ARGN})
    target_include_directories(${target_name} PRIVATE ${ARM64JIT_DIR})
    if(MSVC)
        target_compile_definitions(${target_name} PRIVATE _CRT_SECURE_NO_WARNINGS)
        target_compile_options(${target_name} PRIVATE /W4 /WX /O2)
    else()
        target_compile_options(${target_name} PRIVATE -O2 -Wall -Wextra -Werror)
    endif()
    if(UNIX)
        target_link_libraries(${target_name} PRIVATE pthread)
    endif()
    add_test(NAME ${target_name} COMMAND ${target_name})
endfunction()

add_jit_unit_test(swiftscan_test swiftscan_test.cpp)
add_jit_unit_test(tbi_stats_test tbi_stats_test.cpp)
add_jit_unit_test(swift_arc_test swift_arc_test.cpp)
add_jit_unit_test(simd_dispatch_test simd_dispatch_test.cpp ${ARM64JIT_DIR}/simd_kernels.cpp)
