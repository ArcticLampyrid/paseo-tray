//! Crash-safe file replacement shared by every file the tray writes.

use anyhow::{bail, Context, Result};
use std::{
    fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};

/// Linux's `MAXSYMLINKS`: more links than this in a row is taken to be a loop.
const MAX_SYMLINKS: usize = 40;

/// Replaces `path` with `contents` via a uniquely named temp file in the same directory:
/// owner-only from the start on Unix (these files can hold credentials), given an existing
/// target's permissions, flushed to disk, then renamed over the target. A failed write
/// leaves the old file whole and removes its own temp file, and nothing else; only a crash
/// mid-write can leave a stray `.<name>.*.tmp` beside the target. A symlinked target is
/// replaced through the link, even a dangling one, never turned into a regular file.
pub fn write_atomically(path: &Path, contents: &str) -> Result<()> {
    let (target, existing) = follow_symlinks(path)?;
    let dir = target.parent().context("path has no parent directory")?;
    if existing.is_none() {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        // Creating the directory can make a `..` in a link's target reach something
        // resolution did not see, a symlink perhaps: never replace that.
        match fs::symlink_metadata(&target) {
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Ok(_) => bail!(
                "{} appeared while creating its directory; not replacing it",
                target.display()
            ),
            Err(e) => return Err(e).with_context(|| format!("reading {}", target.display())),
        }
    }
    let name = target
        .file_name()
        .context("path has no file name")?
        .to_string_lossy();
    let mut temp = tempfile::Builder::new()
        .prefix(&format!(".{name}."))
        .suffix(".tmp")
        .tempfile_in(dir)
        .with_context(|| format!("creating a temp file in {}", dir.display()))?;
    if let Some(meta) = existing {
        temp.as_file().set_permissions(meta.permissions())?;
    }
    temp.write_all(contents.as_bytes())
        .and_then(|()| temp.as_file().sync_all())
        .with_context(|| format!("writing {}", temp.path().display()))?;
    temp.persist(&target)
        .map(drop)
        .map_err(|e| e.error)
        .with_context(|| format!("replacing {}", target.display()))
}

/// The path a write to `path` lands on, with the metadata of what is there, if anything:
/// its final component's symlinks followed, as the kernel would, even when the last one
/// dangles. A relative link target is taken from the link's own directory. Only the final
/// component matters: the temp file shares the target's directory however it is reached.
fn follow_symlinks(path: &Path) -> Result<(PathBuf, Option<fs::Metadata>)> {
    let mut path = path.to_path_buf();
    for _ in 0..=MAX_SYMLINKS {
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let link = fs::read_link(&path)
                    .with_context(|| format!("reading the link {}", path.display()))?;
                path = path
                    .parent()
                    .map_or_else(|| link.clone(), |dir| dir.join(&link));
            }
            Ok(meta) => return Ok((path, Some(meta))),
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok((path, None)),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }
    bail!("too many levels of symbolic links at {}", path.display())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_contents_and_leaves_no_temp_files() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let file = dir.join("a.json");
        write_atomically(&file, "one").unwrap();
        write_atomically(&file, "two").unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "two");
        assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn new_files_are_owner_only_and_existing_modes_are_kept() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let file = dir.join("a.json");
        write_atomically(&file, "x").unwrap();
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).unwrap();
        write_atomically(&file, "y").unwrap();
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o640
        );
    }

    #[cfg(unix)]
    fn is_symlink(path: &Path) -> bool {
        fs::symlink_metadata(path).unwrap().file_type().is_symlink()
    }

    /// Absolute and relative links, to a file that exists and to one that does not: the
    /// link stays, the file it names gets the contents, and no temp file is left behind.
    #[cfg(unix)]
    #[test]
    fn writes_through_a_symlink() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        fs::create_dir(dir.join("data")).unwrap();
        fs::create_dir(dir.join("links")).unwrap();
        for (target, existing) in [
            (dir.join("data/abs.json"), true),
            (dir.join("data/abs-dangling.json"), false),
            (PathBuf::from("../data/rel.json"), true),
            (PathBuf::from("../data/rel-dangling.json"), false),
        ] {
            let name = target.file_name().unwrap();
            let real = dir.join("data").join(name);
            let link = dir.join("links").join(name);
            if existing {
                fs::write(&real, "old").unwrap();
            }
            symlink(&target, &link).unwrap();
            write_atomically(&link, "new").unwrap();
            assert!(is_symlink(&link), "{target:?}");
            assert_eq!(fs::read_link(&link).unwrap(), target);
            assert_eq!(fs::read_to_string(&real).unwrap(), "new", "{target:?}");
        }
        assert_eq!(fs::read_dir(dir.join("links")).unwrap().count(), 4);
        assert_eq!(fs::read_dir(dir.join("data")).unwrap().count(), 4);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_chain_is_followed_to_its_end() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        symlink("b", dir.join("a")).unwrap();
        symlink("c", dir.join("b")).unwrap();
        write_atomically(&dir.join("a"), "x").unwrap();
        assert!(is_symlink(&dir.join("a")) && is_symlink(&dir.join("b")));
        assert_eq!(fs::read_to_string(dir.join("c")).unwrap(), "x");
    }

    /// `config.json -> missing/../via` dangles until `missing/` is made, and then reaches
    /// the symlink `via`, which must not be replaced by a regular file.
    #[cfg(unix)]
    #[test]
    fn a_link_reached_only_by_creating_a_directory_is_left_alone() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        symlink("missing/../via", dir.join("config.json")).unwrap();
        symlink("real", dir.join("via")).unwrap();
        fs::write(dir.join("real"), "old").unwrap();
        let error = write_atomically(&dir.join("config.json"), "new").unwrap_err();
        assert!(format!("{error:#}").contains("not replacing"), "{error:#}");
        assert!(is_symlink(&dir.join("config.json")) && is_symlink(&dir.join("via")));
        assert_eq!(fs::read_link(dir.join("via")).unwrap(), Path::new("real"));
        assert_eq!(fs::read_to_string(dir.join("real")).unwrap(), "old");
        assert_eq!(fs::read_dir(dir.join("missing")).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_loop_fails_without_touching_either_link() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (a, b) = (dir.join("a.json"), dir.join("b.json"));
        symlink("b.json", &a).unwrap();
        symlink("a.json", &b).unwrap();
        let error = write_atomically(&a, "x").unwrap_err();
        assert!(
            format!("{error:#}").contains("too many levels"),
            "{error:#}"
        );
        assert_eq!(fs::read_link(&a).unwrap(), Path::new("b.json"));
        assert_eq!(fs::read_link(&b).unwrap(), Path::new("a.json"));
        assert_eq!(fs::read_dir(dir).unwrap().count(), 2, "no temp file left");
    }
}
