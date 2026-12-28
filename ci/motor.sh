#!/bin/bash
# Monta a pasta motor-pronto/ (Python + VapourSynth + plugins + scripts) que vai dentro do app.
# Uso: ci/motor.sh linux-x86_64|linux-arm64|windows-*|macos-x86_64|macos-arm64 destino
set -euo pipefail
cd "$(dirname "$0")/.."
name=$1 out=$2/motor-pronto
case $name in
linux-x86_64) py=linux-x86_64-gnu plat=x86_64-manylinux_2_34 ;;
linux-arm64) py=linux-aarch64-gnu plat=aarch64-manylinux_2_34 ;;
# Windows ARM roda o motor x86 na emulação: não existem plugins ARM
windows-*) py=windows-x86_64-none plat=x86_64-pc-windows-msvc ;;
macos-x86_64) py=macos-x86_64-none plat=x86_64-apple-darwin ;;
macos-arm64) py=macos-aarch64-none plat=aarch64-apple-darwin ;;
esac
export MACOSX_DEPLOYMENT_TARGET=15.0 # os plugins de Mac são feitos pro macOS 15
rm -rf "$out" && mkdir -p "$out"
uv python install -q --no-bin --install-dir "$2/py" "cpython-3.13.9-$py"
mv "$2/py/cpython-3.13.9-$py" "$out/python"
rm -rf "$2/py"
# pelo nome e não por "existe Lib?": Windows e Mac não diferenciam lib de Lib
lib=$out/python/lib/python3.13 tk=$out/python/lib
case $name in windows-*) lib=$out/python/Lib tk=$out/python/tcl ;; esac
uv pip install -q --no-deps --require-hashes --only-binary :all: --python-version 3.13 --python-platform "$plat" --target "$lib/site-packages" -r ci/motor.txt
# o que o motor não usa
rm -rf "$lib"/{test,idlelib,tkinter,turtledemo,ensurepip,lib2to3,pydoc_data} "$lib"/config-3.13-* "$lib"/site-packages/{pip,pip-*,bin} \
  "$out"/python/{include,share,tcl,libs,Scripts} "$tk"/{tcl*,tk*,itcl*,thread*,pkgconfig,libtcl*,libtk*} "$out"/python/DLLs/{tcl*,tk*,_tkinter*}
find "$out" -name __pycache__ -type d -prune -exec rm -rf {} +
cp motor/*.py "$out/" && cp motor/LICENSE "$out/LICENSE-QTGMC.txt"
# o pacote de Mac traz .so, e lá o VapourSynth só carrega .dylib: Very Slow e Placebo ficavam sem o redutor de ruído
so=$lib/site-packages/vapoursynth/plugins/libdfttest2_cpu.so
case $name in macos-*) if [ -f "$so" ]; then mv "$so" "${so%.so}.dylib"; fi ;; esac
# extrair link simbólico no Windows pede administrador
case $name in windows-*) find "$out" -type l -delete ;; esac
du -sh "$out"
