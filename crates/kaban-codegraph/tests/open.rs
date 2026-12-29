//! Directory and private-file identity (`identity`): an opened directory stays bound to its
//! object after a replacement, and the private opens refuse symlinks and non-private modes.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code: failures are the assertion

use std::os::unix::fs::PermissionsExt;

fn scratch() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("kaban-cg-")
        .tempdir()
        .expect("scratch directory")
}

#[test]
fn directory_identity_stays_bound_to_the_opened_object_after_replacement() {
    use kaban_codegraph::identity::{fs_identity, resolve_common_dir, walk};
    use std::os::unix::fs::MetadataExt;

    let scratch = scratch();
    let repo = scratch.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    std::fs::set_permissions(&repo, std::fs::Permissions::from_mode(0o700)).unwrap();
    let (handle, canonical) = resolve_common_dir(&repo, ".").unwrap();
    let before = fs_identity(&handle).unwrap();
    let metadata = std::fs::metadata(&repo).unwrap();
    #[cfg(target_os = "macos")]
    let device = metadata.dev() & 0xffff_ffff; // Darwin dev_t's 32-bit identifier.
    #[cfg(not(target_os = "macos"))]
    let device = metadata.dev();
    assert_eq!((before.dev, before.ino), (device, metadata.ino()));
    assert_eq!(
        handle.dir().owner_and_mode().unwrap(),
        (metadata.uid(), 0o700)
    );
    std::fs::rename(&repo, scratch.path().join("original")).unwrap();
    std::fs::create_dir(&repo).unwrap();
    assert_eq!(fs_identity(&handle).unwrap(), before);
    assert_ne!(
        walk(&canonical).unwrap().dev_ino().unwrap(),
        (before.dev, before.ino)
    );
}

#[test]
fn identity_opens_refuse_symlinks_and_nonprivate_modes() {
    use kaban_codegraph::identity::{IdentityError, PrivateFileError, open_private_file, walk};

    let scratch = scratch();
    let root = std::fs::canonicalize(scratch.path()).unwrap();
    let real = root.join("real");
    std::fs::create_dir(&real).unwrap();
    let linked = root.join("linked");
    std::os::unix::fs::symlink(&real, &linked).unwrap();
    assert_eq!(walk(&linked).unwrap_err(), IdentityError::SymlinkComponent);
    assert!(walk(&real).is_ok());
    let key = real.join("key");
    std::fs::write(&key, b"invented key").unwrap();
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(open_private_file(&key).is_ok());
    let key_link = root.join("key-link");
    std::os::unix::fs::symlink(&key, &key_link).unwrap();
    assert_eq!(
        open_private_file(&key_link).unwrap_err(),
        PrivateFileError::Symlink
    );
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(open_private_file(&key).unwrap_err(), PrivateFileError::Mode);
}
