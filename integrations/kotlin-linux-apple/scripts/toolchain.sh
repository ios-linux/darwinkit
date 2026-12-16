#!/usr/bin/env bash
# Construct a destination-specific Linux executable view of a staged Xcode toolchain.
set -euo pipefail
[[ ${GITHUB_ACTIONS:-} == true ]]
dest=$1
llvm_tools=$2
apple_usr=$3
mkdir "$dest"
mkdir "$dest/bin" "$dest/lib"
for spec in ld:ld64.lld libtool:llvm-libtool-darwin strip:llvm-strip dsymutil:dsymutil clang:clang clang++:clang++; do
  name=${spec%:*}
  src=$llvm_tools/bin/${spec#*:}
  if [[ $name == ld && -n ${LD64_LLD:-} && -x ${LD64_LLD:-} ]]; then
    src=$LD64_LLD
  fi
  test -x "$src"
  if [[ $name == ld || $name == libtool || $name == strip ]]; then
    printf '#!/usr/bin/env bash\nexec %q "$@"\n' "$src" > "$dest/bin/$name"
    chmod +x "$dest/bin/$name"
  else
    ln -s "$src" "$dest/bin/$name"
  fi
done
for dir in clang swift; do
  test -d "$apple_usr/lib/$dir"
  ln -s "$apple_usr/lib/$dir" "$dest/lib/$dir"
done
