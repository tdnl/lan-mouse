# syntax=docker/dockerfile:1

# Builds lan-mouse without installing any dependencies on the host:
#
#   docker build --target linux --output dist .     -> dist/lan-mouse
#   docker build --target windows --output dist .   -> dist/lan-mouse-windows/lan-mouse.exe (+ .zip)
#   docker build --target check .                   -> formatting, lints and tests

# ---------------------------------------------------------------- Linux

FROM archlinux:latest AS linux-toolchain
RUN pacman -Syu --noconfirm --needed \
    gcc git pkgconf rust gtk4 libadwaita libx11 libxtst libxkbcommon
ARG CARGO_BUILD_JOBS=default
ENV CARGO_TARGET_DIR=/target
WORKDIR /src
COPY . .

FROM linux-toolchain AS linux-build
RUN --mount=type=cache,target=/root/.cargo/registry \
    --mount=type=cache,id=lan-mouse-linux,target=/target \
    cargo build --release --locked && install -D /target/release/lan-mouse /out/lan-mouse

FROM scratch AS linux
COPY --from=linux-build /out/ /

FROM linux-toolchain AS check
RUN cargo fmt --check
RUN --mount=type=cache,target=/root/.cargo/registry \
    --mount=type=cache,id=lan-mouse-check,target=/target \
    cargo clippy --workspace --all-targets --all-features --locked -- -D warnings && \
    cargo test --workspace --all-features --locked

# -------------------------------------------------------------- Windows

# mingw64-libadwaita is only packaged in rawhide
FROM fedora:rawhide AS windows-toolchain
# gcc and glib2-devel are for build scripts, which run on the build host
RUN dnf install -y --setopt=install_weak_deps=False \
    gcc git pkgconf-pkg-config glib2-devel zip \
    rust cargo rust-std-static-x86_64-pc-windows-gnu \
    mingw64-gcc mingw64-gtk4 mingw64-libadwaita mingw64-librsvg2 mingw64-gdk-pixbuf \
    mingw64-glib2 mingw64-adwaita-icon-theme hicolor-icon-theme
ARG CARGO_BUILD_JOBS=default
ENV CARGO_TARGET_DIR=/target \
    CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc \
    PKG_CONFIG_ALLOW_CROSS=1 \
    PKG_CONFIG_x86_64_pc_windows_gnu=x86_64-w64-mingw32-pkg-config
WORKDIR /src
COPY . .

FROM windows-toolchain AS windows-build
RUN --mount=type=cache,target=/root/.cargo/registry \
    --mount=type=cache,id=lan-mouse-windows,target=/target \
    cargo build --release --locked --target x86_64-pc-windows-gnu && \
    install -D /target/x86_64-pc-windows-gnu/release/lan-mouse.exe /out/lan-mouse-windows/lan-mouse.exe

# GTK looks for its data relative to the directory of its DLLs
RUN <<'EOF'
set -eu
sysroot=/usr/x86_64-w64-mingw32/sys-root/mingw
cd /out/lan-mouse-windows

# the same application without a console window
x86_64-w64-mingw32-objcopy --subsystem windows lan-mouse.exe lan-mousew.exe

mkdir -p lib share/glib-2.0/schemas share/icons
cp "$sysroot"/bin/gspawn-win64-helper*.exe .
cp -r "$sysroot/lib/gdk-pixbuf-2.0" lib/
cp "$sysroot"/share/glib-2.0/schemas/org.gtk.gtk4.*.xml share/glib-2.0/schemas/
glib-compile-schemas share/glib-2.0/schemas
cp -r "$sysroot/share/icons/Adwaita" share/icons/
cp -r /usr/share/icons/hicolor share/icons/

# DLLs imported by the binaries, by those DLLs and so on. What is not part of
# the sysroot has to be provided by Windows and is listed for the build log.
missing() {
    find . \( -name '*.exe' -o -name '*.dll' \) -exec x86_64-w64-mingw32-objdump -p {} + |
        sed -n 's/^\s*DLL Name: //p' | sort -fu |
        while read -r dll; do [ -e "$dll" ] || echo "$dll"; done
}
copied=1
while [ "$copied" -gt 0 ]; do
    copied=0
    for dll in $(missing); do
        if [ -e "$sysroot/bin/$dll" ]; then
            cp "$sysroot/bin/$dll" .
            copied=$((copied + 1))
        fi
    done
done
echo "expected from Windows:" $(missing)

cd ..
zip -qr lan-mouse-windows.zip lan-mouse-windows
EOF

FROM scratch AS windows
COPY --from=windows-build /out/ /
