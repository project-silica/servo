# Servo on Silica

This fork of `servo/servo` runs on Silica as an ordinary program: its windows, network, sound, video and storage come from Silica's services, and its media from `project-silica/media` in a process of its own. `silica-app.toml` says what it may use.

## Building

Clone the repository in a workspace of `project-silica/workshop` (`dev sync servo`), with the compiler for Silica in `../target/llvm-silica`, `../target/sysroot-amd64-projectsilica-silica` and the toolchain `silica-native`, and Mesa from `project-silica/gpu` in `../target/gpu-dist`. Two variables name what the build is handed:

- `SILICA_CARGO`: the cargo that builds for Silica
- `SILICA_PKGMAKE`: `pkgmake`, which signs a package (`--bundle` only)

```sh
SILICA_CARGO=<cargo for Silica> SILICA_PKGMAKE=<pkgmake> ./tools/build.sh --bundle
```

The signed package is `../target/bundles/servo.pkg`. The signing seed is `../target/keys/boot.seed`, or the file `SILICA_BOOT_SEED` names. Without `--bundle` only `servoshell` is built; `--debug` builds it unoptimized.

`dev test servo` holds our files to the rules of every repository.
