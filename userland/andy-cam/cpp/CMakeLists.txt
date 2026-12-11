cmake_minimum_required(VERSION 3.20)
project(andy_cam LANGUAGES CXX)

set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)

find_package(PkgConfig REQUIRED)
pkg_check_modules(PIPEWIRE REQUIRED IMPORTED_TARGET libpipewire-0.3)

add_library(andy_pw_cam STATIC
    pw_camera_bridge.cpp
)
target_include_directories(andy_pw_cam PUBLIC ${CMAKE_CURRENT_SOURCE_DIR})
target_link_libraries(andy_pw_cam PUBLIC PkgConfig::PIPEWIRE)
target_compile_options(andy_pw_cam PRIVATE -O2 -Wall -Wextra)

enable_testing()
add_executable(test_pw_camera_bridge test_pw_camera_bridge.cpp)
target_link_libraries(test_pw_camera_bridge PRIVATE andy_pw_cam)
target_compile_options(test_pw_camera_bridge PRIVATE -O2 -Wall -Wextra)
add_test(NAME test_andy_pw_cam COMMAND test_pw_camera_bridge)
