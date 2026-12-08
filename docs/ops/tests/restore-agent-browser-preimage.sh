#!/usr/bin/env bash
set -euo pipefail

script="${1:-$(dirname -- "${BASH_SOURCE[0]}")/../restore-agent-browser-preimage.sh}"
scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
scratch=$(realpath -- "$scratch")

check_activation_directory() {
  local name=$1
  local foreign_link=${2:-}
  local root="$scratch/$name"
  local bundle="$scratch/$name.bundle"
  local units="$root/.config/systemd/user"
  local activation="$units/$name"
  local managed_unit="agent-browser-fixture.timer"

  mkdir -p -- "$activation"
  chmod 0750 -- "$activation"
  if [[ -n "$foreign_link" ]]; then
    printf 'unrelated unit\n' > "$units/$foreign_link"
    ln -s -- "../$foreign_link" "$activation/$foreign_link"
  fi

  "$script" backup "$root" "$bundle"
  printf 'managed fixture\n' > "$units/$managed_unit"
  ln -s -- "../$managed_unit" "$activation/$managed_unit"

  "$script" restore "$root" "$bundle" --dry-run > "$scratch/$name.plan"
  test -L "$activation/$managed_unit"
  if grep -Fxq "remove .config/systemd/user/$name" "$scratch/$name.plan"; then
    printf 'dry run would remove pre-existing directory %s\n' "$name" >&2
    return 1
  fi

  "$script" restore "$root" "$bundle" > "$scratch/$name.restore"
  test -d "$activation"
  test "$(stat -c %a -- "$activation")" = 750
  test ! -L "$activation/$managed_unit"
  test ! -e "$units/$managed_unit"
  if [[ -n "$foreign_link" ]]; then
    test "$(readlink -- "$activation/$foreign_link")" = "../$foreign_link"
    test "$(cat -- "$units/$foreign_link")" = 'unrelated unit'
  else
    test -z "$(ls -A -- "$activation")"
  fi
}

check_activation_directory default.target.wants
check_activation_directory timers.target.requires unrelated.timer
