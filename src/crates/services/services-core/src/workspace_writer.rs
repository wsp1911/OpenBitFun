//! Replace a single regular file under a directory capability.
//! Never truncate a pre-existing inode (it may have aliases outside the tree).
use cap_std::{
    ambient_authority,
    fs::{Dir, OpenOptions},
};
use std::{
    io::{self, Write},
    path::{Component, Path},
};
use uuid::Uuid;

pub struct WorkspaceWriter(Dir);

impl WorkspaceWriter {
    pub fn open(root: &Path) -> io::Result<Self> {
        Dir::open_ambient_dir(root, ambient_authority()).map(Self)
    }
    pub fn replace(&self, relative: &Path, bytes: &[u8]) -> io::Result<()> {
        let invalid = || {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a regular workspace file",
            )
        };
        let mut components = relative.components();
        let Some(Component::Normal(name)) = components.next_back() else {
            return Err(invalid());
        };
        let mut dir = self.0.try_clone()?;
        for component in components {
            let Component::Normal(part) = component else {
                return Err(invalid());
            };
            if !dir.symlink_metadata(part)?.is_dir() {
                return Err(invalid());
            }
            dir = dir.open_dir(part)?;
        }
        let permissions = match dir.symlink_metadata(name) {
            Ok(meta) if meta.is_file() => Some(meta.permissions()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
            _ => return Err(invalid()),
        };
        let temp = format!(".obf-{}.tmp", Uuid::new_v4());
        let mut file = dir.open_with(&temp, OpenOptions::new().write(true).create_new(true))?;
        let result = (|| {
            if let Some(mode) = permissions {
                file.set_permissions(mode)?;
            }
            file.write_all(bytes)?;
            file.sync_all()?;
            drop(file);
            dir.rename(&temp, &dir, name)
        })();
        if result.is_err() {
            let _ = dir.remove_file(temp);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn replace_stays_within_the_directory_and_breaks_inode_aliases() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("tree");
        std::fs::create_dir(&root)?;
        let writer = WorkspaceWriter::open(&root)?;
        let original = dir.path().join("original");
        std::fs::write(&original, b"private")?;
        std::fs::hard_link(&original, root.join("alias"))?;
        writer.replace(Path::new("alias"), b"isolated")?;
        assert_eq!(std::fs::read(&original)?, b"private");
        assert_eq!(std::fs::read(root.join("alias"))?, b"isolated");
        for bad in [original.as_path(), Path::new("../original"), Path::new(".")] {
            assert!(writer.replace(bad, b"forbidden").is_err());
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.path(), root.join("out"))?;
            std::os::unix::fs::symlink(&original, root.join("file"))?;
            for bad in ["out/original", "file"] {
                assert!(writer.replace(Path::new(bad), b"forbidden").is_err());
            }
        }
        assert_eq!(std::fs::read(&original)?, b"private");
        Ok(())
    }
}

/// Bounded, capability-relative discovery for a workspace whose root is
/// already authorized. Never follow entries to other directories via links.
pub struct WorkspaceListing {
    pub entries: Vec<String>,
    pub incomplete: bool,
}

impl WorkspaceWriter {
    pub fn inspect(&self, directory: &Path, needle: Option<&str>) -> io::Result<WorkspaceListing> {
        use std::io::Read;
        let invalid = || {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a directory inside the workspace",
            )
        };
        let mut base = self.0.try_clone()?;
        for part in directory.components() {
            if part == Component::CurDir {
                continue;
            }
            let Component::Normal(name) = part else {
                return Err(invalid());
            };
            if protected(name) || !base.symlink_metadata(name)?.is_dir() {
                return Err(invalid());
            }
            base = base.open_dir(name)?;
        }
        let mut result = WorkspaceListing {
            entries: vec![],
            incomplete: false,
        };
        let mut pending = vec![(base, directory.to_owned())];
        let mut budget = 8 * 1024 * 1024;
        let mut visited = 0;
        while let Some((dir, path)) = pending.pop() {
            for entry in dir.entries()? {
                let entry = entry?;
                let name = entry.file_name();
                visited += 1;
                if visited > 4000 || result.entries.len() >= 100 || budget == 0 {
                    result.incomplete = true;
                    return Ok(result);
                }
                if protected(&name) {
                    continue;
                }
                let relative = path.join(&name);
                let kind = entry.file_type()?;
                if !kind.is_file() && !kind.is_dir() {
                    continue;
                }
                let Some(query) = needle else {
                    result.entries.push(format!(
                        "{}{}",
                        relative.display(),
                        if kind.is_dir() { "/" } else { "" }
                    ));
                    continue;
                };
                if kind.is_dir() {
                    if matches!(
                        name.to_str(),
                        Some("node_modules" | "target" | ".venv" | ".cache")
                    ) {
                        continue;
                    }
                    if pending.len() >= 64 {
                        result.incomplete = true;
                        continue;
                    }
                    pending.push((dir.open_dir(name)?, relative));
                    continue;
                }
                let mut file = dir.open(name)?;
                let size = file.metadata()?.len();
                if size > 512 * 1024 || size > budget {
                    result.incomplete = true;
                    continue;
                }
                let mut buf = Vec::new();
                (&mut file).take(size).read_to_end(&mut buf)?;
                budget -= buf.len() as u64;
                let Ok(text) = std::str::from_utf8(&buf) else {
                    continue;
                };
                for (i, line) in text.lines().enumerate() {
                    if line.contains(query) {
                        result.entries.push(format!(
                            "{}:{}: {}",
                            relative.display(),
                            i + 1,
                            line.chars().take(320).collect::<String>()
                        ));
                        if result.entries.len() >= 100 {
                            result.incomplete = true;
                            return Ok(result);
                        }
                    }
                }
            }
        }
        result.entries.sort();
        Ok(result)
    }
}

fn protected(name: &std::ffi::OsStr) -> bool {
    let name = name.to_string_lossy();
    name.trim_end_matches([' ', '.'])
        .eq_ignore_ascii_case(".git")
        || name.contains(':')
}

#[cfg(test)]
#[test]
fn inspection_stays_inside_the_authorized_directory() -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("repo");
    std::fs::create_dir_all(root.join(".git"))?;
    std::fs::write(root.join(".git/config"), "needle")?;
    std::fs::write(root.join("file"), "a\nneedle\nb")?;
    #[cfg(unix)]
    std::os::unix::fs::symlink(temp.path(), root.join("out"))?;
    let fs = WorkspaceWriter::open(&root)?;
    assert_eq!(
        fs.inspect(Path::new("."), None)?.entries,
        [Path::new(".").join("file").display().to_string()]
    );
    assert_eq!(
        fs.inspect(Path::new("."), Some("needle"))?.entries,
        [format!(
            "{}:2: needle",
            Path::new(".").join("file").display()
        )]
    );
    for name in ["..", ".git", "out"] {
        assert!(fs.inspect(Path::new(name), None).is_err());
    }
    Ok(())
}
