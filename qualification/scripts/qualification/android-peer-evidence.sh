#!/usr/bin/env bash
set -euo pipefail

device=$1
evidence=$2
sdk=${ANDROID_HOME:?Android SDK unavailable on the runner}
fixture=fixtures/android-peer
package=org.ioslinuxqualification.androidpeer
bundle=org.ioslinuxqualification.reference
tools="$sdk/build-tools/35.0.0"
platform="$sdk/platforms/android-35/android.jar"
image='system-images;android-35;google_apis;x86_64'
avd_name=ios-qualification-peer
adb=("$sdk/platform-tools/adb" -s emulator-5554)
work=$(mktemp -d "$RUNNER_TEMP/android-peer.XXXXXX")
export ANDROID_USER_HOME="$work/android"
export ANDROID_EMULATOR_HOME="$ANDROID_USER_HOME"
export ANDROID_AVD_HOME="$ANDROID_USER_HOME/avd"
emulator=''
reverse_port=''
kvm_lease=false
cleanup() {
  if [[ -n "$reverse_port" ]]; then
    timeout 10 "${adb[@]}" reverse --remove "tcp:$reverse_port" >/dev/null 2>&1 || true
  fi
  if [[ -n "$emulator" ]]; then
    timeout 10 "${adb[@]}" emu kill >/dev/null 2>&1 || kill "$emulator" 2>/dev/null || true
    wait "$emulator" 2>/dev/null || true
  fi
  if [[ "$kvm_lease" == true ]]; then sudo setfacl -x "u:$(id -un)" /dev/kvm; fi
  rm -rf "$work"
}
{
  trap cleanup EXIT
  uname -m
  stat -c '/dev/kvm type=%F mode=%a' /dev/kvm
  free -m
  df -h "$RUNNER_TEMP"
  if [[ ! -r /dev/kvm || ! -w /dev/kvm ]]; then
    sudo setfacl -m "u:$(id -un):rw" /dev/kvm
    kvm_lease=true
  fi
  mkdir -p "$ANDROID_AVD_HOME"
  "$sdk/cmdline-tools/latest/bin/sdkmanager" --install emulator platform-tools "$image" 'build-tools;35.0.0' 'platforms;android-35'
  qemu="$sdk/emulator/qemu/linux-x86_64/qemu-system-x86_64"
  dpkg-query -W libpulse0
  LD_LIBRARY_PATH="$sdk/emulator/lib64:$sdk/emulator/lib64/qt/lib" ldd "$qemu" | tee "$evidence/android-emulator-libraries.txt"
  if grep -F 'not found' "$evidence/android-emulator-libraries.txt"; then
    echo 'The emulator has unresolved shared libraries.' >&2
    exit 1
  fi
  "$sdk/emulator/emulator" -accel-check
  "$sdk/emulator/emulator" -version
  grep -E '^(Pkg.Revision|AndroidVersion.ApiLevel|SystemImage.Abi)=' \
    "$sdk/system-images/android-35/google_apis/x86_64/source.properties"
  printf 'no\n' | "$sdk/cmdline-tools/latest/bin/avdmanager" create avd --force --name "$avd_name" \
    --package "$image" --path "$ANDROID_AVD_HOME/$avd_name.avd"
  test -s "$ANDROID_AVD_HOME/$avd_name.avd/config.ini"
  grep -Fx "path=$ANDROID_AVD_HOME/$avd_name.avd" "$ANDROID_AVD_HOME/$avd_name.ini"
  "$sdk/emulator/emulator" -list-avds | tee "$evidence/android-visible-avds.txt" | grep -Fx "$avd_name"
  mkdir "$work/classes" "$work/dex"
  javac --release 8 -cp "$platform" -d "$work/classes" "$fixture/PeerActivity.java"
  jar --create --file "$work/classes.jar" -C "$work/classes" .
  "$tools/d8" --lib "$platform" --min-api 23 --output "$work/dex" "$work/classes.jar"
  "$tools/aapt2" link -I "$platform" --manifest "$fixture/AndroidManifest.xml" -o "$work/peer-unaligned.apk"
  zip -j "$work/peer-unaligned.apk" "$work/dex/classes.dex"
  "$tools/zipalign" -f 4 "$work/peer-unaligned.apk" "$work/peer.apk"
  keytool -genkeypair -keystore "$work/peer.jks" -storepass android -keypass android \
    -alias qualification -keyalg RSA -keysize 2048 -validity 1 -dname 'CN=Local Synthetic Qualification'
  "$tools/apksigner" sign --ks "$work/peer.jks" --ks-pass pass:android "$work/peer.apk"
  "$tools/apksigner" verify "$work/peer.apk"
  sha256sum "$fixture/AndroidManifest.xml" "$fixture/PeerActivity.java" "$work/peer.apk"

  token=$(openssl rand -hex 16)
  documents=$(timeout 25 x86sim --phone "$device" get_app_container "$bundle" data)/Documents
  rm -f "$documents/peer-ready.txt" "$documents/peer-result.txt"
  printf 'ios_listener_launch_started=%s\n' "$(date -u +%FT%TZ)"
  timeout 75 x86sim --phone "$device" launch --terminate-running-process --env QUALIFICATION_PEER_ROLE=host \
    --env "QUALIFICATION_PEER_TOKEN=$token" --env QUALIFICATION_PEER_ROUNDS=4 \
    --env QUALIFICATION_PEER_WAIT_FOR_ANDROID=1 "$bundle"
  for (( attempt = 0; attempt < 45; attempt++ )); do
    [[ ! -s "$documents/peer-ready.txt" ]] || break
    sleep 1
  done
  port=$(< "$documents/peer-ready.txt")
  [[ "$port" =~ ^[0-9]{1,5}$ ]] && (( port > 0 && port < 65536 ))
  ss -H -ltn "sport = :$port" | tee "$evidence/android-peer-loopback.txt" |
    awk -v expected="127.0.0.1:$port" '$4 == expected { print; found = 1 } $4 != expected { foreign = 1 } END { exit !(found && !foreign) }'
  printf 'ios_listener_verified_before_android_boot=%s\n' "$(date -u +%FT%TZ)"

  boot_start=$SECONDS
  "$sdk/emulator/emulator" -avd "$avd_name" -port 5554 -no-window -no-audio -no-boot-anim \
    -no-snapshot -gpu swiftshader_indirect -accel on -memory 2048 -cores 2 \
    > "$evidence/android-emulator.log" 2>&1 &
  emulator=$!
  while [[ "$(timeout 5 "${adb[@]}" shell getprop sys.boot_completed 2>/dev/null | tr -d '\r' || true)" != 1 ]]; do
    if ! kill -0 "$emulator" 2>/dev/null || (( SECONDS - boot_start >= 240 )); then
      tail -n 80 "$evidence/android-emulator.log"
      exit 1
    fi
    sleep 2
  done
  printf 'android_boot_seconds=%s\n' "$((SECONDS - boot_start))"
  timeout 60 "${adb[@]}" install -t "$work/peer.apk"
  "${adb[@]}" shell getprop ro.build.version.sdk
  timeout 10 "${adb[@]}" shell ip -4 route get 10.0.2.2 > "$evidence/android-emulator-host-route.txt" 2>&1 || true
  timeout 15 "${adb[@]}" reverse --no-rebind "tcp:$port" "tcp:$port"
  reverse_port=$port
  timeout 10 "${adb[@]}" reverse --list | tee "$evidence/android-adb-reverse.txt" |
    awk -v endpoint="tcp:$port" '$2 == endpoint && $3 == endpoint { found = 1 } END { exit !found }'
  printf 'android_transport=adb-reverse-tcp\n'

  timeout 30 "${adb[@]}" shell am start -W -n "$package/.PeerActivity" --es room "$token" --ei port "$port"
  for (( attempt = 0; attempt < 45; attempt++ )); do
    if timeout 8 "${adb[@]}" shell run-as "$package" cat files/peer-observations.json > "$evidence/android-peer.json" 2>/dev/null &&
        jq -e '.outcome == "passed" or .outcome == "failed"' "$evidence/android-peer.json" >/dev/null; then
      break
    fi
    sleep 1
  done
  timeout 20 "${adb[@]}" exec-out screencap -p > "$evidence/android-peer.png" || true
  timeout 15 x86sim --phone "$device" screenshot "$evidence/ios-android-peer.png" || true
  timeout 10 "${adb[@]}" logcat -d -s QualificationPeer AndroidRuntime > "$evidence/android-peer-logcat.txt" || true
  [[ ! -s "$documents/peer-result.txt" ]] || cp "$documents/peer-result.txt" "$evidence/ios-peer-result.txt"
  jq -e '.outcome == "passed" and ([.samples[].round] == [1,2,3,4]) and all(.samples[]; .bytes == 39)' \
    "$evidence/android-peer.json"
  grep -Fxq 'host passed rounds=4' "$evidence/ios-peer-result.txt"
} 2>&1 | tee "$evidence/android-peer-run.log"
