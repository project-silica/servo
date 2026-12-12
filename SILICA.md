# Servo on Silica OS

This repository (`project-silica/servo`) is a clean, capability-native fork of upstream
[Servo](https://github.com/servo/servo) (`v0.9.0`) targeting `x86_64-unknown-silica`.

## Architecture

- **Real Upstream Engine (`servoshell`)**: HTML5 parser (`html5ever`), Stylo CSS, WebRender
  software rasterization (`swgl`), SpiderMonkey 153 with W^X portable baseline interpreter
  (`--disable-jit --enable-portable-baseline-interp`), `rustls`/`aws-lc-rs` + WebPKI HTTPS,
  and real `egui 0.38` browser chrome (multi-tab bar with favicons, Back/Forward/Reload,
  omnibox, zoom, status bar, JS dialogs, and persistent Bookmarks/Favorites bar).
- **Native Silica Compositor (`ports/servoshell/silica/`)**: The window is the SDK's
  `silica_sdk::NativeSurface` (`../system/sdk`, feature `native`, over `../system/native`),
  the same `silica.ui.Surface` client every native app uses:
  - Double-buffered client-lent BGRA8888 frames drawn alternately (no tearing), with
    SWGL rendering top-down (`surface_origin_is_top_left = true`) straight into the
    acquired back buffer (zero private copy, zero row flip).
  - `RefreshDriver` paced to the compositor's `frame_done` notification (`SIG_FRAME_DONE`),
    partial damage commits, and zero egui/SWGL presents on pointer moves over static web content.
  - Real `swgl` C symbol loader for `glow::Context` (no stub loader).
  - Window controls (`Minimize`, `Split`, `Expand`/`Restore`, `Close`) via `Surface::activate`,
    optical glass backdrop over the tab strip (`set_glass_regions`) with tile-aware corners,
    `AccessKit` → `silica.ui.A11y` bridge (controls matched strictly by AccessKit `NodeId`),
    HiDPI scaling from `Configure.scale_pct`, key repeat, composed UTF-8 `Text`, high-res
    `1/120` wheel deltas, Back/Forward mouse buttons, web `ClipboardDelegate`, refused
    `window.resizeTo`, and transparent recovery when `sessiond` restarts the compositor.
  - The event loop sleeps on the program's one notification (`slots::EVENTS`: compositor
    events, `SIG_FRAME_DONE`, compositor restart, and Servo's `EventLoopWaker`) with zero
    idle wakeups.
- **Stage 3.2 Process Isolation**:
  - `bin/media-decoder` (from `project-silica/media`): spawned out of Servo's Untyped
    budget with **zero** filesystem, network, UI, or audio capabilities; decodes AV1
    (`rav1d`), VP8/VP9 (`libvpx`), H.264 (`openh264`), Opus/AAC/Vorbis/MP3/FLAC/PCM
    (`symphonia`), and AVIF over caller-lent shared-memory rings (`silica.media.Session`).
  - `bin/servo-net` (`ports/servo-net`): spawned out of Servo's Untyped budget; receives
    OS `net:dns` and `net:tcp` moved out of `servoshell`, enforcing outbound-only client
    connections with zero UI/FS/Audio authority.
- **Capability-Scoped Storage**:
  - `/bundle/` (`bundle:ro`): read-only immutable `pkgstore` assets (`bin/media-decoder`,
    `bin/servo-net`, `fonts/*.ttf`).
  - `/profile/` (`dir:profile:rw`): atomic write-temp-rename persistence for
    `bookmarks.json`, `history.json`, and browser storage.
  - `/downloads/` (`dir:downloads:rw`): downloaded files.

## Building from Docs

Prerequisites: Silica workspace with `mlibc` sysroot (`target/sysroot-x86_64-silica`) and
`+silica-x86_64` Rust toolchain installed (`./bootstrap.sh`), plus `project-silica/media`
checked out as a sibling `../media`.

```sh
# 1. Build isolated media codec sandbox (`../media`)
(cd ../media && RUSTC_WRAPPER="" cargo +silica-x86_64 build --release \
  --target x86_64-unknown-silica -p media-decoder)

# 2. Build isolated network proxy (`bin/servo-net`)
RUSTC_WRAPPER="" cargo +silica-x86_64 build --release \
  --target x86_64-unknown-silica -p servo-net-sandbox

# 3. Build real upstream Servo (`servoshell`)
RUSTC_WRAPPER="" cargo +silica-x86_64 build --release \
  --target x86_64-unknown-silica -p servoshell \
  --no-default-features --features "baked-in-resources,bundled_freetype,harfrust"

# 4. Package & dual-sign `silica-browser.pkg` (Ed25519 + ML-DSA-87)
./packaging/pack.sh
```

The resulting `target/bundles/silica-browser.pkg` bundle is verified by `silica-sdk verify`
and installs into `pkgstore` via the standard `silica.pkg.Store` interface, after which
`sessiond` discovers **Servo** dynamically in the Dock and Command Prism.

## Trying it

```sh
# From the workshop root, after step 4:
./tools/boot.sh --desktop --gui            # 1920x1080; --resolution 2560x1440 for another mode
```

The desktop machine is kept in `target/desktop-vm` across boots. Every boot installs
each signed bundle under `target/bundles` that its package store lacks, through the
machine's remote management service (`silica-remote install`, as its owner), and
sends only the files the store does not hold. Choose a passphrase at the first
boot, then open **Servo** from the Dock or Command Prism (Alt+Space, `servo`).
Delete `target/desktop-vm` to start over with a new machine.

To install onto another Silica machine you own (its `remote.owners` line naming
`packages`): `silica-remote -i <owner key> -m <machine key> <host> install target/bundles/silica-browser.pkg`.
