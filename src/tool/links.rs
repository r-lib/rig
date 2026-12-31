//! The commands of installed tools in the binary directory: symbolic links
//! on Unix, rig's shims on Windows.
//!
//! A link belongs to a tool if it points into the tool's directory, so rig
//! never needs a separate list of the links it made.

use std::error::Error;
use std::path::{Path, PathBuf};

/// Names that rig uses for R's quick links. A tool never gets these.
fn is_reserved(name: &str) -> bool {
    let name = name.strip_suffix(".exe").unwrap_or(name);
    matches!(name, "R" | "Rscript" | "RS" | "rig" | "rigenv") || name.starts_with("R-")
}

pub fn check_name(name: &str) -> Result<(), Box<dyn Error>> {
    if is_reserved(name) {
        bail!(
            "A tool cannot have a command called `{}`, rig uses this name for R",
            name
        );
    }
    Ok(())
}

/// The link for the command `name` in `bin_dir`.
pub fn link_path(bin_dir: &Path, name: &str) -> PathBuf {
    if cfg!(windows) {
        bin_dir.join(format!("{}.exe", name))
    } else {
        bin_dir.join(name)
    }
}

/// Who a file in the binary directory belongs to.
#[derive(Debug, Clone, PartialEq)]
pub enum LinkOwner {
    /// Nothing is there.
    Missing,
    /// A link into the tool directory, of the tool in `dir`.
    Tool { dir: PathBuf, target: PathBuf },
    /// Something else: a file, or a link rig did not make for a tool.
    Other,
}

/// The target of a link rig made, `None` if `path` is not one.
fn link_target(path: &Path) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        std::fs::read_link(path).ok()
    }
    #[cfg(windows)]
    {
        crate::windows::read_shim_link(path).map(|(target, _)| PathBuf::from(target))
    }
}

fn exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// Who the file at `path` belongs to. Tool directories are
/// `<tool_dir>/<backend>/<name>`.
pub fn owner(path: &Path, tool_dir: &Path) -> LinkOwner {
    if !exists(path) {
        return LinkOwner::Missing;
    }
    let Some(target) = link_target(path) else {
        return LinkOwner::Other;
    };
    let Ok(rel) = target.strip_prefix(tool_dir) else {
        return LinkOwner::Other;
    };
    let mut parts = rel.components();
    match (parts.next(), parts.next()) {
        (Some(backend), Some(name)) => LinkOwner::Tool {
            dir: tool_dir.join(backend).join(name),
            target,
        },
        _ => LinkOwner::Other,
    }
}

/// Create (or replace) the link `path` to `target`.
pub fn create_link(path: &Path, target: &Path) -> Result<(), Box<dyn Error>> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    #[cfg(unix)]
    {
        if exists(path) {
            std::fs::remove_file(path)
                .map_err(|err| format!("Cannot remove {}: {}", path.display(), err))?;
        }
        std::os::unix::fs::symlink(target, path).map_err(|err| {
            format!(
                "Cannot link {} to {}: {}",
                path.display(),
                target.display(),
                err
            )
        })?;
    }
    #[cfg(windows)]
    {
        if exists(path) && crate::windows::read_shim_link(path).is_none() {
            std::fs::remove_file(path)
                .map_err(|err| format!("Cannot remove {}: {}", path.display(), err))?;
        }
        crate::windows::write_shim_link(path, &target.to_string_lossy(), "")?;
    }
    Ok(())
}

/// Remove the link `path`.
pub fn remove_link(path: &Path) -> Result<(), Box<dyn Error>> {
    if !exists(path) {
        return Ok(());
    }
    #[cfg(unix)]
    std::fs::remove_file(path)
        .map_err(|err| format!("Cannot remove {}: {}", path.display(), err))?;
    #[cfg(windows)]
    crate::windows::remove_shim_link(path)
        .map_err(|err| format!("Cannot remove {}: {}", path.display(), err))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_names() {
        assert!(check_name("R").is_err());
        assert!(check_name("Rscript").is_err());
        assert!(check_name("R-4.5").is_err());
        assert!(check_name("rig").is_err());
        assert!(check_name("pandoc").is_ok());
        assert!(check_name("r").is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn link_owners() {
        let tmp = tempfile::tempdir().unwrap();
        let tool_dir = tmp.path().join("tools");
        let bin_dir = tmp.path().join("bin");
        let exe = tool_dir
            .join("bin")
            .join("pandoc")
            .join("bin")
            .join("pandoc");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, "").unwrap();

        let link = link_path(&bin_dir, "pandoc");
        assert_eq!(owner(&link, &tool_dir), LinkOwner::Missing);
        create_link(&link, &exe).unwrap();
        assert_eq!(
            owner(&link, &tool_dir),
            LinkOwner::Tool {
                dir: tool_dir.join("bin").join("pandoc"),
                target: exe.clone()
            }
        );

        let other = link_path(&bin_dir, "other");
        std::fs::write(&other, "").unwrap();
        assert_eq!(owner(&other, &tool_dir), LinkOwner::Other);
        let elsewhere = link_path(&bin_dir, "elsewhere");
        std::os::unix::fs::symlink("/usr/bin/true", &elsewhere).unwrap();
        assert_eq!(owner(&elsewhere, &tool_dir), LinkOwner::Other);

        // Replacing a link works, and so does removing it.
        create_link(&link, &exe).unwrap();
        remove_link(&link).unwrap();
        assert_eq!(owner(&link, &tool_dir), LinkOwner::Missing);
        remove_link(&link).unwrap();
    }
}
