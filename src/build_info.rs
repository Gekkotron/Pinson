//! Which build of Pinson is running: the crate version, the git commit it was built
//! from, and a build id that a browser tab compares across reconnects to know the
//! server was updated (see `docs/api.md`).

use std::sync::OnceLock;

use serde::Serialize;

/// Shown when the build had no git commit (a source tarball, or `PINSON_GIT_SHA` unset in Docker).
pub const DEV: &str = "dev";

/// The crate version, `0.1.0`.
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// The short git commit this binary was built from, or `"dev"`.
pub fn sha() -> &'static str {
    static SHA: OnceLock<String> = OnceLock::new();
    SHA.get_or_init(|| short_sha(env!("PINSON_GIT_SHA")))
}

/// Changes whenever the server a tab talks to may serve other code: the commit plus a
/// hash of the embedded web files, so a `dev` build whose JS changed differs too.
pub fn build_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| format!("{}.{}", sha(), crate::web::assets_hash()))
}

/// The `build` object of `/api/health` facts and of the first WebSocket `state` message.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct BuildInfo {
    pub version: &'static str,
    pub sha: &'static str,
    pub id: &'static str,
}

pub fn info() -> BuildInfo {
    BuildInfo {
        version: version(),
        sha: sha(),
        id: build_id(),
    }
}

/// The first 7 hex digits of a commit id, lowercased; `"dev"` for anything else.
fn short_sha(raw: &str) -> String {
    let raw = raw.trim();
    if raw.len() < 7 || !raw.chars().all(|c| c.is_ascii_hexdigit()) {
        return DEV.to_owned();
    }
    raw[..7].to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_sha_keeps_seven_hex_digits() {
        assert_eq!(
            short_sha("ffd9ba3e6d657cf0623ded881c644503161e3527"),
            "ffd9ba3"
        );
        assert_eq!(short_sha(" ABCDEF0\n"), "abcdef0");
        assert_eq!(short_sha("ffd9ba3"), "ffd9ba3");
    }

    #[test]
    fn short_sha_falls_back_to_dev() {
        assert_eq!(short_sha(""), DEV);
        assert_eq!(short_sha("   "), DEV);
        assert_eq!(short_sha("abc"), DEV);
        assert_eq!(short_sha("not-a-commit"), DEV);
    }

    #[test]
    fn build_id_starts_with_the_sha() {
        let id = build_id();
        let (sha_part, web) = id.split_once('.').unwrap();
        assert_eq!(sha_part, sha());
        assert_eq!(web.len(), 8);
        assert!(web.chars().all(|c| c.is_ascii_hexdigit()));
    }
}
