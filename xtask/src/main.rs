//! `cargo xtask`-style automation for the Rust engine rebuild.
//!
//! One job only, and it is something a human or CI needs to *measure* rather
//! than assert:
//!
//! * `size` — build the release binary and report its size. P0's first data
//!   point toward the ≤ 25 MB target.
//!
//! It is development tooling. The shipped `xpst` binary never shells out to
//! Python.
//!
//! The parity/ledger capture commands that used to live here were removed with
//! the parity harness (M0.2): the Python engine they introspected is frozen and
//! deleted at M3, and the byte-parity gates they fed are gone. `size` is the
//! only measurement that still describes the Rust tree on its own terms.

use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let mut args = std::env::args().skip(1);
    let command = args.next().unwrap_or_default();
    let rest: Vec<String> = args.collect();

    let code = match command.as_str() {
        "size" => size(&rest),
        "" | "help" | "--help" | "-h" => {
            usage();
            0
        }
        other => {
            eprintln!("xtask: unknown command `{other}`");
            usage();
            2
        }
    };
    std::process::exit(code);
}

fn usage() {
    println!(
        "xtask — dev/release automation for the Rust engine rebuild\n\
         \n\
         USAGE:\n    \
         cargo xtask <command>\n\
         \n\
         COMMANDS:\n    \
         size      Build the release binary and report its size\n"
    );
}

fn repo_root() -> PathBuf {
    // xtask/ lives at the repo root; CARGO_MANIFEST_DIR is .../xtask.
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask has a parent directory")
        .to_path_buf()
}

/// Build the release binary and print its size.
fn size(args: &[String]) -> i32 {
    let root = repo_root();
    let mut build = Command::new("cargo");
    build
        .arg("build")
        .arg("--release")
        .arg("-p")
        .arg("xpst-cli")
        .current_dir(&root);
    if args.iter().any(|a| a == "--quiet") {
        build.arg("--quiet");
    }
    match build.status() {
        Ok(status) if status.success() => {}
        Ok(status) => {
            eprintln!("xtask size: cargo build failed ({status})");
            return 1;
        }
        Err(error) => {
            eprintln!("xtask size: cannot run cargo: {error}");
            return 2;
        }
    }

    let binary = root.join("target/release/xpst");
    match std::fs::metadata(&binary) {
        Ok(meta) => {
            let bytes = meta.len();
            let mib = bytes as f64 / (1024.0 * 1024.0);
            println!("binary: {}", binary.display());
            println!("size: {bytes} bytes ({mib:.2} MiB)");
            println!("P0 target reference: <= 25 MB (proposal §7 / DIRECTION D-4)");
            0
        }
        Err(error) => {
            eprintln!("xtask size: built binary not found at {binary:?}: {error}");
            1
        }
    }
}
