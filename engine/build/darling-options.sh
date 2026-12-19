#!/bin/sh
# darling-options.sh --args | BUILD-DIR: Darling's CMake options as x86Sim builds and ships it.
#   --args       print them, one -D option per line, for the first configure
#   BUILD-DIR    apply them to a configured build dir whose cache differs (a dir configured before is switched over)
# Used by make darling-configure and build/release/build.sh. Left out, as nothing in x86Sim, its boot or `x86sim dev`
# uses them (docs/REPOS.md, "What x86Sim builds of Darling"):
#   - the python, ruby and perl components (stock without them; x86sim dev brings its own Ruby and Python)
#   - DARLING_OMIT_UNITS: three old libressl versions, vim, bind9, openssh, groff, man, screen, nano, mail, cups, dbuskit
#   - the desktop applications (DARLING_APPS) and the host tests of Darling's build tools (DARLING_HOST_TESTS)
#   - the Swift overlays (SWIFT_TOOLCHAIN=OFF: their submodules are not checked out, build/submodules.sh) and AssetKit
set -e
opts="COMPONENTS=cli,gui_frameworks,gui_stubs
DARLING_OMIT_UNITS=libressl-2.2.9;libressl-2.5.5;libressl-2.6.5;vim;bind9;openssh;groff;man;screen;nano;mail_cmds;cups;dbuskit
DARLING_APPS=OFF
DARLING_HOST_TESTS=OFF
SWIFT_TOOLCHAIN=OFF
DARLING_ASSETKIT=OFF"
if [ "$1" = --args ]; then
	echo "$opts" | sed 's/^/-D/'
	exit 0
fi
B=${1:?usage: darling-options.sh --args | BUILD-DIR}
# reconfigure only when a setting differs (configuring Darling takes a while); the cache gives each a type
same=true
while IFS= read -r o; do
	grep -qxF "${o%%=*}:$(sed -n "s/^${o%%=*}:\([A-Z]*\)=.*/\1/p" "$B/CMakeCache.txt" | head -1)=${o#*=}" "$B/CMakeCache.txt" \
		|| same=false
done <<EOT
$opts
EOT
$same && exit 0
echo "$opts" | sed 's/^/-D/' | tr '\n' '\0' | xargs -0 cmake "$B" >/dev/null
