//! Built-in JSON log file sink with time-based and size-based rotation.
//!
//! Rotation only applies to the structured JSON stderr events routed through
//! `--log-file` (`query_error`, `slow_query`, `error_analysis_summary`).
//! Console startup/shutdown lines stay on stdout/stderr as before. Default
//! builds without `--log-file` keep writing JSON events to stderr directly.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

static WRITERS: OnceLock<Mutex<HashMap<PathBuf, RotatingFile>>> = OnceLock::new();

fn writers() -> &'static Mutex<HashMap<PathBuf, RotatingFile>> {
    WRITERS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Prepare the configured log file before accepting connections so invalid
/// paths fail startup instead of silently losing logs.
pub fn init(
    path: Option<&str>,
    max_size: u64,
    rotate_secs: u64,
    keep_files: usize,
) -> io::Result<()> {
    let Some(path) = path else {
        return Ok(());
    };
    if path.trim().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "log file path must not be empty",
        ));
    }
    let pb = PathBuf::from(path);
    let writer = RotatingFile::open(pb.clone(), max_size, rotate_secs, keep_files)?;
    writers()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(pb, writer);
    Ok(())
}

/// Append one JSON line to the configured rotating log file, or stderr when no
/// `--log-file` is configured. Write errors fall back to stderr rather than
/// failing the SQL connection.
pub fn write_line(
    path: Option<&str>,
    max_size: u64,
    rotate_secs: u64,
    keep_files: usize,
    line: &str,
) {
    let Some(path) = path else {
        eprintln!("{}", line);
        return;
    };
    let pb = PathBuf::from(path);
    let result = {
        let mut map = writers().lock().unwrap_or_else(|e| e.into_inner());
        if !map.contains_key(&pb) {
            match RotatingFile::open(pb.clone(), max_size, rotate_secs, keep_files) {
                Ok(writer) => {
                    map.insert(pb.clone(), writer);
                }
                Err(e) => {
                    eprintln!("yasql: cannot open log file '{}': {}", path, e);
                    eprintln!("{}", line);
                    return;
                }
            }
        }
        match map.get_mut(&pb) {
            Some(writer) => writer.write_line(line),
            None => Err(io::Error::other("log writer disappeared")),
        }
    };
    if let Err(e) = result {
        eprintln!("yasql: cannot write log file '{}': {}", path, e);
        eprintln!("{}", line);
    }
}

struct RotatingFile {
    path: PathBuf,
    file: File,
    size: u64,
    opened_at: SystemTime,
    max_size: u64,
    rotate_secs: u64,
    keep_files: usize,
}

impl RotatingFile {
    fn open(
        path: PathBuf,
        max_size: u64,
        rotate_secs: u64,
        keep_files: usize,
    ) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let meta = fs::metadata(&path).ok();
        let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
        let opened_at = if size == 0 {
            SystemTime::now()
        } else {
            meta.as_ref()
                .and_then(|m| m.created().ok())
                .unwrap_or_else(SystemTime::now)
        };
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        Ok(Self {
            path,
            file,
            size,
            opened_at,
            max_size,
            rotate_secs,
            keep_files,
        })
    }

    fn write_line(&mut self, line: &str) -> io::Result<()> {
        let now = SystemTime::now();
        let incoming = line.len() as u64 + 1;
        let time_due = self.rotate_secs > 0
            && self.size > 0
            && now
                .duration_since(self.opened_at)
                .map(|d| d.as_secs() >= self.rotate_secs)
                .unwrap_or(true);
        let size_due = self.max_size > 0
            && self.size > 0
            && self.size.saturating_add(incoming) > self.max_size;
        if time_due || size_due {
            self.rotate(now)?;
        }
        self.file.write_all(line.as_bytes())?;
        self.file.write_all(b"\n")?;
        self.file.flush()?;
        self.size = self.size.saturating_add(incoming);
        Ok(())
    }

    fn rotate(&mut self, now: SystemTime) -> io::Result<()> {
        self.file.flush()?;
        let archive = self.next_archive_path(now);
        fs::rename(&self.path, &archive)?;
        self.file = OpenOptions::new().create(true).append(true).open(&self.path)?;
        self.size = 0;
        self.opened_at = now;
        self.prune_archives();
        Ok(())
    }

    fn split_name(&self) -> (String, String) {
        let file_name = self
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("yasql.log");
        match file_name.rsplit_once('.') {
            Some((stem, ext)) => (stem.to_string(), format!(".{}", ext)),
            None => (file_name.to_string(), String::new()),
        }
    }

    fn next_archive_path(&self, now: SystemTime) -> PathBuf {
        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
        let (stem, ext) = self.split_name();
        let stamp = utc_stamp(now);
        let mut seq = 0u32;
        loop {
            let name = format!("{}-{}-{:03}{}", stem, stamp, seq, ext);
            let candidate = parent.join(name);
            if !candidate.exists() {
                return candidate;
            }
            seq = seq.saturating_add(1);
        }
    }

    fn prune_archives(&self) {
        if self.keep_files == usize::MAX {
            return;
        }
        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
        let active_name = self
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();
        let (stem, ext) = self.split_name();
        let prefix = format!("{}-", stem);
        let Ok(entries) = fs::read_dir(parent) else {
            return;
        };
        let mut archives: Vec<(String, PathBuf)> = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == active_name || !name.starts_with(&prefix) || !name.ends_with(&ext) {
                continue;
            }
            archives.push((name, entry.path()));
        }
        archives.sort_by(|a, b| a.0.cmp(&b.0));
        if archives.len() > self.keep_files {
            let remove = archives.len() - self.keep_files;
            for (_, path) in archives.into_iter().take(remove) {
                let _ = fs::remove_file(path);
            }
        }
    }
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn utc_stamp(now: SystemTime) -> String {
    let secs = now
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (y, m, d) = civil_from_days(days);
    let (hh, mm, ss) = (rem / 3_600, (rem % 3_600) / 60, rem % 60);
    format!("{:04}{:02}{:02}-{:02}{:02}{:02}", y, m, d, hh, mm, ss)
}
