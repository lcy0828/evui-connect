cmake_minimum_required(VERSION 3.22)
project(evui_tesla_native LANGUAGES CXX)

set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)

set(EVUI_FIRMWARE_PROFILE "${CMAKE_CURRENT_SOURCE_DIR}/profiles/infoz-2026.26.300.12.cmake"
    CACHE FILEPATH "Target Tesla firmware Build ID & offset profile")
include("${EVUI_FIRMWARE_PROFILE}")

foreach(REQUIRED_VAR
    EVUI_QTCAR_GUI_BUILD_ID
    EVUI_QTCAR_FRAMEWORK_BUILD_ID
    EVUI_QTCAR_QTCORE_BUILD_ID
    EVUI_QTCAR_VIEW_SIZE
    EVUI_STW_VOLUME_TARGET_OFFSET
    EVUI_STW_VOLUME_SOURCE_OFFSET
    EVUI_STW_BUTTON_TOP_OFFSET
    EVUI_STW_BUTTON_BOTTOM_OFFSET
    EVUI_STW_BUTTON_MIDDLE_OFFSET
    EVUI_STW_BUTTON_VOICE_OFFSET
    EVUI_LIBC_DLOPEN_OFFSET
    EVUI_LIBC_DLERROR_OFFSET)
    if(NOT DEFINED ${REQUIRED_VAR} OR "${${REQUIRED_VAR}}" STREQUAL "")
        message(FATAL_ERROR "Missing required firmware profile definition: ${REQUIRED_VAR}")
    endif()
endforeach()

add_library(evui_tesla_headers INTERFACE)
target_include_directories(evui_tesla_headers INTERFACE
    "${CMAKE_CURRENT_SOURCE_DIR}/include"
    "${CMAKE_CURRENT_SOURCE_DIR}/qtcar-plugin"
)
target_compile_definitions(evui_tesla_headers INTERFACE
    EVUI_QTCAR_GUI_BUILD_ID="${EVUI_QTCAR_GUI_BUILD_ID}"
    EVUI_QTCAR_FRAMEWORK_BUILD_ID="${EVUI_QTCAR_FRAMEWORK_BUILD_ID}"
    EVUI_QTCAR_QTCORE_BUILD_ID="${EVUI_QTCAR_QTCORE_BUILD_ID}"
    EVUI_QTCAR_VIEW_SIZE=${EVUI_QTCAR_VIEW_SIZE}
    EVUI_STW_VOLUME_TARGET_OFFSET=${EVUI_STW_VOLUME_TARGET_OFFSET}
    EVUI_STW_VOLUME_SOURCE_OFFSET=${EVUI_STW_VOLUME_SOURCE_OFFSET}
    EVUI_STW_BUTTON_TOP_OFFSET=${EVUI_STW_BUTTON_TOP_OFFSET}
    EVUI_STW_BUTTON_BOTTOM_OFFSET=${EVUI_STW_BUTTON_BOTTOM_OFFSET}
    EVUI_STW_BUTTON_MIDDLE_OFFSET=${EVUI_STW_BUTTON_MIDDLE_OFFSET}
    EVUI_STW_BUTTON_VOICE_OFFSET=${EVUI_STW_BUTTON_VOICE_OFFSET}
    EVUI_LIBC_DLOPEN_OFFSET=${EVUI_LIBC_DLOPEN_OFFSET}
    EVUI_LIBC_DLERROR_OFFSET=${EVUI_LIBC_DLERROR_OFFSET}
)

option(EVUI_BUILD_LINUX_PRESENTER "Build Linux X11 + VA-API hardware presenter & QtCar plugin" OFF)
if(CMAKE_SYSTEM_NAME STREQUAL "Linux" AND EVUI_BUILD_LINUX_PRESENTER)
    find_package(PkgConfig REQUIRED)
    pkg_check_modules(PRESENTER_DEPS REQUIRED IMPORTED_TARGET x11 xext libva libva-x11 libavcodec libavutil libswresample alsa opus)

    add_executable(evui-tesla-presenter presenter/evui_vaapi_presenter.cpp)
    target_link_libraries(evui-tesla-presenter PRIVATE evui_tesla_headers PkgConfig::PRESENTER_DEPS dl pthread)
    target_link_options(evui-tesla-presenter PRIVATE -static-libstdc++ -static-libgcc)

    # `libEvuiQtCarView.so`: In-process QtCar 6-scenario view & steering-wheel bridge (`LoadPlugin` ABI).
    # Undefined Qt4/QtCar host symbols resolve against QtCar's already-loaded libraries at `dlopen` time,
    # and are verified offline against the extracted 2026.26.300.12 RootFS via `evui-qtcar-verify --verify-plugin`.
    add_library(EvuiQtCarView SHARED qtcar-plugin/evui_qtcar_view.cpp)
    set_target_properties(EvuiQtCarView PROPERTIES
        OUTPUT_NAME "EvuiQtCarView"
        SOVERSION "1"
        CXX_VISIBILITY_PRESET hidden
        VISIBILITY_INLINES_HIDDEN ON
    )
    target_compile_options(EvuiQtCarView PRIVATE -fno-exceptions)
    target_link_libraries(EvuiQtCarView PRIVATE evui_tesla_headers dl)
    target_link_options(EvuiQtCarView PRIVATE -Wl,--allow-shlib-undefined -Wl,--exclude-libs,ALL)

    add_executable(evui-qtcar-verify qtcar-plugin/evui_qtcar_verify.cpp)
    target_link_libraries(evui-qtcar-verify PRIVATE evui_tesla_headers dl)
    target_link_options(evui-qtcar-verify PRIVATE -static-libstdc++ -static-libgcc)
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
