//! Compile-time build metadata, so a running node can say what it is.
//!
//! # Why this exists
//!
//! A node had no way to report which commit it was built from: no version
//! endpoint, no embedded SHA, nothing. That makes "is the fix deployed?"
//! unanswerable even with full shell access to the server — you can read the
//! source tree in `/app`, but nothing proves the running binary came from it.
//! The honest answer to a deployment-verification request was "cannot be
//! determined", which is a poor place to be after a security fix.
//!
//! # Where the commit comes from
//!
//! Two sources, in order:
//!
//! 1. `HIKMALAYER_BUILD_COMMIT`, if set. Required for container builds:
//!    `.dockerignore` excludes `.git/`, so the build inside an image has no
//!    repository to ask. The Dockerfile takes it as a build argument.
//! 2. `git rev-parse HEAD` in the source tree, for ordinary local builds,
//!    with a `-dirty` suffix when the tree has uncommitted changes — because
//!    a commit id alone would otherwise misreport a modified build as if it
//!    were that exact commit.
//!
//! If neither is available the value is `unknown`. That is deliberately not
//! a build failure: `cargo install` from a tarball is legitimate. It does
//! mean such a binary cannot be matched to a commit, and the endpoint says
//! so rather than inventing one.

use std::process::Command;

fn main() {
    // Re-run when the override changes, or when git moves HEAD (a checkout,
    // commit or rebase all touch one of these).
    println!("cargo:rerun-if-env-changed=HIKMALAYER_BUILD_COMMIT");
    println!("cargo:rerun-if-changed=.git/HEAD");
    println!("cargo:rerun-if-changed=.git/refs/heads");

    let commit = std::env::var("HIKMALAYER_BUILD_COMMIT")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .or_else(git_describe)
        .unwrap_or_else(|| "unknown".to_string());

    println!("cargo:rustc-env=HIKMALAYER_BUILD_COMMIT={}", commit);

    // A fixed, sortable build time. Not a substitute for the commit: it says
    // when the binary was produced, not what went into it.
    let built_at = Command::new("date")
        .args(["-u", "+%Y-%m-%dT%H:%M:%SZ"])
        .output()
        .ok()
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .map(|value| value.trim().to_string())
        .unwrap_or_else(|| "unknown".to_string());
    println!("cargo:rustc-env=HIKMALAYER_BUILD_TIME={}", built_at);
}

/// `git rev-parse HEAD`, plus `-dirty` when the working tree is modified.
fn git_describe() -> Option<String> {
    let head = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()?;
    if !head.status.success() {
        return None;
    }
    let sha = String::from_utf8(head.stdout).ok()?.trim().to_string();
    if sha.is_empty() {
        return None;
    }

    // `--quiet` makes this exit non-zero when there ARE changes, which is
    // the signal we want; a failure to run it at all leaves the mark off
    // rather than claiming the tree is clean.
    let clean = Command::new("git")
        .args(["diff", "--quiet", "HEAD"])
        .status()
        .map(|status| status.success())
        .unwrap_or(true);

    Some(if clean { sha } else { format!("{}-dirty", sha) })
}
