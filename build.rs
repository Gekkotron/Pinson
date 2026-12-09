//! Passes the git commit to the code as `PINSON_GIT_SHA` (see `src/build_info.rs`).
//!
//! `PINSON_GIT_SHA` from the environment wins: the Docker build has no `.git`, so
//! `update.sh` passes it in. Otherwise this asks git. With neither it passes an empty
//! value, which the app shows as "dev".

use std::path::Path;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=PINSON_GIT_SHA");
    let sha = match std::env::var("PINSON_GIT_SHA") {
        Ok(sha) if !sha.trim().is_empty() => sha,
        _ => {
            watch_git_head();
            git(&["rev-parse", "--short=7", "HEAD"]).unwrap_or_default()
        }
    };
    println!("cargo:rustc-env=PINSON_GIT_SHA={}", sha.trim());
}

/// Rebuilds when HEAD moves: HEAD itself (branch switch), the branch's ref (commit)
/// and packed-refs. Only existing files are watched; a missing one would rebuild every time.
fn watch_git_head() {
    let mut paths = vec![git(&["rev-parse", "--git-path", "HEAD"])];
    if let Some(branch) = git(&["symbolic-ref", "-q", "HEAD"]) {
        paths.push(git(&["rev-parse", "--git-path", &branch]));
    }
    paths.push(git(&["rev-parse", "--git-path", "packed-refs"]));
    for path in paths.into_iter().flatten() {
        if Path::new(&path).exists() {
            println!("cargo:rerun-if-changed={path}");
        }
    }
    // Without any rerun-if-changed, cargo would rerun this on every source change.
    println!("cargo:rerun-if-changed=build.rs");
}

/// One line of git output, or `None` when git is missing or fails.
fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let line = String::from_utf8(out.stdout).ok()?.trim().to_owned();
    (!line.is_empty()).then_some(line)
}
