//! How much memory the app uses right now (resident / working set), for
//! the status bar. `None` where the platform gives no cheap answer.

#[cfg(windows)]
pub fn resident_bytes() -> Option<u64> {
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: the counters struct is plain data, sized by `cb`, and the
    // current-process pseudo handle needs no closing.
    unsafe {
        let mut c: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        let cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        (K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, cb) != 0)
            .then_some(c.WorkingSetSize as u64)
    }
}

#[cfg(target_os = "linux")]
pub fn resident_bytes() -> Option<u64> {
    // statm: size resident shared … in pages.
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    Some(pages * 4096)
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn resident_bytes() -> Option<u64> {
    None
}

/// 152_043_520 → "145 MB"; from 10 GB up, one decimal in GB.
pub fn human(bytes: u64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    let mb = bytes as f64 / MB;
    if mb >= 10_240.0 {
        format!("{:.1} GB", mb / 1024.0)
    } else {
        format!("{} MB", mb.round() as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_this_process() {
        if cfg!(any(windows, target_os = "linux")) {
            let b = resident_bytes().expect("memory reading");
            assert!(b > 1024 * 1024, "{b}");
        }
    }

    #[test]
    fn human_sizes() {
        assert_eq!(human(152_043_520), "145 MB");
        assert_eq!(human(11 * 1024 * 1024 * 1024), "11.0 GB");
    }
}
