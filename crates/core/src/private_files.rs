use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};

use uuid::Uuid;

use crate::atomic_file::{renameat_no_replace, renameat_no_replace_is_unsupported};

pub const PRIVATE_DIRECTORY_MODE: u32 = 0o700;
pub const PRIVATE_FILE_MODE: u32 = 0o600;

#[cfg(unix)]
fn apply_private_mode(target: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;

    // Permissions are not portable. As upstream, failure to tighten them does
    // not prevent state creation on filesystems that cannot represent them.
    let _ = fs::set_permissions(target, fs::Permissions::from_mode(mode));
}

#[cfg(not(unix))]
fn apply_private_mode(_target: &Path, _mode: u32) {}

/// Create `directoryPath` recursively with owner-only permissions for every
/// new directory, then best-effort tighten the final directory itself to 0700
/// on Unix for the pre-existing-directory case.
pub fn ensure_private_directory(directory_path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;

        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        builder.mode(PRIVATE_DIRECTORY_MODE);
        builder.create(directory_path)?;
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(directory_path)?;
    }
    apply_private_mode(directory_path, PRIVATE_DIRECTORY_MODE);
    Ok(())
}

/// A directory of this user's own below a directory others can write to, such as the
/// temporary one. What already has its name is only used when nobody else can get at it.
#[cfg(unix)]
pub fn shared_private_directory(root: &Path) -> io::Result<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};

    let user = rustix::process::getuid().as_raw();
    let directory = root.join(format!("paseo-rs-{user}"));
    match fs::DirBuilder::new()
        .mode(PRIVATE_DIRECTORY_MODE)
        .create(&directory)
    {
        Err(error) if error.kind() != ErrorKind::AlreadyExists => return Err(error),
        _ => {}
    }
    let metadata = fs::symlink_metadata(&directory)?;
    if metadata.is_dir()
        && metadata.uid() == user
        && metadata.mode() & 0o777 == PRIVATE_DIRECTORY_MODE
    {
        Ok(directory)
    } else {
        Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!("{} is not private", directory.display()),
        ))
    }
}

/// Best-effort tighten an existing file to 0600 on Unix.
pub fn ensure_private_file(file_path: &Path) {
    apply_private_mode(file_path, PRIVATE_FILE_MODE);
}

/// Create an empty private file without opening an existing inode.
///
/// Existing files, missing parents, and path type collisions are ignored just
/// like upstream's `wx` helper; other filesystem errors are returned.
pub fn create_private_file_if_missing(file_path: &Path) -> io::Result<()> {
    // Upstream intentionally makes this helper a no-op on Windows because the
    // POSIX mode/exclusive-inode semantics it protects do not exist there.
    #[cfg(not(unix))]
    {
        let _ = file_path;
        return Ok(());
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        let result = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(PRIVATE_FILE_MODE)
            .open(file_path);
        match result {
            Ok(_) => Ok(()),
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::AlreadyExists
                        | ErrorKind::NotFound
                        | ErrorKind::IsADirectory
                        | ErrorKind::NotADirectory
                ) =>
            {
                Ok(())
            }
            Err(error) => Err(error),
        }
    }
}

/// Atomically write a private file through a sibling temporary file and rename.
///
/// If the destination is an existing symlink, the symlink target is replaced so
/// the link itself remains in place. The temporary name follows upstream's
/// `.<basename>.<pid>.<uuid>` shape. This function is not the generic atomic
/// JSON helper; callers choose whether their format includes a trailing newline.
pub fn write_private_file_atomic(file_path: &Path, data: impl AsRef<[u8]>) -> io::Result<()> {
    let parent = file_path.parent().unwrap_or_else(|| Path::new("."));
    ensure_private_directory(parent)?;
    let destination = resolve_symlinked_file(file_path)?;
    let destination_parent = destination.parent().unwrap_or_else(|| Path::new("."));
    let basename = destination
        .file_name()
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "file path has no basename"))?;
    let temporary = destination_parent.join(format!(
        ".{}.{}.{}",
        basename.to_string_lossy(),
        std::process::id(),
        Uuid::new_v4()
    ));

    let write_result = write_private_temporary(&temporary, data.as_ref()).and_then(|_| {
        fs::rename(&temporary, &destination)?;
        ensure_private_file(&destination);
        Ok(())
    });

    if let Err(error) = write_result {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    Ok(())
}

