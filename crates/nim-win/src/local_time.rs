//! The PC's local time, for showing times to people (logs are kept in UTC).

use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows::Win32::System::Time::{
    FileTimeToSystemTime, SystemTimeToFileTime, SystemTimeToTzSpecificLocalTime,
};

/// 100-nanosecond intervals from 1601-01-01 (FILETIME's epoch) to 1970-01-01.
const UNIX_EPOCH_AS_FILETIME: i64 = 116_444_736_000_000_000;

/// How far local time is ahead of UTC at `at_ms` (milliseconds since 1970,
/// UTC), with the daylight saving time then in force; `None` if Windows cannot
/// say.
pub fn offset_ms(at_ms: i64) -> Option<i64> {
    let ticks = at_ms
        .checked_mul(10_000)?
        .checked_add(UNIX_EPOCH_AS_FILETIME)?;
    let utc_file = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let mut utc = SYSTEMTIME::default();
    let mut local = SYSTEMTIME::default();
    let mut local_file = FILETIME::default();
    unsafe {
        FileTimeToSystemTime(&utc_file, &mut utc).ok()?;
        SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).ok()?;
        SystemTimeToFileTime(&local, &mut local_file).ok()?;
    }
    let local_ticks =
        (i64::from(local_file.dwHighDateTime) << 32) | i64::from(local_file.dwLowDateTime);
    Some((local_ticks - ticks) / 10_000)
}
