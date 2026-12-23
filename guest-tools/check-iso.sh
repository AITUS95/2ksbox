#!/usr/bin/env bash
# What a guest-tools ISO has for each system, by the files that system's
# SETUP installs. A driver that did not build leaves its folder off the
# disc with only a note in a long log (build-wrappers.sh), and the guest
# then has no display driver; this says so before anyone burns an hour.
#
#   guest-tools/check-iso.sh <iso> [system...]
#
# Prints a table (Markdown). Exits 1 when a system named is incomplete:
#   dos 9x xp 7 11 11arm
#
# Needs xorriso.
set -euo pipefail
ISO="${1:?usage: guest-tools/check-iso.sh <iso> [dos|9x|xp|7|11|11arm]...}"; shift
[ -f "$ISO" ] || { echo "check-iso.sh: no $ISO" >&2; exit 1; }
command -v xorriso >/dev/null || { echo "check-iso.sh: needs xorriso" >&2; exit 1; }
for want in "$@"; do
  case "$want" in dos|9x|xp|7|11|11arm) ;; *) echo "check-iso.sh: no system '$want'" >&2; exit 2 ;; esac
done

LIST="$(xorriso -indev "$ISO" -find / -type f 2>/dev/null | tr -d "'")"
[ -n "$LIST" ] || { echo "check-iso.sh: no files read from $ISO" >&2; exit 1; }

rc=0
system() { # id, name, file...
  local id=$1 name=$2 f missing=(); shift 2
  for f in "$@"; do grep -qxF "/$f" <<<"$LIST" || missing+=("$f"); done
  if [ ${#missing[@]} = 0 ]; then
    echo "| $name | yes |"
  else
    echo "| $name | **no**: missing ${missing[*]} |"
    case " $WANTED " in *" $id "*) rc=1 ;; esac
  fi
}
WANTED="$*"
echo "| System | On the disc |"
echo "|---|---|"
system dos   "DOS"                 DOSMODE/UIDE.SYS CDSHELF/CDSHELF.COM
system 9x    "Windows 98 / Me"     SETUP.EXE DRIVER9X/D3DPT9X.DRV DRIVER9X/D3DPT9V.VXD DRIVER9X/D3DPT9HL.DLL DRIVER9X/D3DPT9X.INF MAPPER/FXMEMMAP.VXD OPENGL/OPENGL32.DLL
system xp    "Windows 2000 / XP"   SETUP.EXE DRIVER/D3DPTVID.SYS DRIVER/D3DPTDISP.DLL DRIVER/D3DPTVID.INF DRIVER/DRVINST.EXE MAPPER/FXPTL.SYS MAPPER/INSTDRV.EXE OPENGL/OPENGL32.DLL
system 7     "Windows 7 (32-bit)"  SETUP.EXE DRIVER/DRVINST.EXE WDDM/D3DPTKMD.SYS WDDM/D3DPTUMD.DLL WDDM/D3DPT11.DLL WDDM/D3DPTKMD.INF
system 11    "Windows 11 (64-bit), experimental display driver" WDDM64/D3DPTKMD.SYS WDDM64/D3DPTUMD.DLL WDDM64/D3DPTUMD32.DLL WDDM64/D3DPT11.DLL WDDM64/D3DPT11_32.DLL WDDM64/D3DPTKMD.INF WDDM64/WDDM-INSTALL.PS1
system 11arm "Windows 11 on Arm, experimental display driver"   WDDMARM/D3DPTKMD.SYS WDDMARM/D3DPTUMD.DLL WDDMARM/D3DPTUMD32.DLL WDDMARM/D3DPT11.DLL WDDMARM/D3DPT11_32.DLL WDDMARM/D3DPTKMD.INF WDDMARM/WDDM-INSTALL.PS1
exit $rc
