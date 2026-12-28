#!/bin/bash
# Prova que o motor empacotado abre e que os 11 presets saem com o dobro de quadros, sem placa de vídeo.
# Uso: ci/testa-motor.sh pasta/motor caminho/do/ffmpeg
set -euo pipefail
m=$1 ff=$2 py=$1/python/bin/python3
[ -f "$m/python/python.exe" ] && py=$m/python/python.exe
export DVD2MP4_SEM_GPU=1
run() { "$py" -X faulthandler -E -s -B -X utf8 "$m/motor.py" "$@"; }
run info | tee info.txt
grep -q '"falta": \[\]' info.txt
"$ff" -v error -y -f lavfi -i testsrc2=s=352x240:r=60000/1001:d=0.7,interlace -frames:v 20 -pix_fmt yuv420p -f rawvideo amostra.yuv
# no Mac: relatório de travamento do sistema
pilha() {
  [ "$(uname)" = Darwin ] || return 0
  sleep 15
  for r in $(ls -t ~/Library/Logs/DiagnosticReports/python3*.ips | head -2); do "$py" - "$r" <<'P'
import json, sys
d = json.loads(open(sys.argv[1]).read().split("\n", 1)[1])
print(d.get("exception"), d.get("vmRegionInfo"))
for t in d["threads"]:
    for f in t["frames"][:30] if t.get("triggered") else []:
        print("  ", d["usedImages"][f["imageIndex"]].get("name"), f.get("symbol"), hex(f["imageOffset"]))
P
  done
}
base="sw=352 sh=240 num=30000 den=1001 campo=tff corrigir=1 deblock=0 backend=cpu quadros=20"
for p in Draft "Ultra Fast" "Super Fast" "Very Fast" Faster Fast Medium Slow Slower "Very Slow" Placebo; do
  n=$(run run $base nnedi=0 "preset=$p" < amostra.yuv 2>erro.txt | wc -c) || true
  n=$((n / (6 + 352 * 240 * 3 / 2))) # cada quadro: "FRAME\n" + yuv420p
  [ "$n" = 40 ] && echo "ok  $p" || { echo "FALHOU $p: $n quadros"; cat erro.txt; pilha; exit 1; }
done
n=$(run run $base nnedi=1 w=960 h=720 preset=Draft < amostra.yuv 2>erro.txt | wc -c) || true
[ "$n" -gt $((40 * 960 * 720 * 3 / 2)) ] || { echo "FALHOU NNEDI"; cat erro.txt; pilha; exit 1; }
echo "ok  NNEDI 960x720"
# a queda do Mac Intel era intermitente: uma vez só não prova nada
if [ "$(uname)" = Darwin ]; then
  for i in $(seq 30); do run run $base nnedi=0 preset=Fast < amostra.yuv >/dev/null 2>erro.txt || { echo "FALHOU na repetição $i"; cat erro.txt; pilha; exit 1; }; done
  echo "ok  30 repetições"
fi
rm -f amostra.yuv info.txt erro.txt
