// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Which `u32` pid may reach `kill(2)`.
//!
//! `kill` reads 0 as "my process group", -1 as "every process I may signal"
//! and any other negative value as "that process group". Casting a `u32` pid
//! with `as` wraps everything above `pid_t::MAX` into that negative range
//! (`u32::MAX` becomes -1), so every call site that signals a recorded pid
//! goes through [`single_process_pid`] instead of a cast.

/// `pid` as a `pid_t` that names exactly one process, or `None` for 0 and
/// for any value above `pid_t::MAX`.
#[cfg(unix)]
pub(crate) fn single_process_pid(pid: u32) -> Option<libc::pid_t> {
    libc::pid_t::try_from(pid).ok().filter(|&raw| raw > 0)
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn only_a_positive_in_range_pid_names_a_single_process() {
        use super::single_process_pid;

        let max = libc::pid_t::MAX as u32;
        assert_eq!(single_process_pid(0), None, "0 is the caller's group");
        assert_eq!(single_process_pid(1), Some(1));
        assert_eq!(single_process_pid(4242), Some(4242));
        assert_eq!(single_process_pid(max), Some(libc::pid_t::MAX));
        assert_eq!(
            single_process_pid(max + 1),
            None,
            "pid_t::MAX + 1 would wrap to a negative group id"
        );
        assert_eq!(
            single_process_pid(u32::MAX),
            None,
            "u32::MAX would wrap to -1, every signalable process"
        );
    }

    /// Text of each module that signals a recorded `u32` pid.
    const SIGNALLING_SOURCES: [(&str, &str); 4] = [
        ("aerovault_v3.rs", include_str!("../aerovault_v3.rs")),
        ("mount_manager.rs", include_str!("../mount_manager.rs")),
        ("vault_mount.rs", include_str!("../vault_mount.rs")),
        (
            "providers/mtp/linux_libmtp.rs",
            include_str!("../providers/mtp/linux_libmtp.rs"),
        ),
    ];

    /// Pins every call site, not only the helper: a `kill` argument built
    /// with an `as` cast is the wrap this module exists to prevent, so a
    /// revert of any one guard to the old cast fails here.
    #[test]
    fn no_kill_call_casts_its_pid() {
        for (file, source) in SIGNALLING_SOURCES {
            for (at, _) in source.match_indices("libc::kill(") {
                let rest = &source[at + "libc::kill(".len()..];
                let args = &rest[..rest.find(')').expect("closed kill call")];
                assert!(
                    !args.contains(" as "),
                    "{file}: `libc::kill({args})` casts its pid; use util::pid::single_process_pid"
                );
            }
        }
    }

    #[test]
    fn each_u32_pid_signaller_goes_through_the_helper() {
        for (file, source) in SIGNALLING_SOURCES {
            assert!(
                source.contains("single_process_pid("),
                "{file} signals a u32 pid without util::pid::single_process_pid"
            );
        }
    }
}
