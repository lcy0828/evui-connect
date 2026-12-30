cmake_minimum_required(VERSION 3.22)
project(evui_tesla_native LANGUAGES CXX)

set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)

add_library(evui_tesla_headers INTERFACE)
target_include_directories(evui_tesla_headers INTERFACE
    "${CMAKE_CURRENT_SOURCE_DIR}/include"
)

option(EVUI_BUILD_LINUX_PRESENTER "Build firmware-agnostic Linux X11 + VA-API + PipeWire presenter" OFF)
if(CMAKE_SYSTEM_NAME STREQUAL "Linux" AND EVUI_BUILD_LINUX_PRESENTER)
    find_package(PkgConfig REQUIRED)
    pkg_check_modules(PRESENTER_DEPS REQUIRED IMPORTED_TARGET x11 xext libva libva-x11 libavcodec libavutil libswresample alsa opus)

    add_executable(evui-tesla-presenter presenter/evui_vaapi_presenter.cpp)
    target_link_libraries(evui-tesla-presenter PRIVATE evui_tesla_headers PkgConfig::PRESENTER_DEPS dl pthread)
    target_link_options(evui-tesla-presenter PRIVATE -static-libstdc++ -static-libgcc)
endif()

include(CTest)
if(BUILD_TESTING)
    add_executable(driving_layout_policy_test tests/driving_layout_policy_test.cpp)
    target_link_libraries(driving_layout_policy_test PRIVATE evui_tesla_headers)
    add_test(NAME driving_layout_policy_test COMMAND driving_layout_policy_test)
    add_executable(picture_fit_test tests/picture_fit_test.cpp)
    target_link_libraries(picture_fit_test PRIVATE evui_tesla_headers)
    add_test(NAME picture_fit_test COMMAND picture_fit_test)
endif()
