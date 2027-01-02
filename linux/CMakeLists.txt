cmake_minimum_required(VERSION 3.22)
project(Lumen LANGUAGES CXX)
set_property(DIRECTORY APPEND PROPERTY CMAKE_CONFIGURE_DEPENDS ../Cargo.toml)
file(STRINGS ../Cargo.toml version REGEX "^version = " LIMIT_COUNT 1) # The host's and this window's.
string(REGEX MATCH "[0-9]+[.][0-9]+" version "${version}")
set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
find_package(Qt6 6.4 REQUIRED COMPONENTS Widgets DBus Network OpenGLWidgets)
add_library(parts STATIC parts.cpp)
target_link_libraries(parts PUBLIC Qt6::Widgets)
add_library(home STATIC home.cpp pairing.cpp vault.cpp)
target_link_libraries(home PUBLIC parts Qt6::DBus Qt6::Network)
target_compile_definitions(home PUBLIC LUMEN_VERSION="${version}")

find_package(PkgConfig REQUIRED)
pkg_check_modules(Media REQUIRED IMPORTED_TARGET libavcodec libavutil libpipewire-0.3>=0.3.50 opus)
set(rust_dir "${CMAKE_CURRENT_BINARY_DIR}/rust")
set(client "${rust_dir}/release/liblumen_client.a")
add_custom_target(client-build
    COMMAND cargo build --locked --release -p lumen-client --features wayland --target-dir "${rust_dir}"
    WORKING_DIRECTORY "${CMAKE_CURRENT_SOURCE_DIR}/.."
    BYPRODUCTS "${client}"
    VERBATIM)
add_library(session STATIC apps.cpp link.cpp stream.cpp stream.h screen.cpp input.cpp)
set_target_properties(session PROPERTIES AUTOMOC ON)
target_link_libraries(session PUBLIC home Qt6::OpenGLWidgets PkgConfig::Media)
add_executable(lumen-viewer main.cpp decoder.cpp audio.cpp)
add_dependencies(lumen-viewer client-build)
target_link_libraries(lumen-viewer PRIVATE session home "${client}" ${CMAKE_DL_LIBS})

include(GNUInstallDirs)
# The host asks in this window whether a device may control this desktop. It lies on Plasma's overlay layer, because every
# ordinary window would take the keyboard. Without that library the host asks in a notice.
find_package(LayerShellQt QUIET)
pkg_check_modules(Wayland IMPORTED_TARGET wayland-client)
if(LayerShellQt_FOUND AND Wayland_FOUND)
    add_executable(lumen-ask ask.cpp)
    target_link_libraries(lumen-ask PRIVATE parts Qt6::Network LayerShellQt::Interface PkgConfig::Wayland)
    install(TARGETS lumen-ask RUNTIME DESTINATION ${CMAKE_INSTALL_BINDIR})
endif()
configure_file(org.lumen.client.desktop.in org.lumen.client.desktop @ONLY)
install(TARGETS lumen-viewer RUNTIME DESTINATION ${CMAKE_INSTALL_BINDIR})
install(FILES "${CMAKE_CURRENT_BINARY_DIR}/org.lumen.client.desktop" DESTINATION ${CMAKE_INSTALL_DATADIR}/applications)
install(DIRECTORY icons/hicolor DESTINATION ${CMAKE_INSTALL_DATADIR}/icons FILES_MATCHING PATTERN "*/apps/*")

include(CTest)
if(BUILD_TESTING)
    find_package(Qt6 REQUIRED COMPONENTS Test)
    add_executable(viewer-tests tests.cpp)
    target_link_libraries(viewer-tests PRIVATE session Qt6::Test)
    add_dependencies(viewer-tests lumen-viewer)
    target_compile_definitions(viewer-tests PRIVATE LUMEN_VIEWER="$<TARGET_FILE:lumen-viewer>")
    if(TARGET lumen-ask)
        add_dependencies(viewer-tests lumen-ask)
        target_compile_definitions(viewer-tests PRIVATE LUMEN_ASK="$<TARGET_FILE:lumen-ask>")
    endif()
    add_test(NAME viewer-tests COMMAND xvfb-run -a -s "-screen 0 1440x932x24 -nolisten tcp -extension DRI3"
        $<TARGET_FILE:viewer-tests> -platform xcb)
    set_tests_properties(viewer-tests PROPERTIES TIMEOUT 90 ENVIRONMENT
        "LIBGL_ALWAYS_SOFTWARE=1;DBUS_SYSTEM_BUS_ADDRESS=disabled:;DBUS_SESSION_BUS_ADDRESS=disabled:")
    add_executable(vault-tests tests/vault.cpp)
    target_link_libraries(vault-tests PRIVATE home)
    add_test(NAME vault-tests COMMAND dbus-run-session
        --config-file=${CMAKE_CURRENT_SOURCE_DIR}/tests/session.conf --
        /usr/bin/python3 ${CMAKE_CURRENT_SOURCE_DIR}/tests/wallet.py $<TARGET_FILE:vault-tests>)
    set_tests_properties(vault-tests PROPERTIES TIMEOUT 15)
endif()
