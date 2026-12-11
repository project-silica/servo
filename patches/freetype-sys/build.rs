use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn locate_upstream_freetype_sys() -> PathBuf {
    if let Ok(dir) = env::var("FREETYPE_SYS_SRC") {
        let p = PathBuf::from(dir);
        if p.join("freetype2").is_dir() && p.join("libpng").is_dir() {
            return p;
        }
    }
    let cargo_home = env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".cargo")));
    if let Some(ch) = cargo_home {
        let reg = ch.join("registry/src");
        if let Ok(entries) = std::fs::read_dir(&reg) {
            for entry in entries.flatten() {
                let candidate = entry.path().join("freetype-sys-0.23.0");
                if candidate.join("freetype2").is_dir() && candidate.join("libpng").is_dir() {
                    return candidate;
                }
            }
        }
    }
    // Fallback: fetch upstream crates.io archive into OUT_DIR for clean offline-less builds.
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let dest = out_dir.join("freetype-sys-0.23.0");
    if dest.join("freetype2").is_dir() {
        return dest;
    }
    let tarball = out_dir.join("freetype-sys-0.23.0.crate");
    let status = Command::new("curl")
        .args([
            "-fsSL",
            "https://static.crates.io/crates/freetype-sys/0.23.0/download",
            "-o",
        ])
        .arg(&tarball)
        .status()
        .expect("failed to invoke curl to fetch freetype-sys 0.23.0");
    assert!(status.success(), "failed to download freetype-sys 0.23.0");
    let status = Command::new("tar")
        .args(["-xzf"])
        .arg(&tarball)
        .arg("-C")
        .arg(&out_dir)
        .status()
        .expect("failed to extract freetype-sys 0.23.0");
    assert!(status.success(), "failed to extract freetype-sys 0.23.0");
    dest
}

fn add_sources(build: &mut cc::Build, root: &Path, files: &[&str]) {
    build.files(files.iter().map(|src| {
        let mut p = root.join(src);
        p.set_extension("c");
        p
    }));
    build.include(root);
}

fn main() {
    if !cfg!(feature = "bundled") {
        let target = env::var("TARGET").unwrap();
        if !target.contains("android") && !target.contains("ohos") && !target.contains("silica") {
            pkg_config::Config::new()
                .atleast_version("24.3.18")
                .probe("freetype2")
                .unwrap();
        }
        return;
    }

    let upstream = locate_upstream_freetype_sys();
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let png_inc = out_dir.join("libpng-inc");
    std::fs::create_dir_all(&png_inc).unwrap();
    std::fs::copy(
        upstream.join("libpng/scripts/pnglibconf.h.prebuilt"),
        png_inc.join("pnglibconf.h"),
    )
    .unwrap();

    let mut build = cc::Build::new();
    build
        .warnings(false)
        .include(&upstream)
        .include(upstream.join("freetype2/include"))
        .include(&png_inc)
        .include(upstream.join("libpng"))
        .define("FT2_BUILD_LIBRARY", None)
        .define("FT_CONFIG_OPTION_USE_PNG", None);

    add_sources(
        &mut build,
        &upstream.join("freetype2/src"),
        &[
            "autofit/autofit",
            "base/ftbase",
            "base/ftbbox",
            "base/ftbdf",
            "base/ftbitmap",
            "base/ftcid",
            "base/ftdebug",
            "base/ftfstype",
            "base/ftgasp",
            "base/ftglyph",
            "base/ftgxval",
            "base/ftinit",
            "base/ftmm",
            "base/ftotval",
            "base/ftpatent",
            "base/ftpfr",
            "base/ftstroke",
            "base/ftsynth",
            "base/ftsystem",
            "base/fttype1",
            "base/ftwinfnt",
            "bdf/bdf",
            "bzip2/ftbzip2",
            "cache/ftcache",
            "cff/cff",
            "cid/type1cid",
            "gzip/ftgzip",
            "lzw/ftlzw",
            "pcf/pcf",
            "pfr/pfr",
            "psaux/psaux",
            "pshinter/pshinter",
            "psnames/psnames",
            "raster/raster",
            "sdf/sdf",
            "svg/svg",
            "sfnt/sfnt",
            "smooth/smooth",
            "truetype/truetype",
            "type1/type1",
            "type42/type42",
            "winfonts/winfnt",
        ],
    );
    build.compile("freetype2");

    println!("cargo:rustc-link-lib=z");

    let mut build = cc::Build::new();
    build
        .warnings(false)
        .include(&png_inc)
        .include(upstream.join("libpng"));
    if let Ok(z_inc) = env::var("DEP_Z_INCLUDE") {
        build.include(z_inc);
    }
    for f in [
        "png.c",
        "pngerror.c",
        "pngget.c",
        "pngmem.c",
        "pngpread.c",
        "pngread.c",
        "pngrio.c",
        "pngrtran.c",
        "pngrutil.c",
        "pngset.c",
        "pngtrans.c",
        "pngwio.c",
        "pngwrite.c",
        "pngwtran.c",
        "pngwutil.c",
    ] {
        build.file(upstream.join("libpng").join(f));
    }

    let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap();
    if arch == "arm" || arch == "aarch64" {
        for f in [
            "arm/arm_init.c",
            "arm/filter_neon_intrinsics.c",
            "arm/filter_neon.S",
            "arm/palette_neon_intrinsics.c",
        ] {
            build.file(upstream.join("libpng").join(f));
        }
    }

    build.compile("libpng.a");
}
