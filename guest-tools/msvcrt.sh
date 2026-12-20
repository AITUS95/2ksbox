# Sourced by every script that builds a guest program with mingw-w64
# (guest-tools/build-*.sh, tools/*-test.sh, scripts/test.sh), after
# msys2-i686.sh where that is sourced too. It sets MCRTDLL, the flag that
# links classic msvcrt.dll, the only C runtime Windows 98 has (README.md
# "CRT"), for use unquoted next to -D__MSVCRT_VERSION__=0x700:
#
# - `-mcrtdll=msvcrt-os` where i686-w64-mingw32-gcc knows it (GCC 14 and
#   newer: Arch, Homebrew, MSYS2). Those toolchains default to the UCRT.
# - empty where it does not (GCC 13: Debian 13, Ubuntu up to 26.04), whose
#   runtime is built for msvcrt.dll already. The probe below links a
#   program and refuses the toolchain if it imports the UCRT, so an old
#   compiler with a UCRT default stops here rather than on a guest.
#
# CC_FOR_MSVCRT names another compiler to probe (default
# i686-w64-mingw32-gcc). With no compiler at all MCRTDLL is left as the
# flag, and the caller's own `command -v` decides what to do. A refused
# toolchain exits the sourcing script, unless MSVCRT_SOFT=1 (the test
# suite, whose guest checks then SKIP or build without the program).
msvcrt_probe() {
  local cc="${CC_FOR_MSVCRT:-i686-w64-mingw32-gcc}" d objdump
  MCRTDLL=-mcrtdll=msvcrt-os
  command -v "$cc" >/dev/null 2>&1 || return 0
  d="$(mktemp -d)"
  printf 'int main(void){return 0;}\n' >"$d/t.c"
  if "$cc" -mcrtdll=msvcrt-os -o "$d/t.exe" "$d/t.c" 2>/dev/null; then
    rm -rf "$d"; return 0
  fi
  MCRTDLL=
  if ! "$cc" -D__MSVCRT_VERSION__=0x700 -o "$d/t.exe" "$d/t.c" 2>"$d/err"; then
    echo "msvcrt.sh: $cc cannot link a test program:" >&2; cat "$d/err" >&2
    rm -rf "$d"; return 1
  fi
  objdump="$(dirname "$(command -v "$cc")")/i686-w64-mingw32-objdump"
  [ -x "$objdump" ] || objdump="$(command -v i686-w64-mingw32-objdump || command -v objdump || true)"
  # Fail closed: imports that cannot be read are not proof of msvcrt.
  if [ -z "$objdump" ] || ! LC_ALL=C "$objdump" -p "$d/t.exe" >"$d/imports" 2>&1 \
     || ! grep -q 'DLL Name:' "$d/imports"; then
    echo "msvcrt.sh: $cc has no -mcrtdll, and no objdump could read its test program's imports, so its C runtime is unknown" >&2
    rm -rf "$d"; return 1
  fi
  if grep -qiE 'DLL Name: (api-ms-win-crt|ucrtbase)' "$d/imports"; then
    echo "msvcrt.sh: $cc has no -mcrtdll and links the UCRT, which Windows 98 lacks; use GCC 14 or newer, or a mingw-w64 built for msvcrt" >&2
    rm -rf "$d"; return 1
  fi
  rm -rf "$d"
}
msvcrt_probe || [ "${MSVCRT_SOFT:-}" = 1 ] || exit 1
