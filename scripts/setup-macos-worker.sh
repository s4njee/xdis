#!/bin/sh
# Builds the comics-avif tools for an xdis worker on macOS x86_64 (docs/hosts.md, `apollo` under
# macOS), without root, into $PREFIX (default ~/xdis-tools):
#
#   avifenc, avifdec   libavif 1.4.2 with aom 3.15.3 and libyuv 644251f25, as on this box
#   magick             ImageMagick 7.1.2-36, Q16 HDRI, with lcms2 2.20, for gray-ICC pages
#   share/srgb.icc     ghostscript's sRGB profile, as this box uses (XDIS_SRGB_ICC)
#
# The sources must already be in $PREFIX/src (scripts copy them from the coordinator, since the
# machine may have no internet): nasm-2.16.03.tar.xz, libaom-3.15.3.tar.gz,
# libjpeg-turbo-3.2.1.tar.gz, libpng-1.6.59.tar.xz, lcms2-2.20.tar.gz, libavif-1.4.2.tar.gz,
# ImageMagick-7.1.2-36.tar.gz, and a libyuv checkout. Everything links statically, so nothing
# depends on MacPorts or Homebrew at run time.
#
# This box's libraries are GCC 16 builds at -march=x86-64-v4 -O3. Apple clang is not GCC: these flags
# come as close as it can (GCC contracts a*b+c into FMA across statements by default; clang needs
# -ffp-contract=fast). Whether the output is byte-identical is for `xdis doctor` and a rehearsal to say.
set -eu
PREFIX=${XDIS_TOOLS:-$HOME/xdis-tools}
SRC=$PREFIX/src
BUILD=$PREFIX/build
JOBS=${JOBS:-$(sysctl -n hw.ncpu)}
FLAGS=${XDIS_CFLAGS:--O3 -march=x86-64-v4 -ffp-contract=fast}
export CFLAGS="$FLAGS" CXXFLAGS="$FLAGS"
export PATH="$PREFIX/bin:/opt/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
export PKG_CONFIG_LIBDIR="$PREFIX/lib/pkgconfig"
export PKG_CONFIG_PATH="$PREFIX/lib/pkgconfig"
CMAKE="cmake -G Ninja -DCMAKE_BUILD_TYPE=None -DCMAKE_INSTALL_PREFIX=$PREFIX -DCMAKE_PREFIX_PATH=$PREFIX
  -DCMAKE_IGNORE_PREFIX_PATH=/opt/local;/usr/local -DCMAKE_INSTALL_LIBDIR=lib -DBUILD_SHARED_LIBS=OFF"
mkdir -p "$BUILD"

unpack() { # <tarball> <dir>
    rm -rf "$BUILD/$2"
    mkdir -p "$BUILD/$2"
    tar xf "$SRC/$1" -C "$BUILD/$2" --strip-components 1
}
step() { echo "=== $1 ($(date +%T))"; }

if [ ! -x "$PREFIX/bin/nasm" ]; then
    step nasm
    unpack nasm-2.16.03.tar.xz nasm
    (cd "$BUILD/nasm" && CFLAGS=-O2 ./configure --prefix="$PREFIX" >/dev/null && make -j"$JOBS" >/dev/null && make install >/dev/null)
fi

step aom
unpack libaom-3.15.3.tar.gz aom
$CMAKE -S "$BUILD/aom" -B "$BUILD/aom/out" -DENABLE_TESTS=0 -DENABLE_DOCS=0 -DENABLE_EXAMPLES=0 \
    -DENABLE_TOOLS=0 -DENABLE_NASM=1 >/dev/null
ninja -C "$BUILD/aom/out" -j"$JOBS" install >/dev/null

step libyuv
rm -rf "$BUILD/libyuv" && cp -R "$SRC/libyuv" "$BUILD/libyuv"
$CMAKE -S "$BUILD/libyuv" -B "$BUILD/libyuv/out" -DLIBYUV_WITH_JPEG=OFF >/dev/null
ninja -C "$BUILD/libyuv/out" -j"$JOBS" install >/dev/null
# libyuv's install has no pkg-config file and installs its shared library too; libavif finds the static one.
rm -f "$PREFIX"/lib/libyuv*.dylib

step libjpeg-turbo
unpack libjpeg-turbo-3.2.1.tar.gz jpeg
$CMAKE -S "$BUILD/jpeg" -B "$BUILD/jpeg/out" -DENABLE_SHARED=OFF -DENABLE_STATIC=ON \
    -DCMAKE_ASM_NASM_COMPILER="$PREFIX/bin/nasm" >/dev/null
