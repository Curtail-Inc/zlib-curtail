# The C check built the way a CMake project uses zlib: find_package(ZLIB) and ZLIB::ZLIB.
# Configure with -DZLIB_ROOT=<install prefix>; tests/c/run.sh does this.
cmake_minimum_required(VERSION 3.16)
project(zlib_curtail_check C)
find_package(ZLIB 1.3.1 REQUIRED)
add_executable(check check.c)
target_link_libraries(check ZLIB::ZLIB)
