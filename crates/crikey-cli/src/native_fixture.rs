// Test-only SDK fixture shared by library and integration test targets.
pub(crate) fn native_conformance_binary() -> std::path::PathBuf {
    static BINARY: std::sync::LazyLock<std::path::PathBuf> = std::sync::LazyLock::new(|| {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap();
        let target = root.join("target/native-conformance");
        let output = std::process::Command::new("cargo")
            .args([
                "build",
                "--locked",
                "--bin",
                "crikey-conformance-plugin",
                "--jobs",
                "1",
                "--manifest-path",
            ])
            .arg(root.join("compatibility/native-conformance/Cargo.toml"))
            .arg("--target-dir")
            .arg(&target)
            .output()
            .expect("native conformance fixture build");
        assert!(
            output.status.success(),
            "native conformance fixture build failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        target.join("debug").join(format!(
            "crikey-conformance-plugin{}",
            std::env::consts::EXE_SUFFIX
        ))
    });
    BINARY.clone()
}

/// Materializes an actual SDK executable in the native installer's bin/ layout.
/// The returned forward-slash spelling is also the portable manifest entrypoint.
pub(crate) fn write_native_payload(package: &std::path::Path) -> String {
    std::fs::create_dir_all(package.join("bin")).unwrap();
    let entrypoint = format!("bin/worker{}", std::env::consts::EXE_SUFFIX);
    std::fs::copy(native_conformance_binary(), package.join(&entrypoint)).unwrap();
    entrypoint
}