ninja -C "$BUILD/jpeg/out" -j"$JOBS" install >/dev/null

step libpng
unpack libpng-1.6.59.tar.xz png
$CMAKE -S "$BUILD/png" -B "$BUILD/png/out" -DPNG_SHARED=OFF -DPNG_STATIC=ON -DPNG_TESTS=OFF -DPNG_TOOLS=OFF \
    -DPNG_FRAMEWORK=OFF >/dev/null
ninja -C "$BUILD/png/out" -j"$JOBS" install >/dev/null

step libavif
unpack libavif-1.4.2.tar.gz avif
$CMAKE -S "$BUILD/avif" -B "$BUILD/avif/out" -DAVIF_BUILD_APPS=ON -DAVIF_CODEC_AOM=SYSTEM \
    -DAVIF_LIBYUV=SYSTEM -DAVIF_JPEG=SYSTEM -DAVIF_ZLIBPNG=SYSTEM -DAVIF_LIBSHARPYUV=OFF \
    -DAVIF_LIBXML2=OFF -DAVIF_BUILD_TESTS=OFF -DAVIF_BUILD_MAN_PAGES=OFF >/dev/null
ninja -C "$BUILD/avif/out" -j"$JOBS" install >/dev/null

step lcms2
unpack lcms2-2.20.tar.gz lcms2
(cd "$BUILD/lcms2" && ./configure --prefix="$PREFIX" --disable-shared --enable-static >/dev/null &&
    make -j"$JOBS" >/dev/null && make install >/dev/null)

step ImageMagick
unpack ImageMagick-7.1.2-36.tar.gz magick
(cd "$BUILD/magick" && ./configure --prefix="$PREFIX" --disable-shared --enable-static --enable-hdri \
    --with-quantum-depth=16 --disable-openmp --disable-opencl --without-modules --without-x \
    --without-magick-plus-plus --without-perl --disable-docs --without-gcc-arch --with-lcms --with-jpeg \
    --with-png --with-zlib --without-tiff --without-webp --without-heic --without-jxl --without-openjp2 \
    --without-xml --without-fontconfig --without-freetype --without-lqr --without-raw --without-djvu \
    --without-openexr --without-wmf --without-rsvg --without-pango --without-gvc --without-bzlib \
    --without-lzma --without-zstd --without-fftw >/dev/null && make -j"$JOBS" >/dev/null && make install >/dev/null)

# xs-rs at the coordinator's pin (`git archive f8759509e268 rs` from xsyncv4, as xs-rs-src.tar), linked
# with static xxhash and zstd. Its crates come from crates.io, so cargo needs a way out (the SOCKS
# proxy in ~/.cargo/config.toml) the first time.
if [ -f "$SRC/xs-rs-src.tar" ] && [ ! -x "$HOME/.local/bin/xs-rs" ]; then
    step xs-rs
    unpack zstd-1.5.7.tar.gz zstd
    make -C "$BUILD/zstd/lib" -j"$JOBS" libzstd.a >/dev/null
    unpack xxHash-0.8.3.tar.gz xxhash
    make -C "$BUILD/xxhash" -j"$JOBS" libxxhash.a >/dev/null
    mkdir -p "$BUILD/xs-static" "$HOME/.local/bin"
    cp "$BUILD/zstd/lib/libzstd.a" "$BUILD/xxhash/libxxhash.a" "$BUILD/xs-static/"
    rm -rf "$BUILD/xs-rs-src" && tar xf "$SRC/xs-rs-src.tar" -C "$BUILD"
    (cd "$BUILD/xs-rs-src/rs" && CFLAGS= CXXFLAGS= XS_RS_STATIC_LIB_DIR="$BUILD/xs-static" XS_RS_GIT_HASH=f8759509e268 \
        "$HOME/.cargo/bin/cargo" build --release --locked -p xs-rs >/dev/null 2>&1)
    cp "$BUILD/xs-rs-src/rs/target/release/xs-rs" "$HOME/.local/bin/xs-rs"
    "$HOME/.local/bin/xs-rs" --version
fi

if [ -f "$SRC/srgb.icc" ]; then
    mkdir -p "$PREFIX/share"
    cp "$SRC/srgb.icc" "$PREFIX/share/srgb.icc"
fi

step done
"$PREFIX/bin/avifenc" --version
"$PREFIX/bin/magick" -version | head -2
otool -L "$PREFIX/bin/avifenc" "$PREFIX/bin/magick" | grep -v ":$"
