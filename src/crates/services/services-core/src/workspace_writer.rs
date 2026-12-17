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
