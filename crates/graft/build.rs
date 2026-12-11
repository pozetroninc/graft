//! Build-time checks for the `graft` crate.
//!
//! Graft stores its data in fjall, which takes its database lock with
//! `std::fs::File::try_lock`. On Android, std only implements that from Rust
//! 1.98; older toolchains compile fine and then fail every database open at
//! runtime with "`try_lock()` not supported". The workspace `rust-version`
//! stays lower for every other target, so the Android minimum is enforced here.

use std::{env, process::Command};

/// The first Rust minor release (1.x) whose std supports `File::try_lock` on
/// Android.
const ANDROID_MIN_RUST_MINOR: u32 = 98;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=RUSTC");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "android" {
        return;
    }

    let rustc = env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string());
    let Some(version) = rustc_version(&rustc) else {
        println!(
            "cargo:warning=could not determine the version of `{rustc}`; Graft needs Rust \
             1.{ANDROID_MIN_RUST_MINOR} or newer on Android"
        );
        return;
    };

    if !is_supported_on_android(&version) {
        eprintln!(
            "error: Rust {version} is too old to build Graft for Android.\n\
             \n\
             Graft's storage engine (fjall) locks its database with std::fs::File::try_lock,\n\
             which std only supports on Android from Rust 1.{ANDROID_MIN_RUST_MINOR}. A build \
             with an older\n\
             toolchain would fail at runtime the first time a database is opened.\n\
             \n\
             Use Rust 1.{ANDROID_MIN_RUST_MINOR} or newer for Android targets, e.g. `rustup \
             update stable`\n\
             or `cargo +1.{ANDROID_MIN_RUST_MINOR} build --target <android target>`."
        );
        std::process::exit(1);
    }
}

/// Returns the version reported by `rustc --version`, e.g. `1.98.0` or
/// `1.99.0-nightly`.
fn rustc_version(rustc: &str) -> Option<String> {
    let output = Command::new(rustc).arg("--version").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8(output.stdout).ok()?;
    // The output looks like `rustc 1.98.0 (abcdef123 2026-01-01)`.
    stdout.split_whitespace().nth(1).map(str::to_string)
}

/// Returns whether `version` (`major.minor.patch[-channel]`) is new enough for
/// Android. Versions that cannot be parsed are accepted, so an unusual
/// toolchain is not blocked by this check.
fn is_supported_on_android(version: &str) -> bool {
    let mut parts = version.split('.');
    let major = parts.next().and_then(|part| part.parse::<u32>().ok());
    let minor = parts.next().and_then(|part| part.parse::<u32>().ok());
    match (major, minor) {
        (Some(major), Some(minor)) => major > 1 || minor >= ANDROID_MIN_RUST_MINOR,
        _ => true,
    }
}
