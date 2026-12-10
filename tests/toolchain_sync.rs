//! The Rust version policy must agree everywhere it is declared (COR-29).
//!
//! `rust-toolchain.toml` is the single source of truth; Cargo's `rust-version`,
//! the README/CONTRIBUTING prerequisites and the CI toolchain all have to match
//! it, otherwise "works locally" and "works in CI" are two different Rust
//! versions and nobody notices until something breaks.

const TOOLCHAIN_FILE: &str = include_str!("../rust-toolchain.toml");
const README: &str = include_str!("../README.md");
const CONTRIBUTING: &str = include_str!("../CONTRIBUTING.md");
const CI: &str = include_str!("../.github/workflows/ci.yml");

/// The channel pinned in rust-toolchain.toml, e.g. "1.96".
fn channel() -> String {
    TOOLCHAIN_FILE
        .lines()
        .find_map(|line| line.strip_prefix("channel = "))
        .map(|value| value.trim().trim_matches('"').to_string())
        .expect("rust-toolchain.toml must declare a channel")
}

#[test]
fn cargo_rust_version_matches_toolchain() {
    assert_eq!(
        env!("CARGO_PKG_RUST_VERSION"),
        channel(),
        "Cargo.toml rust-version must match rust-toolchain.toml"
    );
}

#[test]
fn readme_and_contributing_match_toolchain() {
    let channel = channel();
    assert!(
        README.contains(&format!("rust-{channel}+")),
        "README badge must advertise rust-{channel}+"
    );
    assert!(
        README.contains(&format!("Rust {channel}+")),
        "README prerequisites must say Rust {channel}+"
    );
    assert!(CONTRIBUTING.contains(&format!("{channel}+")), "CONTRIBUTING must say Rust {channel}+");
}

#[test]
fn ci_pins_the_same_toolchain() {
    let channel = channel();
    assert!(
        CI.contains(&format!("toolchain: \"{channel}\"")),
        "ci.yml must install toolchain \"{channel}\" (the same one rust-toolchain.toml pins)"
    );
}
