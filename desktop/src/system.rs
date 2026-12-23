//! What the system tells about this process, and how to say something without
//! a window.
use std::path::Path;
use std::time::Duration;

pub struct Memory {
    /// In memory now, pages shared with other programs included.
    pub resident: u64,
    /// This process's own: Windows "private bytes", Linux anonymous memory.
    pub own: u64,
}

#[cfg(windows)]
mod imp {
    use super::*;
    use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows::Win32::System::{
        ProcessStatus::{
            GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
        },
        SystemInformation::OSVERSIONINFOW,
        Threading::{GetCurrentProcess, GetProcessTimes},
        Time::SystemTimeToTzSpecificLocalTime,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MessageBoxW,
    };
    use windows::core::HSTRING;

    pub fn memory() -> Option<Memory> {
        let mut m = PROCESS_MEMORY_COUNTERS_EX::default();
        let size = size_of_val(&m) as u32;
        let to = (&raw mut m).cast::<PROCESS_MEMORY_COUNTERS>();
        // SAFETY: `to` points to `size` writable bytes; the longer struct
        // begins with the shorter one, and Windows tells them apart by size.
        unsafe { GetProcessMemoryInfo(GetCurrentProcess(), to, size) }.ok()?;
        Some(Memory {
            resident: m.WorkingSetSize as u64,
            own: m.PrivateUsage as u64,
        })
    }

    /// Since the process was made: loading the program counts, too.
    pub fn age() -> Option<Duration> {
        let [mut made, mut a, mut b, mut c] = [FILETIME::default(); 4];
        // SAFETY: four valid pointers for the length of the call.
        unsafe { GetProcessTimes(GetCurrentProcess(), &mut made, &mut a, &mut b, &mut c) }.ok()?;
        // Counted in 100 ns since 1601.
        let made = (u64::from(made.dwHighDateTime) << 32) | u64::from(made.dwLowDateTime);
        let made = Duration::from_nanos((made - 116_444_736_000_000_000) * 100);
        let now = std::time::UNIX_EPOCH.elapsed().ok()?;
        now.checked_sub(made)
    }

    pub fn name() -> String {
        let mut v = OSVERSIONINFOW {
            dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32,
            ..Default::default()
        };
        // SAFETY: `v` is valid and says how long it is.
        let _ = unsafe { windows::Wdk::System::SystemServices::RtlGetVersion(&mut v) };
        format!(
            "Windows {}.{}.{}",
            v.dwMajorVersion, v.dwMinorVersion, v.dwBuildNumber
        )
    }

    /// The server says when in UTC, as "2026-12-23T06:33:00Z".
    pub fn local_time(utc: &str) -> Option<String> {
        let part = |a, b| utc.get(a..b)?.parse::<u16>().ok();
        let utc = SYSTEMTIME {
            wYear: part(0, 4)?,
            wMonth: part(5, 7)?,
            wDay: part(8, 10)?,
            wHour: part(11, 13)?,
            wMinute: part(14, 16)?,
            ..Default::default()
        };
        let mut t = SYSTEMTIME::default();
        // SAFETY: two valid pointers for the length of the call.
        unsafe { SystemTimeToTzSpecificLocalTime(None, &utc, &mut t) }.ok()?;
        Some(format!(
            "{}-{:02}-{:02} {:02}:{:02}",
            t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute
        ))
    }

    /// Whether reading the file would first bring it here from somewhere else.
    pub fn only_in_the_cloud(file: &Path) -> bool {
        use std::os::windows::fs::MetadataExt;
        use windows::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
            FILE_ATTRIBUTE_RECALL_ON_OPEN,
        };
        let away = FILE_ATTRIBUTE_OFFLINE
            | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS
            | FILE_ATTRIBUTE_RECALL_ON_OPEN;
        std::fs::symlink_metadata(file).is_ok_and(|m| m.file_attributes() & away.0 != 0)
    }

    pub fn message(title: &str, text: &str) {
        let style = MB_OK | MB_ICONERROR | MB_SETFOREGROUND;
        // SAFETY: no owner window, and two strings that live long enough.
        unsafe { MessageBoxW(None, &HSTRING::from(text), &HSTRING::from(title), style) };
    }
}

#[cfg(not(windows))]
mod imp {
    use super::*;

    pub fn memory() -> Option<Memory> {
        let text = std::fs::read_to_string("/proc/self/status").ok()?;
        let get = |k: &str| -> Option<u64> {
            let line = text.lines().find_map(|l| l.strip_prefix(k))?;
            Some(line.trim().trim_end_matches(" kB").parse::<u64>().ok()? << 10)
        };
        Some(Memory {
            resident: get("VmRSS:")?,
            own: get("RssAnon:")?,
        })
    }

    pub fn age() -> Option<Duration> {
        let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
        // In hundredths of a second since the machine was started.
        let made = stat.rsplit(')').next()?.split_whitespace().nth(19)?;
        let up = std::fs::read_to_string("/proc/uptime").ok()?;
        let up: f64 = up.split(' ').next()?.parse().ok()?;
        Duration::try_from_secs_f64(up - made.parse::<f64>().ok()? / 100.0).ok()
    }

    pub fn name() -> String {
        std::env::consts::OS.into()
    }

    /// Only Windows matters here: this stays UTC.
    pub fn local_time(utc: &str) -> Option<String> {
        Some(utc.get(..16)?.replace('T', " "))
    }

    pub fn only_in_the_cloud(_: &Path) -> bool {
        false
    }

    pub fn message(title: &str, text: &str) {
        eprintln!("{title}: {text}");
    }
}

pub use imp::{age, local_time, memory, message, name, only_in_the_cloud};
