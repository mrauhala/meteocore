#!/bin/sh
# Writes the fixtures of `src/band_tests.rs` next to this script. Needs GDAL
# 3.5 or newer (made with 3.x's gdal_translate and gdaladdo) and python3.
#
# Each is a 100 x 70 grid from 0°E 60°N, 0.1° a pixel, in 64 x 64 tiles with
# a nearest-neighbour overview of half the size. In row r and column c, band b
# (1, 2) holds v = (7c + 13r + 91(b - 1)) mod 200 + 1, times 301 as uint16 and
# times 1.5 as float32. `<type>-<pixel|band>-p<predictor>-<le|be>` names how
# the bands are laid out, the TIFF predictor and the byte order.
set -eu
cd "$(dirname "$0")"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

fixture() { # name type factor bands interleave predictor endianness
    for band in 1 2; do
        python3 -I - "$3" "$band" > "$work/$band.asc" <<'PY'
import sys
factor, band = float(sys.argv[1]), int(sys.argv[2])
print("ncols 100\nnrows 70\nxllcorner 0\nyllcorner 53\ncellsize 0.1\nNODATA_value -9999")
for r in range(70):
    print(*[((7 * c + 13 * r + 91 * (band - 1)) % 200 + 1) * factor for c in range(100)])
PY
    done
    if [ "$4" = 2 ]; then set -- "$@" "$work/2.asc"; fi
    out="$1_20261108T1200Z.tif"
    type=$2 interleave=$5 predictor=$6 order=$7
    shift 7
    rm -f "$out"
    gdalbuildvrt -q -overwrite -separate "$work/bands.vrt" "$work/1.asc" "$@"
    gdal_translate -q -ot "$type" -a_nodata none -a_srs EPSG:4326 \
        -co TILED=YES -co BLOCKXSIZE=64 -co BLOCKYSIZE=64 -co COMPRESS=DEFLATE \
        -co INTERLEAVE="$interleave" -co PREDICTOR="$predictor" \
        -co ENDIANNESS="$order" "$work/bands.vrt" "$out"
    gdaladdo -q -r nearest --config GDAL_TIFF_OVR_BLOCKSIZE 64 "$out" 2
}

fixture uint8-band-p1-le Byte 1 2 BAND 1 LITTLE
fixture uint8-band-p2-le Byte 1 2 BAND 2 LITTLE
fixture uint8-pixel-p2-le Byte 1 2 PIXEL 2 LITTLE
fixture uint16-one-p2-le UInt16 301 1 PIXEL 2 LITTLE
fixture uint16-band-p2-le UInt16 301 2 BAND 2 LITTLE
fixture uint16-band-p2-be UInt16 301 2 BAND 2 BIG
fixture uint16-pixel-p2-be UInt16 301 2 PIXEL 2 BIG
fixture float32-band-p1-le Float32 1.5 2 BAND 1 LITTLE
fixture float32-pixel-p2-le Float32 1.5 2 PIXEL 2 LITTLE