pub fn write_new_private_file_atomic(file_path: &Path, data: impl AsRef<[u8]>) -> io::Result<()> {
    write_new_private_file_atomic_with_strategies(
        file_path,
        data,
        renameat_no_replace,
        |source: &Path, destination: &Path| fs::hard_link(source, destination),
        write_new_private_file_direct,
    )
}

fn write_new_private_file_atomic_with_strategies<R, H, C>(
    file_path: &Path,
    data: impl AsRef<[u8]>,
    rename_no_replace: R,
    hard_link: H,
    exclusive_create: C,
) -> io::Result<()>
where
    R: FnOnce(&Path, &Path) -> io::Result<()>,
    H: FnOnce(&Path, &Path) -> io::Result<()>,
    C: FnOnce(&Path, &[u8]) -> io::Result<()>,
{
    let parent = file_path.parent().unwrap_or_else(|| Path::new("."));
    ensure_private_directory(parent)?;
    let basename = file_path
        .file_name()
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "file path has no basename"))?;
    let temporary = parent.join(format!(
        ".{}.{}.{}",
        basename.to_string_lossy(),
        std::process::id(),
        Uuid::new_v4()
    ));
    let data = data.as_ref();
    let result = write_private_temporary_sync(&temporary, data).and_then(|_| {
        publish_new_private_file(
            &temporary,
            file_path,
            data,
            rename_no_replace,
            hard_link,
            exclusive_create,
        )
    });
    let _ = fs::remove_file(&temporary);
    if result.is_ok() {
        ensure_private_file(file_path);
    }
    result
}

fn publish_new_private_file<R, H, C>(
    source: &Path,
    destination: &Path,
    data: &[u8],
    rename_no_replace: R,
    hard_link: H,
    exclusive_create: C,
) -> io::Result<()>
where
    R: FnOnce(&Path, &Path) -> io::Result<()>,
    H: FnOnce(&Path, &Path) -> io::Result<()>,
    C: FnOnce(&Path, &[u8]) -> io::Result<()>,
{
    match rename_no_replace(source, destination) {
        Ok(()) => return Ok(()),
        Err(error)
            if error.kind() == ErrorKind::AlreadyExists
                || !renameat_no_replace_is_unsupported(&error) =>
        {
            return Err(error);
        }
        Err(_) => {}
    }

    match hard_link(source, destination) {
        Ok(()) => return Ok(()),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => return Err(error),
        Err(_) => {}
    }

    exclusive_create(destination, data)
}

fn write_new_private_file_direct(file_path: &Path, data: &[u8]) -> io::Result<()> {
    write_new_private_file_direct_with_write(file_path, data, |file, data| {
        file.write_all(data)?;
        file.sync_all()
    })
}

fn write_new_private_file_direct_with_write<W>(
    file_path: &Path,
    data: &[u8],
    write: W,
) -> io::Result<()>
where
    W: FnOnce(&mut fs::File, &[u8]) -> io::Result<()>,
{
    let mut file = create_new_private_file(file_path)?;
    if let Err(error) = write(&mut file, data) {
        drop(file);
        let _ = fs::remove_file(file_path);
        return Err(error);
    }
    Ok(())
}

fn create_new_private_file(file_path: &Path) -> io::Result<fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(PRIVATE_FILE_MODE)
            .open(file_path)
    }

    #[cfg(not(unix))]
    {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(file_path)
    }
}

fn write_private_temporary(temporary: &Path, data: &[u8]) -> io::Result<()> {
    write_private_temporary_with_sync(temporary, data, false)
}

fn write_private_temporary_sync(temporary: &Path, data: &[u8]) -> io::Result<()> {
    write_private_temporary_with_sync(temporary, data, true)
}

fn write_private_temporary_with_sync(temporary: &Path, data: &[u8], sync: bool) -> io::Result<()> {
    let mut file = open_private_temporary(temporary)?;
    file.write_all(data)?;
    if sync {
        file.sync_all()?;
    }
    Ok(())
}

