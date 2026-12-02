use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-changed=assets/ui/afterplay.ico");
    println!("cargo:rerun-if-changed=assets/app.manifest");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let version = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.1.0".to_string());
    let (major, minor, patch) = parse_version(&version);
    let version_quad = format!("{major}.{minor}.{patch}.0");

    let icon_src = manifest_dir.join("assets").join("ui").join("afterplay.ico");
    let manifest_src = manifest_dir.join("assets").join("app.manifest");
    assert!(
        icon_src.is_file(),
        "Missing application icon at {}",
        icon_src.display()
    );
    assert!(
        manifest_src.is_file(),
        "Missing application manifest at {}",
        manifest_src.display()
    );

    // Copy icon and manifest into OUT_DIR under simple ASCII filenames so both
    // GNU windres and MSVC rc.exe resolve them reliably even when the repo path
    // contains spaces or non-ASCII characters.
    let staged_icon = out_dir.join("afterplay.ico");
    let staged_manifest = out_dir.join("app.manifest");
    fs::copy(&icon_src, &staged_icon).expect("copy afterplay.ico to OUT_DIR");
    fs::copy(&manifest_src, &staged_manifest).expect("copy app.manifest to OUT_DIR");

    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let manifest_rc_line = if target_env == "msvc" {
        ""
    } else {
        "1 24 \"app.manifest\"\n"
    };

    let rc_content = format!(
        r#"#pragma code_page(65001)

1 ICON "afterplay.ico"
{manifest_rc_line}
1 VERSIONINFO
FILEVERSION {major},{minor},{patch},0
PRODUCTVERSION {major},{minor},{patch},0
FILEFLAGSMASK 0x3fL
FILEFLAGS 0x0L
FILEOS 0x40004L
FILETYPE 0x1L
FILESUBTYPE 0x0L
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904B0"
        BEGIN
            VALUE "CompanyName", "AFTERPLAY"
            VALUE "FileDescription", "AFTERPLAY"
            VALUE "FileVersion", "{version_quad}"
            VALUE "InternalName", "AFTERPLAY"
            VALUE "OriginalFilename", "AFTERPLAY-Rust.exe"
            VALUE "ProductName", "AFTERPLAY"
            VALUE "ProductVersion", "{version_quad}"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x0409, 1200
    END
END
"#
    );

    let rc_path = out_dir.join("afterplay.rc");
    fs::write(&rc_path, rc_content).expect("write afterplay.rc");

    if target_env == "msvc" {
        let res_path = out_dir.join("afterplay.res");
        let rc_exe = find_msvc_rc().expect(
            "rc.exe not found; install Windows SDK or run inside Visual Studio developer tools",
        );
        let status = Command::new(&rc_exe)
            .current_dir(&out_dir)
            .args(["/nologo", "/fo", "afterplay.res", "afterplay.rc"])
            .status()
            .unwrap_or_else(|e| panic!("failed to invoke {}: {e}", rc_exe.display()));
        assert!(status.success(), "rc.exe failed with status {status}");
        println!(
            "cargo:rustc-link-arg-bin=AFTERPLAY-Rust={}",
            res_path.display()
        );
        println!("cargo:rustc-link-arg-bin=AFTERPLAY-Rust=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-bin=AFTERPLAY-Rust=/MANIFESTINPUT:{}",
            staged_manifest.display()
        );
    } else {
        let obj_path = out_dir.join("afterplay_res.o");
        let windres = find_windres().expect("windres not found on PATH for windows-gnu target");
        let status = Command::new(&windres)
            .current_dir(&out_dir)
            .args([
                "-F",
                "pe-x86-64",
                "-O",
                "coff",
                "-i",
                "afterplay.rc",
                "-o",
                "afterplay_res.o",
            ])
            .status()
            .unwrap_or_else(|e| panic!("failed to invoke {windres}: {e}"));
        assert!(status.success(), "{windres} failed with status {status}");
        // Override GCC's *endfile spec so MinGW does not link its `default-manifest.o`
        // alongside our custom `app.manifest` (which carries the `<msix>` identity block).
        let spec_path = out_dir.join("no_default_manifest.spec");
        let spec_content = "*endfile:\n%{mdaz-ftz:crtfastmath.o%s;Ofast|ffast-math|funsafe-math-optimizations:%{!shared:%{!mno-daz-ftz:crtfastmath.o%s}}} %{fvtable-verify=none:%s; fvtable-verify=preinit:vtv_end.o%s; fvtable-verify=std:vtv_end.o%s} crtend.o%s\n";
        fs::write(&spec_path, spec_content).expect("write no_default_manifest.spec");
        println!(
            "cargo:rustc-link-arg-bin=AFTERPLAY-Rust=-specs={}",
            spec_path.display()
        );
        println!(
            "cargo:rustc-link-arg-bin=AFTERPLAY-Rust={}",
            obj_path.display()
        );
    }
}

fn parse_version(ver: &str) -> (u16, u16, u16) {
    let mut parts = ver.split('.');
    let major = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let minor = parts.next().and_then(|s| s.parse().ok()).unwrap_or(1);
    let patch = parts
        .next()
        .and_then(|s| s.split('-').next())
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    (major, minor, patch)
}

fn find_windres() -> Option<String> {
    for candidate in ["windres", "x86_64-w64-mingw32-windres", "llvm-windres"] {
        if Command::new(candidate)
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
        {
            return Some(candidate.to_string());
        }
    }
    None
}

fn find_msvc_rc() -> Option<PathBuf> {
    if Command::new("rc.exe").arg("/?").output().is_ok() {
        return Some(PathBuf::from("rc.exe"));
    }

    let arch = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "arm64",
        Ok("x86") => "x86",
        _ => "x64",
    };

    for base in [
        env::var("ProgramFiles(x86)").ok(),
        env::var("ProgramFiles").ok(),
    ]
    .into_iter()
    .flatten()
    {
        let kits_bin = Path::new(&base).join("Windows Kits").join("10").join("bin");
        let Ok(entries) = fs::read_dir(&kits_bin) else {
            continue;
        };
        let mut versions: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        versions.sort();
        versions.reverse();
        for dir in versions {
            let candidate = dir.join(arch).join("rc.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        let direct = kits_bin.join(arch).join("rc.exe");
        if direct.is_file() {
            return Some(direct);
        }
    }
    None
}
