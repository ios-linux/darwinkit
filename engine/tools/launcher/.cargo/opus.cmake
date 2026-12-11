# x86Sim: CMake toolchain file for audiopus_sys's bundled libopus (set in config.toml). audiopus_sys links
# <out>/lib, but GNUInstallDirs installs into lib64 on Fedora / RHEL-style systems, so the link failed there.
set(CMAKE_INSTALL_LIBDIR lib CACHE PATH "")