fn open_private_temporary(temporary: &Path) -> io::Result<fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(PRIVATE_FILE_MODE)
            .open(temporary)
    }

    #[cfg(not(unix))]
    {
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(temporary)
    }
}

fn resolve_symlinked_file(file_path: &Path) -> io::Result<PathBuf> {
    match fs::canonicalize(file_path) {
        Ok(path) => Ok(path),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(file_path.to_path_buf()),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn unsupported_no_replace_rename_error() -> io::Error {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let error = io::Error::from(rustix::io::Errno::INVAL);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let error = io::Error::new(ErrorKind::Unsupported, "no-replace rename unsupported");
        error
    }

    #[cfg(unix)]
    #[test]
    fn private_directories_and_atomic_writes_use_owner_only_modes() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().expect("tempdir");
        let intermediate = temp.path().join("state");
        let directory = intermediate.join("nested");
        ensure_private_directory(&directory).expect("private directory");
        assert_eq!(
            fs::metadata(&intermediate)
                .expect("intermediate metadata")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&directory)
                .expect("directory metadata")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );

        let file = directory.join("secret.json");
        write_private_file_atomic(&file, "secret").expect("private write");
        assert_eq!(
            fs::metadata(&file)
                .expect("file metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(fs::read_to_string(&file).expect("written bytes"), "secret");
    }

    #[test]
    fn exclusive_private_creation_does_not_open_existing_files() {
        let temp = tempfile::tempdir().expect("tempdir");
        let file = temp.path().join("existing");
        fs::write(&file, "original").expect("seed");
        create_private_file_if_missing(&file).expect("existing file is ignored");
        assert_eq!(fs::read_to_string(&file).expect("bytes"), "original");
    }

    #[cfg(unix)]
    #[test]
    fn private_atomic_write_replaces_the_symlink_target_not_the_link() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().expect("tempdir");
        let target = temp.path().join("target.json");
        let link = temp.path().join("link.json");
        fs::write(&target, "old").expect("target");
        symlink(&target, &link).expect("symlink");
        write_private_file_atomic(&link, "new").expect("write through symlink");
        assert_eq!(fs::read_link(&link).expect("link remains"), target);
        assert_eq!(fs::read_to_string(&link).expect("linked bytes"), "new");
    }

    #[test]
    fn private_atomic_failure_removes_temporary_and_preserves_destination() {
        let temp = tempfile::tempdir().expect("tempdir");
        let file = temp.path().join("state.json");
        fs::write(&file, "old").expect("seed");
        let directory_as_file = temp.path().join("not-a-file");
        fs::create_dir(&directory_as_file).expect("directory collision");
        assert!(write_private_file_atomic(&directory_as_file, "new").is_err());
        assert_eq!(fs::read_to_string(&file).expect("unrelated file"), "old");
        assert!(
            fs::read_dir(temp.path())
                .expect("directory entries")
                .all(|entry| !entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .starts_with('.')),
            "temporary file must be removed"
        );
    }

    #[cfg(unix)]
    #[test]
    fn new_private_file_creation_uses_owner_only_mode() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().expect("tempdir");
        let file = temp.path().join("server-id");
        write_new_private_file_atomic(&file, "srv_created\n").expect("create private file");
        assert_eq!(
            fs::read_to_string(&file).expect("created bytes"),
            "srv_created\n"
        );
        assert_eq!(
            fs::metadata(&file)
                .expect("file metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            fs::read_dir(temp.path())
                .expect("directory")
                .map(|entry| entry.expect("entry").file_name())
                .collect::<Vec<_>>(),
            vec![std::ffi::OsString::from("server-id")]
        );
    }

    #[test]
    fn new_private_file_creation_preserves_existing_destination() {
        let temp = tempfile::tempdir().expect("tempdir");
        let file = temp.path().join("server-id");
        fs::write(&file, "srv_existing\n").expect("seed");

        let error = write_new_private_file_atomic(&file, "srv_replacement\n")
            .expect_err("existing destination must not be replaced");

        assert_eq!(error.kind(), ErrorKind::AlreadyExists);
        assert_eq!(
            fs::read_to_string(&file).expect("preserved bytes"),
            "srv_existing\n"
        );
        assert!(
            fs::read_dir(temp.path())
                .expect("directory entries")
                .all(|entry| !entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .starts_with('.')),
            "temporary file must be removed"
        );
    }

    #[test]
    fn unsupported_no_replace_rename_falls_back_to_hard_link_strategy() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let temp = tempfile::tempdir().expect("tempdir");
        let file = temp.path().join("server-id");
        let events = Rc::new(RefCell::new(Vec::<&'static str>::new()));
        let rename_events = Rc::clone(&events);
        let rename = move |_: &Path, _: &Path| -> io::Result<()> {
            rename_events.borrow_mut().push("rename");
            Err(unsupported_no_replace_rename_error())
        };
        let link_events = Rc::clone(&events);
        let hard_link = move |source: &Path, destination: &Path| -> io::Result<()> {
            link_events.borrow_mut().push("hard-link");
            fs::copy(source, destination).map(|_| ())
        };
        let exclusive_create =
            |_: &Path, _: &[u8]| -> io::Result<()> { panic!("exclusive create must not be used") };

        write_new_private_file_atomic_with_strategies(
            &file,
            "srv_created\n",
            rename,
            hard_link,
            exclusive_create,
        )
        .expect("hard-link fallback publication");

        assert_eq!(events.borrow().as_slice(), &["rename", "hard-link"][..]);
        assert_eq!(
            fs::read_to_string(&file).expect("published bytes"),
            "srv_created\n"
        );
        assert!(
            fs::read_dir(temp.path())
                .expect("directory entries")
                .all(|entry| !entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .starts_with('.')),
            "temporary file must be removed"
        );
    }

    #[test]
    fn nonunsupported_rename_error_does_not_use_fallbacks() {
        let temp = tempfile::tempdir().expect("tempdir");
        let file = temp.path().join("server-id");
        let rename = |_: &Path, _: &Path| -> io::Result<()> {
            Err(io::Error::new(ErrorKind::PermissionDenied, "rename failed"))
        };
        let hard_link = |_: &Path, _: &Path| -> io::Result<()> {
            panic!("hard-link fallback must not be used")
        };
        let exclusive_create = |_: &Path, _: &[u8]| -> io::Result<()> {
            panic!("exclusive-create fallback must not be used")
        };

        let error = write_new_private_file_atomic_with_strategies(
            &file,
            "srv_created\n",
            rename,
            hard_link,
            exclusive_create,
        )
        .expect_err("rename failure must surface");

        assert_eq!(error.kind(), ErrorKind::PermissionDenied);
        assert!(!file.exists());
        assert!(
            fs::read_dir(temp.path())
                .expect("directory entries")
                .all(|entry| !entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .starts_with('.')),
            "temporary file must be removed"
        );
    }

    #[test]
    fn unsupported_rename_and_hard_link_fall_back_to_exclusive_create() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let temp = tempfile::tempdir().expect("tempdir");
        let file = temp.path().join("server-id");
        let events = Rc::new(RefCell::new(Vec::<&'static str>::new()));
        let rename_events = Rc::clone(&events);
        let rename = move |_: &Path, _: &Path| -> io::Result<()> {
            rename_events.borrow_mut().push("rename");
            Err(unsupported_no_replace_rename_error())
        };
        let link_events = Rc::clone(&events);
        let hard_link = move |_: &Path, _: &Path| -> io::Result<()> {
            link_events.borrow_mut().push("hard-link");
            Err(io::Error::new(
                ErrorKind::Unsupported,
                "hard links unsupported",
            ))
        };
        let create_events = Rc::clone(&events);
        let exclusive_create = move |path: &Path, data: &[u8]| -> io::Result<()> {
            create_events.borrow_mut().push("exclusive-create");
            write_new_private_file_direct(path, data)
        };

        write_new_private_file_atomic_with_strategies(
            &file,
            "srv_created\n",
            rename,
            hard_link,
            exclusive_create,
        )
        .expect("exclusive-create fallback publication");

        assert_eq!(
            events.borrow().as_slice(),
            &["rename", "hard-link", "exclusive-create"][..]
        );
        assert_eq!(
            fs::read_to_string(&file).expect("published bytes"),
            "srv_created\n"
        );
        assert!(
            fs::read_dir(temp.path())
                .expect("directory entries")
                .all(|entry| !entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .starts_with('.')),
            "temporary file must be removed"
        );
    }

    #[test]
    fn failed_exclusive_create_write_removes_created_destination() {
        let temp = tempfile::tempdir().expect("tempdir");
        let file = temp.path().join("server-id");
        let rename =
            |_: &Path, _: &Path| -> io::Result<()> { Err(unsupported_no_replace_rename_error()) };
        let hard_link = |_: &Path, _: &Path| -> io::Result<()> {
            Err(io::Error::new(
                ErrorKind::Unsupported,
                "hard links unsupported",
            ))
        };
        let exclusive_create = |path: &Path, data: &[u8]| -> io::Result<()> {
            write_new_private_file_direct_with_write(
                path,
                data,
                |file: &mut fs::File, data: &[u8]| -> io::Result<()> {
                    file.write_all(&data[..1])?;
                    Err(io::Error::new(
                        ErrorKind::WriteZero,
                        "simulated write failure",
                    ))
                },
            )
        };

        let error = write_new_private_file_atomic_with_strategies(
            &file,
            "srv_created\n",
            rename,
            hard_link,
            exclusive_create,
        )
        .expect_err("direct-write failure must surface");

        assert_eq!(error.kind(), ErrorKind::WriteZero);
        assert!(!file.exists());
        assert!(
            fs::read_dir(temp.path())
                .expect("directory entries")
                .all(|entry| !entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .starts_with('.')),
            "temporary file must be removed"
        );
    }

    #[test]
    fn exclusive_create_cleanup_never_removes_preexisting_destination() {
        let temp = tempfile::tempdir().expect("tempdir");
        let file = temp.path().join("server-id");
        fs::write(&file, "srv_existing\n").expect("seed");
        let rename =
            |_: &Path, _: &Path| -> io::Result<()> { Err(unsupported_no_replace_rename_error()) };
        let hard_link = |_: &Path, _: &Path| -> io::Result<()> {
            Err(io::Error::new(
                ErrorKind::Unsupported,
                "hard links unsupported",
            ))
        };
        let exclusive_create = |path: &Path, data: &[u8]| -> io::Result<()> {
            write_new_private_file_direct_with_write(
                path,
                data,
                |_: &mut fs::File, _: &[u8]| -> io::Result<()> {
                    panic!("write must not start for a pre-existing destination")
                },
            )
        };

        let error = write_new_private_file_atomic_with_strategies(
            &file,
            "srv_replacement\n",
            rename,
            hard_link,
            exclusive_create,
        )
        .expect_err("pre-existing destination must not be replaced");

        assert_eq!(error.kind(), ErrorKind::AlreadyExists);
        assert_eq!(
            fs::read_to_string(&file).expect("preserved bytes"),
            "srv_existing\n"
        );
    }

    #[test]
    fn exclusive_create_fallback_preserves_existing_destination() {
        let temp = tempfile::tempdir().expect("tempdir");
        let file = temp.path().join("server-id");
        fs::write(&file, "srv_existing\n").expect("seed");
        let rename =
            |_: &Path, _: &Path| -> io::Result<()> { Err(unsupported_no_replace_rename_error()) };
        let hard_link = |_: &Path, _: &Path| -> io::Result<()> {
            Err(io::Error::new(
                ErrorKind::Unsupported,
                "hard links unsupported",
            ))
        };

        let error = write_new_private_file_atomic_with_strategies(
            &file,
            "srv_replacement\n",
            rename,
            hard_link,
            write_new_private_file_direct,
        )
        .expect_err("exclusive create must not replace an existing destination");

        assert_eq!(error.kind(), ErrorKind::AlreadyExists);
        assert_eq!(
            fs::read_to_string(&file).expect("preserved bytes"),
            "srv_existing\n"
        );
    }
}
