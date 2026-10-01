//! Worktree filesystem helpers that must never touch data they were not
//! asked to (bn-38xw0).

use std::ffi::OsStr;
use std::io;
use std::path::{Component, Path};

/// Directory names a cleanup walk never enters: git's own metadata and maw's
/// (which, in the consolidated layout, holds every sibling workspace).
fn is_protected_name(name: &OsStr) -> bool {
    name == ".git" || name == ".maw"
}

fn refuse(kind: io::ErrorKind, msg: String) -> io::Error {
    io::Error::new(kind, msg)
}

/// Remove `root/rel` only if it holds nothing but (nested) empty directories.
///
/// Such a tree is what is left of a tracked directory once its files are
/// deleted; git does not track it and it is no data.
///
/// The emptiness check is a read-only walk; nothing is deleted unless the
/// WHOLE tree is empty. Anything else fails the call with the tree untouched:
/// a file, a symlink (never followed), a `.git` or `.maw` entry anywhere in
/// the tree, a `rel` that is empty or not a plain relative path (`.`, `..`,
/// absolute), a `rel` naming `.git`/`.maw`, or a symlinked parent component.
/// `root` itself is therefore never a candidate.
///
/// bn-38xw0: the earlier copies of this helper deleted empty subdirectories
/// depth-first BEFORE discovering a file, so a call that was refused still
/// removed every empty directory in the tree.
///
/// # Errors
/// `InvalidInput` for a refused path, `DirectoryNotEmpty` when the tree holds
/// anything but empty directories, or the underlying I/O error.
pub fn remove_empty_dir_tree(root: &Path, rel: &Path) -> io::Result<()> {
    let components: Vec<Component<'_>> = rel.components().collect();
    if components.is_empty() {
        return Err(refuse(
            io::ErrorKind::InvalidInput,
            format!("refusing to remove the worktree root {}", root.display()),
        ));
    }
    let mut full = root.to_path_buf();
    for (i, component) in components.iter().enumerate() {
        let Component::Normal(name) = component else {
            return Err(refuse(
                io::ErrorKind::InvalidInput,
                format!("refusing non-normal path {}", rel.display()),
            ));
        };
        if is_protected_name(name) {
            return Err(refuse(
                io::ErrorKind::InvalidInput,
                format!("refusing to remove protected path {}", rel.display()),
            ));
        }
        full.push(name);
        let meta = full.symlink_metadata()?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            let what = if i + 1 == components.len() {
                "is not a directory"
            } else {
                "has a parent that is not a real directory"
            };
            return Err(refuse(
                io::ErrorKind::InvalidInput,
                format!("refusing to remove {}: it {what}", full.display()),
            ));
        }
    }
    if !is_empty_dir_tree(&full)? {
        return Err(refuse(
            io::ErrorKind::DirectoryNotEmpty,
            format!("{} is not empty", full.display()),
        ));
    }
    remove_checked_empty_tree(&full)
}

/// Read-only: true iff `dir` holds only real (non-symlink) directories that
/// are themselves empty trees, none named `.git` or `.maw`.
fn is_empty_dir_tree(dir: &Path) -> io::Result<bool> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        // `DirEntry::file_type` does not follow symlinks.
        if !entry.file_type()?.is_dir() || is_protected_name(&entry.file_name()) {
            return Ok(false);
        }
        if !is_empty_dir_tree(&entry.path())? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Remove a tree [`is_empty_dir_tree`] accepted. Only `remove_dir` is ever
/// called, so an entry that appears concurrently makes this fail rather than
/// be deleted.
fn remove_checked_empty_tree(dir: &Path) -> io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() && !is_protected_name(&entry.file_name()) {
            remove_checked_empty_tree(&entry.path())?;
        }
    }
    std::fs::remove_dir(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn snapshot(root: &Path) -> Vec<(PathBuf, Option<Vec<u8>>)> {
        fn walk(root: &Path, dir: &Path, out: &mut Vec<(PathBuf, Option<Vec<u8>>)>) {
            for e in fs::read_dir(dir).unwrap() {
                let e = e.unwrap();
                let p = e.path();
                let rel = p.strip_prefix(root).unwrap().to_path_buf();
                let ft = e.file_type().unwrap();
                if ft.is_dir() {
                    out.push((rel, None));
                    walk(root, &p, out);
                } else if ft.is_symlink() {
                    out.push((
                        rel,
                        Some(
                            fs::read_link(&p)
                                .unwrap()
                                .into_os_string()
                                .into_encoded_bytes(),
                        ),
                    ));
                } else {
                    out.push((rel, Some(fs::read(&p).unwrap())));
                }
            }
        }
        let mut out = Vec::new();
        walk(root, root, &mut out);
        out.sort();
        out
    }

    #[test]
    fn removes_a_wholly_empty_tree() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("d/a/b")).unwrap();
        fs::create_dir_all(root.join("d/c")).unwrap();
        remove_empty_dir_tree(root, Path::new("d")).unwrap();
        assert!(!root.join("d").exists());
    }

    /// bn-38xw0: a partly empty tree is refused and left byte-identical —
    /// its empty subdirectories included.
    #[test]
    fn partly_empty_tree_is_refused_untouched() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        // Empty dirs that sort before AND after the file, at several depths.
        fs::create_dir_all(root.join("d/a_empty/x")).unwrap();
        fs::create_dir_all(root.join("d/m/keep")).unwrap();
        fs::write(root.join("d/m/keep/f.txt"), b"data").unwrap();
        fs::create_dir_all(root.join("d/z_empty")).unwrap();
        fs::create_dir_all(root.join("d/m/0_empty")).unwrap();
        let before = snapshot(root);
        let err = remove_empty_dir_tree(root, Path::new("d")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::DirectoryNotEmpty);
        assert_eq!(
            snapshot(root),
            before,
            "a refused call must not delete anything"
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlink_in_tree_is_refused_and_not_followed() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("outside/empty")).unwrap();
        fs::create_dir_all(root.join("d/e")).unwrap();
        std::os::unix::fs::symlink(root.join("outside"), root.join("d/link")).unwrap();
        let before = snapshot(root);
        assert!(remove_empty_dir_tree(root, Path::new("d")).is_err());
        assert_eq!(snapshot(root), before);
        // A symlinked leaf or parent is refused outright.
        std::os::unix::fs::symlink(root.join("outside"), root.join("ln")).unwrap();
        let before = snapshot(root);
        assert!(remove_empty_dir_tree(root, Path::new("ln")).is_err());
        assert!(remove_empty_dir_tree(root, Path::new("ln/empty")).is_err());
        assert_eq!(snapshot(root), before);
    }

    #[test]
    fn root_dot_dotdot_absolute_and_protected_paths_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("ws");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::create_dir_all(root.join(".maw/workspaces/sib/target/tmp")).unwrap();
        fs::create_dir_all(root.join(".git/refs/empty")).unwrap();
        fs::create_dir_all(root.join("d/.git/empty")).unwrap();
        fs::create_dir_all(tmp.path().join("sibling_empty")).unwrap();
        let before = snapshot(tmp.path());
        for rel in [
            "",
            ".",
            "./",
            "..",
            "../sibling_empty",
            "sub/..",
            ".maw",
            ".git",
            ".maw/workspaces/sib/target/tmp",
            "d",
        ] {
            assert!(
                remove_empty_dir_tree(&root, Path::new(rel)).is_err(),
                "{rel:?} must be refused"
            );
        }
        assert!(remove_empty_dir_tree(&root, &tmp.path().join("sibling_empty")).is_err());
        assert_eq!(snapshot(tmp.path()), before);
    }
}
