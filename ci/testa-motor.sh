#!/bin/bash
# Prova que o motor empacotado abre e que os 11 presets saem com o dobro de quadros, sem placa de vídeo.
# Uso: ci/testa-motor.sh pasta/motor caminho/do/ffmpeg
set -euo pipefail
m=$1 ff=$2 py=$1/python/bin/python3
[ -f "$m/python/python.exe" ] && py=$m/python/python.exe
export DVD2MP4_SEM_GPU=1
run() { "$py" -E -s -B -X utf8 "$m/motor.py" "$@"; }
run info | tee info.txt
grep -q '"falta": \[\]' info.txt
"$ff" -v error -y -f lavfi -i testsrc2=s=352x240:r=60000/1001:d=0.7,interlace -frames:v 20 -pix_fmt yuv420p -f rawvideo amostra.yuv
base="sw=352 sh=240 num=30000 den=1001 campo=tff corrigir=1 deblock=0 backend=cpu quadros=20"
for p in Draft "Ultra Fast" "Super Fast" "Very Fast" Faster Fast Medium Slow Slower "Very Slow" Placebo; do
  n=$(run run $base nnedi=0 "preset=$p" < amostra.yuv 2>erro.txt | wc -c)
  n=$((n / (6 + 352 * 240 * 3 / 2))) # cada quadro: "FRAME\n" + yuv420p
  [ "$n" = 40 ] && echo "ok  $p" || { echo "FALHOU $p: $n quadros"; cat erro.txt; exit 1; }
done
n=$(run run $base nnedi=1 w=960 h=720 preset=Draft < amostra.yuv 2>/dev/null | wc -c)
[ "$n" -gt $((40 * 960 * 720 * 3 / 2)) ] || { echo "FALHOU NNEDI"; exit 1; }
echo "ok  NNEDI 960x720"
rm -f amostra.yuv info.txt erro.txt
