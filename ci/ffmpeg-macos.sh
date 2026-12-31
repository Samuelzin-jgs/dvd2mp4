#!/usr/bin/env bash
# ffmpeg estático pro Mac com leitura de DVD. Nenhuma build pronta (martin-riedl, Homebrew)
# tem o demuxer dvdvideo (libdvdnav), então compila tudo aqui. Uso: [ARCH=arm64] ci/ffmpeg-macos.sh <pasta-saída>
# ARCH diferente da máquina = compilação cruzada (ex.: ARM gerado num Mac Intel, porque a fila de Mac ARM do GitHub vive sem máquina)
set -euxo pipefail
OUT=$(cd "$1" && pwd)
P=$PWD/ffprefix
mkdir -p "$P" src && cd src
ARCH=${ARCH:-$(uname -m)}
CROSS=$([ "$ARCH" != "$(uname -m)" ] && echo 1 || true)
HOST=$([ "$ARCH" = arm64 ] && echo aarch64-apple-darwin || echo x86_64-apple-darwin)
HOSTARG=(); [ -n "$CROSS" ] && HOSTARG=(--host="$HOST")
export MACOSX_DEPLOYMENT_TARGET=11.0 PKG_CONFIG_PATH=$P/lib/pkgconfig CC="clang -arch $ARCH" CXX="clang++ -arch $ARCH" \
  CFLAGS="-arch $ARCH -I$P/include" CXXFLAGS="-arch $ARCH" LDFLAGS="-arch $ARCH -L$P/lib"
CM=(-DCMAKE_OSX_ARCHITECTURES="$ARCH" -DCMAKE_SYSTEM_PROCESSOR="$([ "$ARCH" = arm64 ] && echo aarch64 || echo x86_64)")
J=$(sysctl -n hw.ncpu)
get() { curl -fsSL "$1" | tar x${2:-J}; }

get https://download.videolan.org/pub/videolan/libdvdread/6.1.3/libdvdread-6.1.3.tar.bz2 j
# os avisos das duas saem no stdout, que é por onde passa o vídeo: em disco de gravador de mesa caíam no meio da imagem
stderr_only() { perl -i -pe 's/stderr : stdout/stderr : stderr/' "$1"; ! grep -q "stdout" "$1"; }
stderr_only libdvdread-6.1.3/src/logger.c
(cd libdvdread-6.1.3 && ./configure ${HOSTARG[@]+"${HOSTARG[@]}"} --prefix="$P" --disable-shared --enable-static && make -j"$J" install)
get https://download.videolan.org/pub/videolan/libdvdnav/6.1.1/libdvdnav-6.1.1.tar.bz2 j
stderr_only libdvdnav-6.1.1/src/logger.c
(cd libdvdnav-6.1.1 && ./configure ${HOSTARG[@]+"${HOSTARG[@]}"} --prefix="$P" --disable-shared --enable-static && make -j"$J" install)

git clone -q --depth 1 -b stable https://code.videolan.org/videolan/x264.git
(cd x264 && ./configure ${HOSTARG[@]+"${HOSTARG[@]}"} --prefix="$P" --enable-static --enable-pic --disable-cli && make -j"$J" install)

get https://bitbucket.org/multicoreware/x265_git/downloads/x265_4.1.tar.gz z
# x265 4.1 ainda pede comportamento OLD de políticas que o CMake 4 removeu
perl -i -pe 's/^\s*cmake_policy\(SET CMP00(25|54) OLD\)//' x265_4.1/source/CMakeLists.txt
# no Mac ARM o CMake diz "arm64" e o x265 só liga o NEON com "aarch64"; sem isso o código ARM não compila
X265=(-DCMAKE_INSTALL_PREFIX="$P" -DENABLE_SHARED=OFF -DENABLE_CLI=OFF -DCMAKE_BUILD_TYPE=Release -DCMAKE_POLICY_VERSION_MINIMUM=3.5 "${CM[@]}")
# shortcut: no Mac Intel o libx265.a estático sai sem os intrínsecos SSE (setupIntrinsicDCT_* indefinidos no link);
# sem assembly o H.265 pela CPU fica mais lento, mas lá o Automático usa o VideoToolbox antes. Rever numa versão nova do x265.
[ "$ARCH" = x86_64 ] && X265+=(-DENABLE_ASSEMBLY=OFF)
(cd x265_4.1/build && cmake ../source "${X265[@]}" && make -j"$J" install) ||
  # plano B: sem assembly (mais lento, mas o x265 é só o plano B do H.265 no Mac; o VideoToolbox vem antes)
  (rm -rf x265_4.1/build/* && cd x265_4.1/build && cmake ../source "${X265[@]}" -DENABLE_ASSEMBLY=OFF && make -j"$J" install)

# o x265.pc gerado no Mac lista libs de GCC que o clang não tem; no Mac ele só precisa da libc++
grep Libs.private "$P/lib/pkgconfig/x265.pc" || true
perl -i -pe 's/^Libs.private:.*/Libs.private: -lc++/' "$P/lib/pkgconfig/x265.pc"

git clone -q --depth 1 -b v3.0.2 https://gitlab.com/AOMediaCodec/SVT-AV1.git
(cd SVT-AV1/Build && cmake .. "${CM[@]}" -DCMAKE_INSTALL_PREFIX="$P" -DBUILD_SHARED_LIBS=OFF -DBUILD_APPS=OFF -DCMAKE_BUILD_TYPE=Release -DCMAKE_POLICY_VERSION_MINIMUM=3.5 && make -j"$J" install)

get https://ffmpeg.org/releases/ffmpeg-8.0.tar.xz
cd ffmpeg-8.0
# --disable-* evitam pegar dylibs do Homebrew do runner, que não existem no Mac do usuário
FFCROSS=(); [ -n "$CROSS" ] && FFCROSS=(--enable-cross-compile --arch="$ARCH" --target-os=darwin)
./configure ${FFCROSS[@]+"${FFCROSS[@]}"} --cc="clang -arch $ARCH" --cxx="clang++ -arch $ARCH" --prefix="$P" --pkg-config-flags=--static --extra-cflags="-I$P/include" --extra-ldflags="-L$P/lib" \
  --enable-gpl --enable-static --disable-shared --disable-ffplay --disable-doc --disable-debug \
  --enable-libx264 --enable-libx265 --enable-libsvtav1 --enable-libdvdnav --enable-libdvdread --enable-videotoolbox \
  --disable-lzma --disable-sdl2 --disable-xlib --disable-libxcb --disable-iconv \
  || { tail -40 ffbuild/config.log; exit 1; }
make -j"$J"
# cruzado não dá pra rodar o ffmpeg aqui; confere o que foi compilado (o workflow roda o ffmpeg quando é nativo)
[ "$(lipo -archs ffmpeg)" = "$ARCH" ]
for c in DVDVIDEO_DEMUXER LIBX264_ENCODER LIBX265_ENCODER LIBSVTAV1_ENCODER H264_VIDEOTOOLBOX_ENCODER HEVC_VIDEOTOOLBOX_ENCODER; do
  grep -q "^#define CONFIG_$c 1" config_components.h || { echo "ffmpeg sem $c"; exit 1; }
done
cp ffmpeg "$OUT/"

# só bibliotecas do sistema podem aparecer; qualquer /opt/homebrew ou /usr/local quebraria no Mac do usuário
for b in "$OUT/ffmpeg"; do
  otool -L "$b"
  ! otool -L "$b" | tail -n +2 | grep -vE '^\s+(/usr/lib/|/System/)'
done
