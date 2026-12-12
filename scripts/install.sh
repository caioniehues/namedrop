#!/bin/sh
set -eu

repo_root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd -P)
remove=no
print_config=no

while [ "$#" -gt 0 ]; do
  case "$1" in
    --remove) remove=yes ;;
    --print-config) print_config=yes ;;
    --yes) ;;
    -h|--help)
      printf '%s\n' \
        'Usage: sh scripts/install.sh [--print-config] [--remove] [--yes]' \
        'Build Namedrop (release), install ~/.local/bin/namedrop, and register Rex, Antigravity (agy), and pi.'
      exit 0
      ;;
    *)
      printf 'Unknown argument: %s\n' "$1" >&2
      exit 64
      ;;
  esac
  shift
done

if [ -z "${HOME:-}" ]; then
  printf '%s\n' 'Namedrop install needs HOME set to your home directory.' >&2
  exit 69
fi
case "$HOME" in
  /*) ;;
  *)
    printf '%s\n' 'Namedrop install needs an absolute HOME.' >&2
    exit 69
    ;;
esac

install_dir="$HOME/.local/bin"
target_bin="$install_dir/namedrop"
release_bin="$repo_root/target/release/namedrop"

if [ "$remove" = yes ]; then
  runner=""
  if [ -x "$target_bin" ]; then
    runner="$target_bin"
  elif [ -x "$release_bin" ]; then
    runner="$release_bin"
  else
    printf '%s\n' 'Namedrop binary not found at ~/.local/bin/namedrop or target/release/namedrop.' >&2
    exit 69
  fi
  "$runner" install --remove --input-json '{"confirmed":true}'
  if [ -f "$target_bin" ] || [ -L "$target_bin" ]; then
    rm -f "$target_bin"
  fi
  printf '%s\n' 'Removed Namedrop from Rex, Antigravity, pi, and ~/.local/bin/namedrop (state preserved).'
  exit 0
fi

if ! command -v cargo >/dev/null 2>&1; then
  printf '%s\n' 'Namedrop install requires cargo on PATH to build the release binary.' >&2
  exit 69
fi

printf '%s\n' 'Building Namedrop release binary...'
cargo build --release --manifest-path "$repo_root/Cargo.toml"

if [ ! -f "$release_bin" ]; then
  printf 'Expected release binary at %s after build.\n' "$release_bin" >&2
  exit 69
fi

mkdir -p "$install_dir"
tmp_bin="$install_dir/.namedrop.tmp.$$"
trap 'rm -f "$tmp_bin"' EXIT INT TERM
cp "$release_bin" "$tmp_bin"
chmod 0755 "$tmp_bin"
mv -f "$tmp_bin" "$target_bin"
trap - EXIT INT TERM

if [ "$print_config" = yes ]; then
  "$target_bin" install --print-config --input-json '{"confirmed":true}'
else
  "$target_bin" install --input-json '{"confirmed":true}'
fi

case ":${PATH:-}:" in
  *":$install_dir:"*) ;;
  *)
    printf '\nAdd %s to your PATH:\n  export PATH="$HOME/.local/bin:$PATH"\n' "$install_dir"
    ;;
esac
