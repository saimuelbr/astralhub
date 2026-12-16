// embed the windows executable icon for the self-extracting installer.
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

    // forward slashes keep the path safe inside the .rc string on every host.
    let icon_path = icon.display().to_string().replace('\\', "/");
    let body = format!("1 ICON \"{icon_path}\"\n");
    if std::fs::write(&rc, body).is_err() {
        println!("cargo:warning=could not write astral.rc; building without an app icon");
        return;
    }

    // try RC override, then every candidate compiler, until one actually succeeds.
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if let Some(env) = std::env::var_os("RC") {
        candidates.push(std::path::PathBuf::from(env));
    }
    candidates.extend(find_compilers());

    if candidates.is_empty() {
        println!(
            "cargo:warning=no resource compiler (llvm-rc/windres) found; building without an app icon"
        );
        return;
    }

    for compiler in candidates {
        if run_compiler(&compiler, &rc, &res) {
            println!(
                "cargo:warning=embedded app icon via {}",
                compiler.display()
            );
            println!("cargo:rustc-link-arg-bins={}", res.display());
            return;
        }
    }
    println!("cargo:warning=every resource compiler failed; building without an app icon");
}

fn run_compiler(compiler: &std::path::Path, rc: &std::path::Path, res: &std::path::Path) -> bool {
    let name = compiler
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let status = if name.contains("windres") {
        std::process::Command::new(compiler)
            .args([
                "--input",
                &rc.display().to_string(),
                "--output",
                &res.display().to_string(),
                "--output-format=coff",
            ])
            .status()
    } else {
        // llvm-rc and rc.exe share the /fo syntax.
        std::process::Command::new(compiler)
            .args(["/fo", &res.display().to_string(), &rc.display().to_string()])
            .status()
    };
    matches!(status, Ok(status) if status.success()) && res.is_file()
}

/// every candidate on PATH, in priority order: llvm-rc, windres, rc.
fn find_compilers() -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let Some(path) = std::env::var_os("PATH") else {
        return out;
    };
    for name in ["llvm-rc", "windres", "rc"] {
        for dir in std::env::split_paths(&path) {
            for candidate in [
                dir.join(name),
                dir.join(format!("{name}.exe")),
                dir.join(format!("{name}.cmd")),
            ] {
                if candidate.is_file() && !out.contains(&candidate) {
                    out.push(candidate);
                }
            }
        }
    }
    out
}
