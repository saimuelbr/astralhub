// bake the bun runtime into the binary: copy it to out_dir so include_bytes!
// can embed it and the executable stays self-contained.
fn main() {
    println!("cargo::rustc-check-cfg=cfg(astral_embedded_bun)");
    println!("cargo:rerun-if-env-changed=ASTRAL_EMBEDDED_BUN");
    println!("cargo:rerun-if-env-changed=ASTRAL_EMBED_BUN");

    let source = std::env::var_os("ASTRAL_EMBEDDED_BUN")
        .or_else(|| std::env::var_os("ASTRAL_EMBED_BUN"))
        .filter(|path| std::path::Path::new(path).is_file());

    let Some(source) = source else {
        return;
    };
    let Ok(out_dir) = std::env::var("OUT_DIR") else {
        return;
    };
    let destination = std::path::Path::new(&out_dir).join("embedded-bun");
    match std::fs::copy(&source, &destination) {
        Ok(_) => println!("cargo::rustc-cfg=astral_embedded_bun"),
        Err(error) => {
            println!("cargo:warning=could not embed bun runtime: {error}");
        }
    }
}
