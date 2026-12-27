cmake_minimum_required(VERSION 3.21)
project(moq-in-tree LANGUAGES C CXX)

set(package "${CMAKE_CURRENT_SOURCE_DIR}/../../../${wrapper}/moq")
add_subdirectory("${package}" moq)
add_executable(probe "${package}/test/probe.${wrapper}")
target_link_libraries(probe PRIVATE moq::${wrapper})
# Exercise Xcode's "Link Binary With Libraries" phase, which searches by name.
set_property(TARGET probe PROPERTY XCODE_LINK_BUILD_PHASE_MODE KNOWN_LOCATION)
