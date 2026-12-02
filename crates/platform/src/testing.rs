use std::path::Path;
#[cfg(windows)]
use std::{io, process::Command};

/// Makes `link` a symlink to the dir `target`. On Windows without Developer
/// Mode, falls back to a junction, which needs no privileges but only works
/// with an absolute `target`. Returns `false` if no link could be made.
pub fn link_dir(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).is_ok()
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_dir(target, link).is_ok()
            || (target.is_absolute() && junction(target, link).is_ok())
    }
}

/// Links `link` to the dir at the absolute `target` with a junction.
#[cfg(windows)]
pub fn junction(target: &Path, link: &Path) -> io::Result<()> {
    let mklink = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .args([link, target])
        .output()?;
    if !mklink.status.success() {
        let error = String::from_utf8_lossy(&mklink.stderr);
        return Err(io::Error::other(format!("mklink failed: {}", error.trim())));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn a_linked_dir_shows_its_target() {
        let (root, target) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        fs::write(target.path().join("file"), "linked").unwrap();
        let link = root.path().join("link");

        assert!(link_dir(target.path(), &link));

        assert_eq!(fs::read(link.join("file")).unwrap(), b"linked");
    }
}
