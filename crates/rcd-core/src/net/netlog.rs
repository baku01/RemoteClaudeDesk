//! A plain-text log of what the network layer does (STUN answers, DHT records, knocks, probes
//! sent and received, QUIC handshakes), so a connection that fails between two networks can be
//! traced from both ends. Lines carry UTC time to the millisecond, so the two computers' logs
//! can be read side by side.
//!
//! The file stays on this computer. It holds IP addresses and IDs, never session traffic.

use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// Past this size the log moves to `<name>.old` and starts over.
const MAX_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Default)]
pub struct NetLog {
    file: Option<Mutex<File>>,
    path: Option<PathBuf>,
}

impl NetLog {
    /// Appends to `path`; `None`, or a file that cannot be opened, logs nothing.
    pub fn open(path: Option<&Path>) -> Self {
        let Some(path) = path else { return Self::default() };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if std::fs::metadata(path).is_ok_and(|m| m.len() > MAX_BYTES) {
            let _ = std::fs::rename(path, path.with_extension("old.log"));
        }
        match OpenOptions::new().create(true).append(true).open(path) {
            Ok(file) => Self {
                file: Some(Mutex::new(file)),
                path: Some(path.to_path_buf()),
            },
            Err(_) => Self::default(),
        }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn write(&self, args: fmt::Arguments) {
        let Some(file) = &self.file else { return };
        let line = format!("{} {args}\n", utc_now());
        if let Ok(mut f) = file.lock() {
            let _ = f.write_all(line.as_bytes());
        }
    }
}

/// `2026-12-10 12:34:56.789Z`, without a date-time dependency.
fn utc_now() -> String {
    let ms = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let (secs, ms) = ((ms / 1000) as i64, ms % 1000);
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}.{ms:03}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// Days since 1970-01-01 to a proleptic Gregorian date (Howard Hinnant's algorithm).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// Short form of a nonce for log lines: enough to match the two sides' entries.
pub fn short(nonce: &[u8]) -> String {
    nonce.iter().take(4).map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20_432), (2025, 12, 10));
        assert_eq!(civil_from_days(11_016), (2000, 2, 29));
    }

    #[test]
    fn appends_lines() {
        let dir = std::env::temp_dir().join(format!("rcd-netlog-{}", rand::random::<u64>()));
        let path = dir.join("net.log");
        let log = NetLog::open(Some(&path));
        log.write(format_args!("hello {}", 1));
        log.write(format_args!("world"));
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].ends_with("Z hello 1"), "{}", lines[0]);
        NetLog::open(None).write(format_args!("ignored"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
