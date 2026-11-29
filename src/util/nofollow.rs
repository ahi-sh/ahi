//! Open-time protection against following a symbolic link at the final component.

#[cfg(unix)]
pub(crate) const fn o_nofollow() -> Option<i32> {
    #[cfg(not(any(target_os = "espidf", target_os = "horizon")))]
    {
        Some(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
    }
    #[cfg(any(target_os = "espidf", target_os = "horizon"))]
    {
        None
    }
}

#[cfg(all(test, unix, not(any(target_os = "espidf", target_os = "horizon"))))]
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
        let flag = o_nofollow().unwrap();
        let open = |path: &std::path::Path| {
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(flag)
                .open(path)
        };
        assert!(open(&target).is_ok());
        let error = open(&link).unwrap_err();
        let code = rustix::io::Errno::from_io_error(&error);
        assert!(
            matches!(
                code,
                Some(rustix::io::Errno::LOOP | rustix::io::Errno::MLINK)
            ),
            "{error:?}"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
