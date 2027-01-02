#!/usr/bin/env bash
# "dvd2mkv": ffmpeg pequeno (~4 MB) da aba MKV, com o leitor de DVD corrigido pra não descartar nada.
# Uso: [ARCH=arm64 no Mac | TARGET=windows no Linux] ci/dvd2mkv.sh <pasta-saída>
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
OUT=$(mkdir -p "$1" && cd "$1" && pwd)
W=$(mktemp -d "$OUT/build.XXXX"); trap 'rm -rf "$W"' EXIT; cd "$W"; P=$W/p
get() { curl -fsSL --retry 3 "$1" | tar "x$2"; }
get https://download.videolan.org/pub/videolan/libdvdread/6.1.3/libdvdread-6.1.3.tar.bz2 j
get https://download.videolan.org/pub/videolan/libdvdnav/6.1.1/libdvdnav-6.1.1.tar.bz2 j
get https://ffmpeg.org/releases/ffmpeg-8.0.tar.xz J
# os avisos das duas saem no stdout, que é por onde o app lê o progresso
perl -i -pe 's/stderr : stdout/stderr : stderr/' libdvdread-6.1.3/src/logger.c libdvdnav-6.1.1/src/logger.c
# o leitor de DVD descarta o que vem antes do primeiro quadro-chave (uns 2 quadros e 0,4 s de som por título), PCM sem
# carimbo de tempo e AC3 com carimbo repetido; com o patch fica tudo. Tempo negativo o Matroska acerta, movendo todas as faixas juntas
patch -d ffmpeg-8.0 -p1 < "$HERE/dvdvideodec.patch"
J=$(getconf _NPROCESSORS_ONLN) exe= STRIP=strip HOST=() FF=() cf="-O2 -std=gnu17 -I$P/include" lf="-L$P/lib"
if [ "${TARGET:-}" = windows ]; then
  X=x86_64-w64-mingw32 exe=.exe STRIP=$X-strip lf="$lf -static"
  HOST=(--host=$X) FF=(--arch=x86_64 --target-os=mingw32 --cross-prefix=$X- --pkg-config=pkg-config)
elif [ "$(uname)" = Darwin ]; then
  ARCH=${ARCH:-$(uname -m)}
  export MACOSX_DEPLOYMENT_TARGET=11.0 CC="clang -arch $ARCH"
  cf="$cf -arch $ARCH" lf="$lf -arch $ARCH" FF=(--cc="$CC" --arch="$ARCH" --target-os=darwin)
  [ "$ARCH" = "$(uname -m)" ] || { HOST=(--host=aarch64-apple-darwin); FF+=(--enable-cross-compile); }
fi
export PKG_CONFIG_PATH=$P/lib/pkgconfig PKG_CONFIG_LIBDIR=$P/lib/pkgconfig
for l in libdvdread-6.1.3 libdvdnav-6.1.1; do
  (cd $l && CFLAGS=$cf LDFLAGS=$lf ./configure ${HOST[@]+"${HOST[@]}"} --prefix="$P" --disable-shared --enable-static && make -j"$J" install) >$l.log 2>&1 || { tail -30 $l.log; exit 1; }
done
cd ffmpeg-8.0
# mov só entra porque o dvdvideo usa uma função de idioma dele; mpegvideo/dts/mp3 detectam o tipo das faixas
(./configure ${FF[@]+"${FF[@]}"} --pkg-config-flags=--static --extra-cflags="-I$P/include" --extra-ldflags="$lf" --enable-gpl --enable-libdvdnav --enable-libdvdread \
  --disable-x86asm --disable-doc --disable-debug --disable-autodetect --disable-network --disable-everything --disable-ffplay --disable-ffprobe \
  --enable-protocol=file,pipe --enable-demuxer=dvdvideo,mpegps,mpegvideo,ac3,dts,mp3,mov,matroska --enable-muxer=matroska,mov \
  --enable-decoder=mpeg1video,mpeg2video,ac3,dca,mp2,pcm_dvd --enable-encoder=pcm_s16le,pcm_s24le --enable-parser=mpegvideo,ac3,dca,mpegaudio,dvdsub \
  --enable-filter=aresample,anull,aformat && make -j"$J") >ff.log 2>&1 || { tail -30 ff.log ffbuild/config.log; exit 1; }
$STRIP ffmpeg$exe; cp ffmpeg$exe "$OUT/dvd2mkv$exe"
