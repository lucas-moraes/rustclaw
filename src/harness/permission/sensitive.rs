//! Recognizes files that usually hold secrets (keys, tokens, passwords).
//!
//! A prompt injection could make the model read one of them and send it out in
//! a URL, so reading them needs approval. Matching is by name only: it reduces
//! the risk, it cannot find secrets kept in ordinary files.

use std::path::Path;

/// Directories whose whole content is sensitive.
const DIRS: &[&str] = &[".ssh", ".gnupg", ".aws", ".azure", ".kube", "keychains"];

/// Sensitive `parent/name` pairs.
const NESTED: &[(&str, &str)] = &[
    (".config", "gcloud"),
    (".config", "gh"),
    (".docker", "config.json"),
];

const NAMES: &[&str] = &[
    ".env",
    ".envrc",
    ".netrc",
    "_netrc",
    ".pgpass",
    ".npmrc",
    ".pypirc",
    ".git-credentials",
    ".htpasswd",
    ".vault-token",
    ".bash_history",
    ".zsh_history",
    "auth.json",
    "credentials",
    "credentials.json",
    ".credentials.json",
    "credentials.toml",
    "secrets.json",
    "secrets.toml",
    "secrets.yaml",
    "secrets.yml",
    "id_rsa",
    "id_dsa",
    "id_ecdsa",
    "id_ed25519",
];

const EXTENSIONS: &[&str] = &["pem", "key", "p12", "pfx", "jks", "keystore", "kdbx"];

/// `.env.<suffix>` files that are templates, not secrets.
const ENV_TEMPLATES: &[&str] = &["example", "sample", "template", "dist"];

/// True when `path`, or the file a symlink there points to, looks sensitive.
pub fn is_sensitive(path: &Path) -> bool {
    matches_name(path) || std::fs::canonicalize(path).is_ok_and(|real| matches_name(&real))
}

fn matches_name(path: &Path) -> bool {
    // Case-insensitive: macOS opens `.ENV` as `.env`.
    let parts: Vec<String> = path
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
        .collect();
    let Some(name) = parts.last().map(String::as_str) else {
        return false;
    };
    parts.iter().any(|p| DIRS.contains(&p.as_str()))
        || parts
            .windows(2)
            .any(|w| NESTED.contains(&(w[0].as_str(), w[1].as_str())))
        || NAMES.contains(&name)
        || name
            .strip_prefix(".env.")
            .is_some_and(|suffix| !ENV_TEMPLATES.contains(&suffix))
        || name
            .rsplit_once('.')
            .is_some_and(|(_, ext)| EXTENSIONS.contains(&ext))
        // The environment of a running process (Linux).
        || (parts.get(1).is_some_and(|p| p == "proc") && name == "environ")
        || is_own_config(path)
}

/// RustClaw's own files that can hold tokens (`auth.json` is in `NAMES`).
fn is_own_config(path: &Path) -> bool {
    let base = crate::harness::paths::base_dir();
    ["mcp.json", "providers.json"]
        .iter()
        .map(|name| base.join(name))
        .any(|own| path == own || std::fs::canonicalize(&own).is_ok_and(|real| path == real))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_recognizes_secret_files() {
        for path in [
            "/p/.env",
            "/p/.ENV",
            "/p/.env.local",
            "/h/.ssh",
            "/h/.ssh/config",
            "/h/.aws/credentials",
            "/h/.config/gh/hosts.yml",
            "/h/.docker/config.json",
            "/p/certs/server.key",
            "/h/data/auth.json",
            "/proc/self/environ",
        ] {
            assert!(is_sensitive(Path::new(path)), "{path}");
        }
        for path in [
            "/p/.env.example",
            "/p/src/auth.rs",
            "/p/src/credentials.rs",
            "/p/config.json",
            "/p/src/key",
            "/p/environ",
        ] {
            assert!(!is_sensitive(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn test_follows_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".env"), "K=1").unwrap();
        let link = dir.path().join("notes.txt");
        std::os::unix::fs::symlink(dir.path().join(".env"), &link).unwrap();
        assert!(is_sensitive(&link));
    }
}
