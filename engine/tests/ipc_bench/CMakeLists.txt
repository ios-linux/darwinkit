# Wave R (E6): Wave M2 inline socket + kqchan memfd + dserver-shmring proof benchmark
cmake_minimum_required(VERSION 3.20)
project(dserver_ipc_bench CXX)
set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
enable_testing()

add_executable(dserver_shmring_bench dserver_shmring_bench.cpp)
target_include_directories(dserver_shmring_bench PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../../linux/darlingserver-m2)
target_compile_options(dserver_shmring_bench PRIVATE -O3 -Wall -Wextra -Werror)
target_link_libraries(dserver_shmring_bench PRIVATE pthread)

add_test(NAME dserver_shmring_bench_smoke COMMAND dserver_shmring_bench --smoke --verify)
