#!/bin/sh
# Cargo rustc wrapper (see .cargo/config.toml): repairs proc-macro dylibs
# that Apple's linker leaves unloadable.
#
# Apple's ld (Xcode 27) gives some dylibs a string table that is not 8-byte
# aligned, depending on their contents, and macOS 27.2's dyld refuses to load
# them ("mis-aligned LINKEDIT string pool"). rustc loads every proc-macro
# dylib, so one bad link fails the build. After rustc links a proc-macro this
# realigns it (scripts/fix-macho-strtab.py); aligned files are left alone.
# Rust's bundled lld is not an option: it cannot read the macOS 27 SDK stubs.
#
# Cargo calls this as: rustc-wrapper.sh <rustc> <args...>
rustc="$1"
shift

case "$(uname -s) $*" in
  Darwin*"--crate-type proc-macro"*) ;;
  *) exec "$rustc" "$@" ;;
esac

"$rustc" "$@" || exit $?

# Output is <out-dir>/lib<crate-name><extra-filename>.dylib.
out_dir="" crate="" extra=""
prev=""
for arg in "$@"; do
  case "$prev" in
    --out-dir) out_dir="$arg" ;;
    --crate-name) crate="$arg" ;;
    -C) case "$arg" in extra-filename=*) extra="${arg#extra-filename=}" ;; esac ;;
  esac
  prev="$arg"
done
dylib="$out_dir/lib$crate$extra.dylib"
if [ -n "$out_dir" ] && [ -f "$dylib" ]; then
  python3 -I "$(dirname "$0")/fix-macho-strtab.py" "$dylib" || exit $?
fi
exit 0
