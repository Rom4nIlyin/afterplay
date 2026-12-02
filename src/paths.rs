use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

/// Resolves the portable install root (the directory containing `AFTERPLAY.exe`).
pub fn install_root() -> io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let dir = exe
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Missing executable parent dir"))?;
    Ok(dir.to_path_buf())
}

/// Resolves `data/` inside the portable install root and ensures core subdirectories exist.
pub fn ensure_data_dir(root: &Path) -> io::Result<PathBuf> {
    let data = root.join("data");
    for sub in ["", "logs", "thumbs", "replay-buffer", "customization"] {
        let p = if sub.is_empty() {
            data.clone()
        } else {
            data.join(sub)
        };
        fs::create_dir_all(p)?;
    }
    Ok(data)
}

/// Validates that `rel` is a safe relative path staying strictly inside `root`.
#[allow(dead_code)]
pub fn safe_child(root: &Path, rel: &str) -> Result<PathBuf, String> {
    if rel.is_empty() || rel.contains(':') || rel.contains('\\') {
        return Err("Недопустимый относительный путь".to_string());
    }
    let rel_path = Path::new(rel);
    if rel_path.is_absolute() {
        return Err("Абсолютный путь запрещён".to_string());
    }
    for comp in rel_path.components() {
        match comp {
            Component::Normal(_) => {}
            _ => return Err("Недопустимый компонент пути".to_string()),
        }
    }
    let candidate = root.join(rel_path);
    Ok(candidate)
}

#[cfg(test)]
mod tests {
    use super::safe_child;
    use std::path::Path;

    #[test]
    fn rejects_traversal_and_drive_letters() {
        let root = Path::new("C:/AFTERPLAY Portable/data");
        assert!(safe_child(root, "../secret.txt").is_err());
        assert!(safe_child(root, "C:/Windows/win.ini").is_err());
        assert!(safe_child(root, "a\\b").is_err());
        assert!(safe_child(root, "thumbs/clip.jpg").is_ok());
    }
}
