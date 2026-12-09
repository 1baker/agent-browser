#!/usr/bin/env bash
# Exercise the launcher using only fake commands and an isolated profile path.
set -euo pipefail

launcher=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)/chromiumq
fixture=$(mktemp -d)
trap 'rm -rf -- "$fixture"' EXIT
mkdir "$fixture/bin" "$fixture/home"

cat > "$fixture/bin/chromium-fixture" <<'STUB'
#!/bin/bash
printf '%s\n' "$WAYLAND_DISPLAY" "$XDG_RUNTIME_DIR" "$@" > "$FIXTURE/args"
touch "$FIXTURE/browser-ready"
STUB
cat > "$fixture/bin/curl" <<'STUB'
#!/bin/bash
printf '%s\n' "${!#}" >> "$FIXTURE/cdp-requests"
[[ -e $FIXTURE/browser-ready ]] || exit 7
printf '{"webSocketDebuggerUrl":"ws://fixture.invalid"}\n'
STUB
cat > "$fixture/bin/agent-browser" <<'STUB'
#!/bin/bash
printf '%s\n' "$@" > "$FIXTURE/viewer-args"
STUB
chmod +x "$fixture/bin/"*

run_launcher() {
    env -i HOME="$fixture/home" PATH="$fixture/bin:/usr/bin:/bin" \
        FIXTURE="$fixture" CHROMIUMQ_BIN="$fixture/bin/chromium-fixture" "$@"
}

run_launcher "$launcher" --remote-view
diff -u - "$fixture/args" <<EXPECTED
wayland-0
/mnt/wslg/runtime-dir
--ozone-platform=wayland
--user-data-dir=$fixture/home/.local/share/chromiumQ/profiles/baker
--password-store=basic
--remote-debugging-address=127.0.0.1
--remote-debugging-port=9333
EXPECTED
diff -u - "$fixture/viewer-args" <<'EXPECTED'
remote-view
open-viewers
--cdp
http://127.0.0.1:9333
EXPECTED

rm -- "$fixture/args" "$fixture/viewer-args"
run_launcher CHROMIUMQ_CDP_PORT=9444 "$launcher" --remote-view
test ! -e "$fixture/args"
test "$(tail -n 1 "$fixture/cdp-requests")" = 'http://127.0.0.1:9444/json/version'
test "$(tail -n 1 "$fixture/viewer-args")" = 'http://127.0.0.1:9444'
rm -- "$fixture/viewer-args"
run_launcher "$launcher"
test ! -e "$fixture/viewer-args"
test ! -e "$fixture/args"

echo 'chromiumQ launcher fixture passed'
