//! The `O_NOFOLLOW` open flag per platform, so a file can be opened without
//! following a symbolic link at its final component. Derived from `rustix` so
//! per-architecture kernel ABI differences (e.g. Linux `x86_64` vs `aarch64`)
//! are always accurate.

/// `O_NOFOLLOW` bit for `OpenOptionsExt::custom_flags` on Unix.
#[cfg(unix)]
pub(crate) const fn o_nofollow() -> Option<i32> {
    Some(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::OpenOptionsExt;

    #[test]
    fn opening_a_symlink_with_the_flag_fails_and_a_file_succeeds() {
        let dir = crate::fixture_directory::create_unique_fixture_directory("nofollow");
        let target = dir.join("target");
        std::fs::write(&target, "x").unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let flag = o_nofollow().expect("this platform's value is listed");
        let open = |path: &std::path::Path| {
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(flag)
                .open(path)
        };
        assert!(open(&target).is_ok());
        let error = open(&link).unwrap_err();
        // ELOOP on every listed platform; EMLINK on some BSDs.
        assert!(
            matches!(error.raw_os_error(), Some(62) | Some(40) | Some(31)),
            "{error:?}"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
