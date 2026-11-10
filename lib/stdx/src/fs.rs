use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

/// Reads a file as UTF-8, or fails if it is over `bytes_max`. The length is
/// checked before reading, so a file that is too large is never allocated for.
pub fn read_to_string_bounded(
    path: &Path,
    bytes_max: u64,
) -> io::Result<String> {
    let too_large = || {
        io::Error::new(
            io::ErrorKind::FileTooLarge,
            format!("the file is larger than {bytes_max} bytes"),
        )
    };
    let file = File::open(path)?;
    let length = file.metadata()?.len();
    if length > bytes_max {
        return Err(too_large());
    }
    let mut text = String::with_capacity(length as usize);
    // The file can grow after its length is read, and a pipe reports none.
    file.take(bytes_max.saturating_add(1))
        .read_to_string(&mut text)?;
    if text.len() as u64 > bytes_max {
        return Err(too_large());
    }
    Ok(text)
}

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
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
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
            a == b && a_directory == b_directory
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hegel::TestCase;
    use hegel::generators::{integers, text};

    #[hegel::test]
    fn bounded_read_returns_the_text_unless_it_is_over_the_bound(tc: TestCase) {
        let written = tc.draw(text().max_size(16));
        let bytes_max = tc.draw(integers::<u64>().max_value(32));
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("file");
        std::fs::write(&file, &written).unwrap();

        match read_to_string_bounded(&file, bytes_max) {
            Ok(read) => {
                assert_eq!(read, written);
                assert!(written.len() as u64 <= bytes_max);
            }
            Err(error) => {
                assert_eq!(error.kind(), io::ErrorKind::FileTooLarge);
                assert!(written.len() as u64 > bytes_max);
            }
        }
    }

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
