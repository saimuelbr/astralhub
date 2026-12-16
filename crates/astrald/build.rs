// embed the windows executable icon; skipped on other targets.
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let manifest = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let icon = manifest.join("../../packaging/astral.ico");
    println!("cargo:rerun-if-changed={}", icon.display());
    if !icon.is_file() {
        println!("cargo:warning=packaging/astral.ico missing; building without an app icon");
        return;
    }
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let rc = out.join("astral.rc");
    let res = out.join("astral.res");

    // resource id 1 is the app icon.
    let body = format!("1 ICON \"{}\"\n", icon.display());
    if std::fs::write(&rc, body).is_err() {
        return;
    }

    // env override, then llvm-rc or windres.
    let compiler = std::env::var_os("RC")
        .map(std::path::PathBuf::from)
        .or_else(find_compiler);
    let Some(compiler) = compiler else {
        println!("cargo:warning=no resource compiler (llvm-rc/windres) found; building without an app icon");
        return;
    };
    let name = compiler.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let status = if name.contains("windres") {
        std::process::Command::new(&compiler)
            .args([
                "--input",
                &rc.display().to_string(),
                "--output",
                &res.display().to_string(),
                "--output-format=coff",
            ])
            .status()
    } else {
        std::process::Command::new(&compiler)
            .args(["/fo", &res.display().to_string(), &rc.display().to_string()])
            .status()
    };
    match status {
        Ok(s) if s.success() => {
            println!("cargo:rustc-link-arg-bins={}", res.display());
        }
        _ => {
            println!("cargo:warning=resource compiler failed; building without an app icon");
        }
    }
}

fn find_compiler() -> Option<std::path::PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        for name in ["llvm-rc", "windres", "rc"] {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
            // windows hosts append .exe
            let candidate_exe = dir.join(format!("{}.exe", name));
            if candidate_exe.is_file() {
                return Some(candidate_exe);
            }
        }
    }
    None
}
