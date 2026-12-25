#!/usr/bin/env bash
# Builds the reference programs that RuPDF is compared with. Run it in Linux or WSL.
#
# It downloads MuPDF and compiles it into ~/rupdf-oracle, or the folder in RUPDF_ORACLE.
# Nothing it builds becomes part of RuPDF.
set -euo pipefail

version=1.28.7
commit=7f219ad862f17bb33eb1f4f716a8c03c1b588d9e
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
oracle=${RUPDF_ORACLE:-$HOME/rupdf-oracle}
mupdf=$oracle/mupdf
flags=(-j8 HAVE_X11=no HAVE_GLUT=no)

for program in git make gcc g++ pkg-config python3 gcovr pdftoppm /usr/bin/time; do
    if ! command -v "$program" >/dev/null; then
        echo "$program is missing. The owner installs the packages with:" >&2
        echo "  sudo apt install git build-essential pkg-config python3 libarchive-dev gcovr poppler-utils time" >&2
        exit 1
    fi
done
pkg-config --exists libarchive || {
    echo "libarchive is missing: sudo apt install libarchive-dev" >&2
    exit 1
}
if ! python3 -c "import pypdfium2" 2>/dev/null; then
    echo "note: PDFium will not be used until the Python package pypdfium2 is installed" >&2
fi

mkdir -p "$oracle"
if [ ! -d "$mupdf" ]; then
    # Clone beside the final place, so a broken download never looks complete.
    rm -rf "$mupdf.part"
    git clone --depth 1 --branch "$version" --recurse-submodules --shallow-submodules \
        https://github.com/ArtifexSoftware/mupdf.git "$mupdf.part"
    mv "$mupdf.part" "$mupdf"
fi
cd "$mupdf"
test "$(git rev-parse HEAD)" = "$commit" || {
    echo "$mupdf is not at commit $commit" >&2
    exit 1
}

make "${flags[@]}" build=release tools extra-apps
make "${flags[@]}" build=coverage tools
make "${flags[@]}" build=release tesseract=yes barcode=yes archive=yes tools

# The probe asks the library directly, once for results and once for coverage.
gcc -O2 -Wall -Iinclude "$here/probe.c" -o "$oracle/probe" \
    build/release/libmupdf.a build/release/libmupdf-third.a -lm -lpthread
gcc -O0 -Wall --coverage -Iinclude "$here/probe.c" -o "$oracle/probe-coverage" \
    build/coverage/libmupdf.a build/coverage/libmupdf-third.a -lm -lpthread

for build in release coverage release-tesseract-barcode-archive; do
    # mutool may report failure after printing its version, so only the text counts.
    printed=$("build/$build/mutool" -v 2>&1 || true)
    if [[ $printed != *"$version"* ]]; then
        echo "build/$build/mutool does not report version $version: $printed" >&2
        exit 1
    fi
done

# The same page drawn twice must give the same bytes, or no comparison means anything.
page_digest() {
    build/release/mutool draw -s5 -r 150 -F pam -o /dev/null docs/examples/SnarkFront.svg 2>&1 |
        grep -oE '[0-9a-f]{32}' || true
}
first=$(page_digest)
second=$(page_digest)
if [ -z "$first" ] || [ "$first" != "$second" ]; then
    echo "MuPDF is not repeatable: '$first', then '$second'" >&2
    exit 1
fi

pdftoppm -v
echo "The reference programs are ready in $oracle"
