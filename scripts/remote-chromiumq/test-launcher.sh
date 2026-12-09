#!/usr/bin/env bash
set -euo pipefail

launcher=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)/chromiumQ
fixture=$(mktemp -d)
trap 'rm -rf -- "$fixture"' EXIT
mkdir -p "$fixture/bin" "$fixture/home"

export HOME="$fixture/home"
export XDG_CONFIG_HOME="$HOME/.config"
export CHROMIUMQ_VIEW_URL='https://remote-view.example.invalid/i?mode=fixture&case=app'
export LAUNCH_LOG="$fixture/launch.log"

stub() {
  cat > "$fixture/bin/$1" <<'STUB'
#!/bin/bash
printf '%s\n' "${0##*/}" "$@" >> "$LAUNCH_LOG"
STUB
  chmod +x "$fixture/bin/$1"
}

run_launcher() {
  OSTYPE="$1" PATH="$fixture/bin" /bin/bash "$launcher"
}

expect_launch() {
  diff -u <(printf '%s\n' "$@") "$LAUNCH_LOG"
  : > "$LAUNCH_LOG"
}

stub chromium
run_launcher linux-fixture
expect_launch chromium "--app=$CHROMIUMQ_VIEW_URL"
printf 'PASS: Chromium receives the HTTPS fixture as one app argument\n'
rm "$fixture/bin/chromium"
stub google-chrome
stub xdg-open
run_launcher linux-fixture
expect_launch google-chrome "--app=$CHROMIUMQ_VIEW_URL"

printf 'exit 1\n' >> "$fixture/bin/google-chrome"
run_launcher linux-fixture
expect_launch google-chrome "--app=$CHROMIUMQ_VIEW_URL" xdg-open "$CHROMIUMQ_VIEW_URL"
rm "$fixture/bin/google-chrome"

cat > "$fixture/bin/open" <<'STUB'
#!/bin/bash
printf '%s\n' open "$@" >> "$LAUNCH_LOG"
[[ $* == "$OPEN_SUCCESS" ]]
STUB
chmod +x "$fixture/bin/open"
export OPEN_SUCCESS="-na Chromium --args --app=$CHROMIUMQ_VIEW_URL"
run_launcher darwin-fixture
expect_launch open -na Chromium --args "--app=$CHROMIUMQ_VIEW_URL"

OPEN_SUCCESS="-na Google Chrome --args --app=$CHROMIUMQ_VIEW_URL"
run_launcher darwin-fixture
expect_launch open -na Chromium --args "--app=$CHROMIUMQ_VIEW_URL" \
  open -na 'Google Chrome' --args "--app=$CHROMIUMQ_VIEW_URL"

OPEN_SUCCESS="$CHROMIUMQ_VIEW_URL"
run_launcher darwin-fixture
expect_launch open -na Chromium --args "--app=$CHROMIUMQ_VIEW_URL" \
  open -na 'Google Chrome' --args "--app=$CHROMIUMQ_VIEW_URL" open "$CHROMIUMQ_VIEW_URL"

OPEN_SUCCESS=
run_launcher darwin-fixture
expect_launch open -na Chromium --args "--app=$CHROMIUMQ_VIEW_URL" \
  open -na 'Google Chrome' --args "--app=$CHROMIUMQ_VIEW_URL" \
  open "$CHROMIUMQ_VIEW_URL" xdg-open "$CHROMIUMQ_VIEW_URL"

config_url='https://remote-view.example.invalid/i?mode=default'
mkdir -p "$XDG_CONFIG_HOME/chromiumQ"
printf '%s' "$config_url" > "$XDG_CONFIG_HOME/chromiumQ/view-url"
run_launcher linux-fixture
expect_launch xdg-open "$CHROMIUMQ_VIEW_URL"
unset CHROMIUMQ_VIEW_URL
run_launcher linux-fixture
expect_launch xdg-open "$config_url"

for invalid in 'http://remote-view.example.invalid/i' 'https://user:pass@remote-view.example.invalid/i' 'https:///i'; do
  if CHROMIUMQ_VIEW_URL="$invalid" run_launcher linux-fixture 2>"$fixture/error"; then
    printf 'FAIL: invalid URL was accepted\n' >&2
    exit 1
  fi
  grep -F 'Use an HTTPS Remote View URL' "$fixture/error" >/dev/null
  [[ ! -s $LAUNCH_LOG ]]
done

rm "$XDG_CONFIG_HOME/chromiumQ/view-url"
if run_launcher linux-fixture 2>"$fixture/error"; then
  printf 'FAIL: missing URL was accepted\n' >&2
  exit 1
fi
grep -F 'Set CHROMIUMQ_VIEW_URL' "$fixture/error" >/dev/null
[[ ! -s $LAUNCH_LOG ]]

rm "$fixture/bin/xdg-open"
if CHROMIUMQ_VIEW_URL="$config_url" run_launcher linux-fixture 2>"$fixture/error"; then
  printf 'FAIL: no browser but the launcher succeeded\n' >&2
  exit 1
fi
grep -F 'No browser could open Remote View' "$fixture/error" >/dev/null
printf 'PASS: browser fallbacks, config precedence, and validation\n'
