#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Build a disposable CD test floppy from the existing pinned FreeDOS fixture.
# UDVD2 and SHSUCDX are freeware with source; HIMEMX derives from GPL-1.0-or-later OR Artistic-1.0 code; its changes are public domain.
# Their complete original packages include documentation and source archives.
# See vendor/freedos/floppy-1.4/LICENSES.TXT and backlog/docs/design/machine-config.md, ATAPI CD-ROM.
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
OUTPUT="${1:?usage: fetch-cdrom.sh OUTPUT.img}"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
check() {
    local actual
    actual="$(shasum -a 256 "$1" | awk '{print $1}')"
    if [ "$actual" != "$2" ]; then
        echo "SHA-256 mismatch: $1 (expected $2, actual $actual)" >&2
        exit 1
    fi
}
# The packages come from the published FreeDOS 1.4 floppy source archive,
# which vendor/freedos/fetch-jemm.sh fetches and verifies (the fixtures CI
# lane runs it before the goldens). Run that script first if it is missing.
ARCHIVE="$HERE/floppy-1.4/freedos-1.4-floppy-src.tar"
if [ ! -f "$ARCHIVE" ]; then
    echo "missing $ARCHIVE: run vendor/freedos/fetch-jemm.sh first" >&2
    exit 1
fi
package() {
    local category="$1" name="$2" hash="$3" member="$4" output="$5"
    tar -xOf "$ARCHIVE" "freedos-1.4-floppy-src/packages/$category/$name.zip" > "$WORK/$name.zip"
    check "$WORK/$name.zip" "$hash"
    unzip -p "$WORK/$name.zip" "$member" > "$WORK/$output"
}
package drivers udvd2 c90d6611bb32e3dd3b7362db2b0a680665c6efcb9d0490dd2bbb8cb187fbe3a7 BIN/UDVD2.SYS UDVD2.SYS
package base shsucdx 411eacf4f4b64cace0031462004f6018352de5de3509698734a2cb0f967de05d BIN/shsucdx.com SHSUCDX.COM
package base himemx 5be13efe2c86e784c546c2a79d7f1811d512d90d99a779c9ea204b4f4829615b BIN/HimemX.exe HIMEMX.EXE
check "$HERE/freedos.img" b7b088333f7f30584d768941fecea8288b63f2d61e13ec6c9472439eda66e51f
cp "$HERE/freedos.img" "$OUTPUT"
export LC_ALL=C.UTF-8 MTOOLS_SKIP_CHECK=1 SOURCE_DATE_EPOCH=315532800 TZ=UTC
printf '%s\r\n' 'DEVICE=A:\HIMEMX.EXE' 'DEVICE=A:\UDVD2.SYS /D:UNEMUCD /UX' 'LASTDRIVE=Z' > "$WORK/FDCONFIG.SYS"
printf '%s\r\n' '@ECHO OFF' 'SHSUCDX /D:UNEMUCD /L:D' 'DIR D:\' 'TYPE D:\README.TXT' 'ECHO CDTEST DONE' > "$WORK/AUTOEXEC.BAT"
for name in UDVD2.SYS SHSUCDX.COM HIMEMX.EXE FDCONFIG.SYS AUTOEXEC.BAT; do
    mcopy -o -i "$OUTPUT" "$WORK/$name" "::$name"
done
