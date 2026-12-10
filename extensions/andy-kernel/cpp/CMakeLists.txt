cmake_minimum_required(VERSION 3.20)
project(andy_kernel LANGUAGES C CXX)

set(CMAKE_C_STANDARD 11)
set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)

# Real LD_PRELOAD shared library turning GKI madvise THP into automatic 2 MiB hugepages for >=2 MiB anon mmaps.
add_library(andy_thp_preload SHARED andy_thp_preload.c)
target_link_libraries(andy_thp_preload PRIVATE dl)
target_compile_options(andy_thp_preload PRIVATE -O3 -Wall -Wextra -Werror)

enable_testing()
add_executable(test_kernel_uapi test_kernel_uapi.cpp)
target_compile_options(test_kernel_uapi PRIVATE -O2 -Wall -Wextra -Werror)
add_test(NAME test_kernel_uapi COMMAND test_kernel_uapi)
