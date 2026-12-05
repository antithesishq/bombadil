use std::path::Path;

/// Whether `a` and `b` name the same existing file, through any spelling or
/// link.
pub fn same_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(a), Ok(b)) = (a.metadata(), b.metadata()) {
            return a.dev() == b.dev() && a.ino() == b.ino();
        }
    }
    #[cfg(windows)]
    {
        if let (Some(a), Some(b)) = (file_identity(a), file_identity(b)) {
            return a == b;
        }
    }
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Identifies the file at `path`, if the platform can. Equal
/// identities mean the same file, even when reached by different paths.
pub fn file_identity(path: &Path) -> Option<(u64, [u8; 16])> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = path.metadata().ok()?;
        let mut id = [0; 16];
        id[..8].copy_from_slice(&metadata.ino().to_le_bytes());
        Some((metadata.dev(), id))
    }
    #[cfg(windows)]
    {
        file_id(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        None
    }
}

#[cfg(windows)]
fn file_id(path: &Path) -> Option<(u64, [u8; 16])> {
    use std::mem::size_of;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_ID_INFO, FileIdInfo,
        GetFileInformationByHandleEx,
    };

    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .ok()?;
    let mut info = FILE_ID_INFO::default();
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&raw mut info).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    };
    (ok != 0).then_some((info.VolumeSerialNumber, info.FileId.Identifier))
}

/// Whether `a` and `b` would be the same file, which need not exist: they
/// have the same name in the same directory.
pub fn same_location(a: &Path, b: &Path) -> bool {
    let directory = |path: &Path| {
        let parent = path.parent()?;
        let parent = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        parent.canonicalize().ok()
    };
    match (a.file_name(), b.file_name(), directory(a), directory(b)) {
        (Some(a), Some(b), Some(a_directory), Some(b_directory)) => {
            names_match(a, b) && a_directory == b_directory
        }
        _ => false,
    }
}

#[cfg(windows)]
fn names_match(a: &std::ffi::OsStr, b: &std::ffi::OsStr) -> bool {
    a.to_string_lossy()
        .eq_ignore_ascii_case(&b.to_string_lossy())
}

#[cfg(not(windows))]
fn names_match(a: &std::ffi::OsStr, b: &std::ffi::OsStr) -> bool {
    a == b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_location_sees_through_spellings_of_the_directory() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("trace.bin");
        assert!(same_location(&file, &file));
        assert!(same_location(&file, &directory.path().join("./trace.bin")));
        assert!(!same_location(&file, &directory.path().join("other.bin")));
        assert!(!same_location(
            &file,
            &directory.path().join("missing/trace.bin")
        ));
        assert!(same_location(
            Path::new("trace.bin"),
            Path::new("./trace.bin")
        ));
        #[cfg(windows)]
        assert!(same_location(&file, &directory.path().join("TRACE.BIN")));
    }

    #[test]
    fn links_are_the_same_file_and_siblings_are_not() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("run-k2.bin");
        std::fs::write(&file, b"").unwrap();
        assert!(same_file(&file, &file));
        assert!(!same_file(&file, &directory.path().join("shrunk.bin")));
        let link = directory.path().join("hardlink");
        std::fs::hard_link(&file, &link).unwrap();
        assert!(same_file(&file, &link));
        #[cfg(unix)]
        {
            let link = directory.path().join("symlink");
            std::os::unix::fs::symlink(&file, &link).unwrap();
            assert!(same_file(&file, &link));
        }
    }
}
