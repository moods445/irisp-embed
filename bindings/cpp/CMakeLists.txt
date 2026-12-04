cmake_minimum_required(VERSION 3.16)
project(irisp_embed_cpp LANGUAGES CXX)

set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)

# Point this at libirisp_embed.so / .dylib / .dll (plus import lib on Windows).
set(IRISP_EMBED_LIB_PATH "" CACHE FILEPATH "Path to the irisp_embed shared library")

if(NOT IRISP_EMBED_LIB_PATH)
  file(GLOB IRISP_EMBED_CANDIDATES
    "${CMAKE_CURRENT_SOURCE_DIR}/../../target/release/libirisp_embed.so"
    "${CMAKE_CURRENT_SOURCE_DIR}/../../target/release/libirisp_embed.dylib"
    "${CMAKE_CURRENT_SOURCE_DIR}/../../target/release/irisp_embed.dll"
    "${CMAKE_CURRENT_SOURCE_DIR}/../../dist/lib/libirisp_embed.so"
    "${CMAKE_CURRENT_SOURCE_DIR}/../../dist/lib/libirisp_embed.dylib"
    "${CMAKE_CURRENT_SOURCE_DIR}/../../dist/lib/irisp_embed.dll"
  )
  if(IRISP_EMBED_CANDIDATES)
    list(GET IRISP_EMBED_CANDIDATES 0 IRISP_EMBED_LIB_PATH)
  endif()
endif()

if(NOT IRISP_EMBED_LIB_PATH)
  message(FATAL_ERROR
    "libirisp_embed not found. Run `cargo build -p irisp-embed-ffi --release` "
    "or pass -DIRISP_EMBED_LIB_PATH=/path/to/libirisp_embed.so")
endif()

get_filename_component(IRISP_EMBED_DIR "${IRISP_EMBED_LIB_PATH}" DIRECTORY)

add_library(irisp_embed::shared SHARED IMPORTED)
set_target_properties(irisp_embed::shared PROPERTIES
  IMPORTED_LOCATION "${IRISP_EMBED_LIB_PATH}"
  INTERFACE_INCLUDE_DIRECTORIES "${CMAKE_CURRENT_SOURCE_DIR}/include"
  INTERFACE_COMPILE_DEFINITIONS "IRISP_EMBED_SHARED")

add_executable(irisp_cpp_chat examples/chat.cpp)
target_link_libraries(irisp_cpp_chat PRIVATE irisp_embed::shared)
set_target_properties(irisp_cpp_chat PROPERTIES BUILD_RPATH "${IRISP_EMBED_DIR}")

add_executable(irisp_cpp_smoke tests/smoke.cpp)
target_link_libraries(irisp_cpp_smoke PRIVATE irisp_embed::shared)
set_target_properties(irisp_cpp_smoke PROPERTIES BUILD_RPATH "${IRISP_EMBED_DIR}")

enable_testing()
add_test(NAME cpp_smoke COMMAND irisp_cpp_smoke)
