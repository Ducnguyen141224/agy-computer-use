//! Pure-Rust golden parity and C ABI DLL integration test suites for AGY Computer Use.

pub fn fixtures_dir() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures")
}
