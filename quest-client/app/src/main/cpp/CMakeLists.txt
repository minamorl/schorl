cmake_minimum_required(VERSION 3.22.1)
project("schorl_quest_xr" LANGUAGES CXX)

find_package(OpenXR REQUIRED CONFIG)

add_library(
    schorl_quest_xr
    SHARED
    openxr_app.cpp
)

target_compile_definitions(
    schorl_quest_xr
    PRIVATE
    XR_USE_PLATFORM_ANDROID
    XR_USE_GRAPHICS_API_OPENGL_ES
)

target_link_libraries(
    schorl_quest_xr
    PRIVATE
    OpenXR::openxr_loader
    android
    EGL
    GLESv3
    log
)
