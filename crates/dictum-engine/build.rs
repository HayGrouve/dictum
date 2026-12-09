//! macOS: links clang's compiler-rt builtins.
//!
//! ONNX Runtime's CoreML code (statically linked through `ort-sys`) uses `@available` checks,
//! which compile to calls to `__isPlatformVersionAtLeast`. That function lives in compiler-rt
//! (`libclang_rt.osx.a`), which clang links by default but rustc does not, so the final link
//! fails with an undefined `___isPlatformVersionAtLeast`. Only the objects that are actually
//! needed are pulled from the archive, so this does not clash with Rust's own builtins.

use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    let Some(dir) = clang_runtime_dir() else {
        println!(
            "cargo:warning=libclang_rt.osx.a not found; macOS links may fail on ___isPlatformVersionAtLeast"
        );
        return;
    };
    println!("cargo:rustc-link-search=native={}", dir.display());
    println!("cargo:rustc-link-lib=static=clang_rt.osx");
}

/// Asks the active clang (via `xcrun`, falling back to `clang` on PATH) where its runtime libraries
/// live: `--print-runtime-dir`, or `<resource dir>/lib/darwin` on clangs that report it differently.
fn clang_runtime_dir() -> Option<PathBuf> {
    let ask = |cmd: &[&str], flag: &str| -> Option<PathBuf> {
        let out = Command::new(cmd[0]).args(&cmd[1..]).arg(flag).output().ok()?;
        out.status.success().then(|| PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
    };
    [&["xcrun", "clang"][..], &["clang"][..]].iter().find_map(|cmd| {
        [ask(cmd, "--print-runtime-dir"), ask(cmd, "-print-resource-dir").map(|d| d.join("lib/darwin"))]
            .into_iter()
            .flatten()
            .find(|dir| dir.join("libclang_rt.osx.a").is_file())
    })
}
