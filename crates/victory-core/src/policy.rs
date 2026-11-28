//! Rule #1, enforced at runtime: game-derived data never lands in the repo.
//!
//! Everything VIctory produces from the user's files (converted assets,
//! prepared images, shader caches, crash dumps) is as much "from the game"
//! as the files themselves. Every tool that writes such output must call
//! [`ensure_outside_repo`] on the destination first. The static half of the
//! rule is `cargo xtask policy`, which checks what git tracks.

use std::path::{Component, Path, PathBuf};

/// Marker file at the root of the source tree.
pub const ROOT_MARKER: &str = ".victory-root";

/// The source tree this binary was compiled from.
fn compiled_workspace_root() -> PathBuf {
    // crates/victory-core -> workspace root
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
}

#[derive(Debug, thiserror::Error)]
pub enum PolicyError {
    #[error(
        "refusing to use {path} for game-derived data: it is inside the VIctory source tree \
         ({root}). Keep game files, caches and outputs outside the repository \
         (see docs/asset-policy.md)"
    )]
    InsideRepo { path: PathBuf, root: PathBuf },
    #[error("cannot resolve {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
}

/// Returns `Ok` only if `path` is outside every VIctory source tree.
///
/// `path` does not have to exist yet. Two checks are made:
/// 1. it is not below the source tree this binary was built from;
/// 2. none of its ancestors contains the [`ROOT_MARKER`] file (catches
///    other clones/copies of the repository).
pub fn ensure_outside_repo(path: &Path) -> Result<(), PolicyError> {
    let resolved = resolve(path)?;

    if let Ok(root) = std::fs::canonicalize(compiled_workspace_root())
        && root.join(ROOT_MARKER).is_file()
        && resolved.starts_with(&root)
    {
        return Err(PolicyError::InsideRepo {
            path: path.to_path_buf(),
            root,
        });
    }

    for ancestor in resolved.ancestors() {
        if ancestor.join(ROOT_MARKER).is_file() {
            return Err(PolicyError::InsideRepo {
                path: path.to_path_buf(),
                root: ancestor.to_path_buf(),
            });
        }
    }
    Ok(())
}

/// True if `path` is `root` or lies below it, after resolving symlinks and
/// `..` (neither path has to exist yet). Compares whole components, so
/// `cache-old` is not inside `cache`.
pub fn is_within(path: &Path, root: &Path) -> Result<bool, PolicyError> {
    Ok(resolve(path)?.starts_with(resolve(root)?))
}

/// Canonicalizes the longest existing prefix of `path` and re-appends the
/// rest, so that paths which do not exist yet can still be compared.
fn resolve(path: &Path) -> Result<PathBuf, PolicyError> {
    let mut current = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|source| PolicyError::Io {
                path: path.to_path_buf(),
                source,
            })?
            .join(path)
    };

    // If lexical normalization collapses `..` over a non-existent tail,
    // previously unexamined existing prefixes (such as a symlink or junction
    // pointing into the repo) may now be exposed. Re-canonicalize the longest
    // existing prefix of the normalized path until it settles (bounded to
    // avoid infinite loops).
    for _ in 0..8 {
        let (out, normalized) = resolve_once(&current, path)?;
        if normalized == out || normalized == current {
            return Ok(normalized);
        }
        current = normalized;
    }
    Ok(current)
}

fn resolve_once(absolute: &Path, original: &Path) -> Result<(PathBuf, PathBuf), PolicyError> {
    let mut existing = absolute;
    let mut rest = Vec::new();
    loop {
        match std::fs::canonicalize(existing) {
            Ok(canon) => {
                let mut out = canon;
                for component in rest.iter().rev() {
                    out.push(component);
                }
                let normalized = normalize(&out);
                return Ok((out, normalized));
            }
            Err(source) => match (existing.parent(), existing.file_name()) {
                (Some(parent), Some(name)) => {
                    rest.push(name.to_os_string());
                    existing = parent;
                }
                // `file_name()` is None for a trailing `..`; keep it so `normalize` resolves it.
                (Some(parent), None) if existing.ends_with("..") => {
                    rest.push("..".into());
                    existing = parent;
                }
                _ => {
                    return Err(PolicyError::Io {
                        path: original.to_path_buf(),
                        source,
                    });
                }
            },
        }
    }
}

/// Removes `.` and resolves `..` lexically (only used on the non-existing tail).
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_paths_inside_this_repo() {
        let inside = compiled_workspace_root().join("cache").join("textures");
        assert!(matches!(
            ensure_outside_repo(&inside),
            Err(PolicyError::InsideRepo { .. })
        ));
        let sneaky = std::env::temp_dir().join("..").join("x"); // sanity: no panic
        let _ = ensure_outside_repo(&sneaky);
    }

    #[test]
    fn rejects_dotdot_escapes_back_into_repo() {
        let root = compiled_workspace_root();
        let path = root
            .join("crates")
            .join("..")
            .join("not-yet-created")
            .join("out");
        assert!(ensure_outside_repo(&path).is_err());
    }

    #[test]
    fn rejects_other_clones_via_marker() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join(ROOT_MARKER), "").unwrap();
        assert!(ensure_outside_repo(&tmp.path().join("cache")).is_err());
    }

    #[test]
    fn accepts_unrelated_directories() {
        let tmp = tempfile::tempdir().unwrap();
        ensure_outside_repo(&tmp.path().join("does").join("not").join("exist")).unwrap();
    }

    #[test]
    fn resolves_dot_dot_in_a_path_that_does_not_exist_yet() {
        let base = std::env::temp_dir().join("victory-policy-no-such");
        let path = base.join("a").join("..").join("b");
        let resolved = resolve(&path).expect("a `..` in the missing tail must resolve lexically");
        assert_eq!(resolved, resolve(&base.join("b")).unwrap());
    }

    #[test]
    fn re_canonicalizes_after_missing_dot_dot_in_tail() {
        let tmp = tempfile::tempdir().unwrap();
        let fake_repo = tempfile::tempdir().unwrap();
        std::fs::write(fake_repo.path().join(ROOT_MARKER), "").unwrap();
        let repo_sub = fake_repo.path().join("crates");
        std::fs::create_dir(&repo_sub).unwrap();

        let canon_tmp = std::fs::canonicalize(tmp.path()).unwrap();
        let existing_sub = tmp.path().join("RealSub");
        std::fs::create_dir(&existing_sub).unwrap();

        // Lexical `missing/..` before an existing directory must still
        // canonicalize that directory (including case on Windows).
        let via_missing = canon_tmp
            .join("missing")
            .join("..")
            .join("RealSub")
            .join("out");
        assert_eq!(
            resolve(&via_missing).unwrap(),
            resolve(&existing_sub.join("out")).unwrap()
        );

        // A symlink or junction into a repo subdirectory placed after
        // `missing/..` must not bypass `ensure_outside_repo`.
        let link = tmp.path().join("link-to-sub");
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&repo_sub, &link).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_dir(&repo_sub, &link).is_ok()
            || std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&link)
                .arg(&repo_sub)
                .output()
                .is_ok_and(|o| o.status.success());

        if linked {
            let sneaky = canon_tmp
                .join("missing")
                .join("..")
                .join("link-to-sub")
                .join("out");
            let result = ensure_outside_repo(&sneaky);
            let _ = std::fs::remove_dir(&link);
            assert!(
                matches!(result, Err(PolicyError::InsideRepo { .. })),
                "symlink/junction after missing/.. bypassed repo check: {result:?}"
            );
        }
    }
}
