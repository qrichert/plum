# plum

"plum" is the English word for the French fruit "prune", which is
spelled like "to prune" in English, which happens to be what this app
does.

## Platform support

In the library, **Delete** (`D`) marks a file as rejected and leaves it
on disk. Open **Rejected** to inspect your selection or return files to
review.

- **macOS** — Confirm **Move to Trash** to use the system Trash.
- **Linux** — **Move to Trash** requires `gio trash` and a drive that
  supports it. If the move fails, Plum shows the reason in **Rejected**.
- **Windows** — **Move to Trash** is disabled until we verify that Plum
  prevents permanent deletion when the Recycle Bin is disabled, a file
  is too large for it, or the file is on a removable drive.

## Installation on macOS

Install [Rust](https://rustup.rs/) and the Xcode Command Line Tools
(`xcode-select --install`). Plum also needs `libmpv` to display images
and play videos. Choose one of the following options.

### Local install with IINA

[IINA][iina] bundles `libmpv` and its dependencies. The commands below
verify IINA 1.5.2 and copy its libraries into your home directory. You
can use this option without installing IINA or full Xcode.

```sh
(
  set -e
  work=$(mktemp -d)
  trap '
    if [ -d "$work/disk" ]; then hdiutil detach "$work/disk"; fi
    rm -f "$work/IINA.dmg"
    rmdir "$work"
  ' EXIT
  runtime="$HOME/.local/share/plum/Frameworks"
  sha256=59f72c0ce3d70f929ced4e4343124705db55fb2aa1acf46d7c8dd1e5b7134b17
  curl --fail --location --output "$work/IINA.dmg" https://dl.iina.io/IINA.v1.5.2.dmg
  echo "$sha256  $work/IINA.dmg" | shasum --algorithm 256 --check
  hdiutil attach -readonly -nobrowse -mountpoint "$work/disk" "$work/IINA.dmg"
  codesign --verify --deep --strict "$work/disk/IINA.app"
  mkdir -p "$runtime"
  cp "$work/disk/IINA.app/Contents/Frameworks/"*.dylib "$runtime/"
  ln -sf libmpv.2.dylib "$runtime/libmpv.dylib"
)
```

Debug builds, release builds and tests find these libraries
automatically, even after `cargo clean`. Plum records the absolute path
to `~/.local/share/plum/Frameworks` in the executable, so keep the
libraries there even if you move the executable or run `just install`.

### System install with MacPorts

The [mpv port][mpv] includes `libmpv` and OpenGL support. Building it
from source requires full Xcode. If MacPorts has no binary for your
macOS version, use the local install above to avoid installing Xcode.

```sh
sudo port install mpv +libmpv +opengl
export LIBRARY_PATH="/opt/local/lib${LIBRARY_PATH:+:$LIBRARY_PATH}"
```

The `export` tells the linker where to find MacPorts libraries. Run it
in each shell you build from, adjusting `/opt/local` if you use a custom
MacPorts prefix.

### Run Plum

From the repository root, pass one or more local files to review.

```sh
cargo run -- "Trip/Day one.mp4" "Trip/Sunset.jpg"
```

[iina]: https://iina.io/download/
[mpv]: https://ports.macports.org/port/mpv/
