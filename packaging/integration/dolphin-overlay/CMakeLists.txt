cmake_minimum_required(VERSION 3.20)
project(driftfoldersync-overlay LANGUAGES CXX)

find_package(ECM REQUIRED NO_MODULE)
set(CMAKE_MODULE_PATH ${ECM_MODULE_PATH})
include(KDEInstallDirs)
include(KDECMakeSettings)
include(KDECompilerSettings NO_POLICY_SCOPE)

set(CMAKE_LIBRARY_OUTPUT_DIRECTORY ${CMAKE_BINARY_DIR}/bin)
find_package(Qt6 REQUIRED COMPONENTS Core DBus)
find_package(KF6 REQUIRED COMPONENTS KIO CoreAddons)

kcoreaddons_add_plugin(driftfoldersync-overlay SOURCES driftfoldersync-overlay.cpp INSTALL_NAMESPACE "kf6/overlayicon")
target_link_libraries(driftfoldersync-overlay KF6::KIOCore Qt6::DBus)
