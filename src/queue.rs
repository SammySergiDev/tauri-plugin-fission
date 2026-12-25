//! The disk queue: one serialized envelope per line (JSON Lines) under
//! `app_data_dir()/fission/`. Events append as they arrive. A failed write
//! keeps events in memory for retry; acknowledgment, repair, and pruning
//! rewrite the file atomically.

use std::{
    collections::{HashSet, VecDeque},
    fs::{self, File, OpenOptions},
    io::{self, BufWriter, Write},
    path::{Path, PathBuf},
};

use crate::check::batch_fit;

/// Events kept on disk, as in the SDK's queue. Past either cap the oldest go.
pub const MAX_EVENTS: usize = 1_000;
pub const MAX_BYTES: usize = 8 * 1024 * 1024;

pub struct Queue {
    path: PathBuf,
    lines: VecDeque<String>,
    bytes: usize,
    needs_separator: bool,
    dirty: bool,
}

/// The queue's file in the plugin's data directory.
pub const QUEUE_FILE: &str = "queue.jsonl";

/// Appends one line to the file without the queue: the panic hook's path
/// when the queue is locked by the thread that panicked.
pub fn append_line(path: &Path, line: &str) -> io::Result<()> {
    append_row(path, line, false)
}

fn append_row(path: &Path, line: &str, separate: bool) -> io::Result<()> {
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    let prefix = if separate { "\n" } else { "" };
    file.write_all(format!("{prefix}{line}\n").as_bytes())?;
    file.sync_data()
}

pub(crate) fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

impl Queue {
    /// Loads the queue file, skipping lines that are not a JSON object (a
    /// write cut short by a crash or a full disk).
    pub fn open(path: PathBuf) -> Self {
        let data = fs::read(&path).unwrap_or_default();
        let mut lines = VecDeque::new();
        let mut damaged = false;
        for row in data.split_inclusive(|&byte| byte == b'\n') {
            let (line, terminated) = match row.strip_suffix(b"\n") {
                Some(line) => (line, true),
                None => (row, false),
            };
            match std::str::from_utf8(line) {
                Ok(line)
                    if serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(line)
                        .is_ok() =>
                {
                    lines.push_back(line.to_owned());
                    damaged |= !terminated;
                }
                _ => damaged = true,
            }
        }
        let mut queue = Self {
            path,
            bytes: lines.iter().map(String::len).sum(),
            lines,
            needs_separator: damaged,
            dirty: false,
        };
        if queue.enforce_caps() > 0 || damaged {
            queue
                .rewrite()
                .unwrap_or_else(|e| log::warn!("fission: queue rewrite failed: {e}"));
        }
        queue
    }

    pub fn len(&self) -> usize {
        self.lines.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    /// Adds one serialized envelope at the back and attempts to persist it.
    pub fn push(&mut self, line: String) -> io::Result<()> {
        self.bytes += line.len();
        self.lines.push_back(line);
        if self.enforce_caps() > 0 {
            return self.rewrite();
        }
        let result = append_row(
            &self.path,
            self.lines.back().expect("just pushed"),
            self.needs_separator,
        );
        self.needs_separator = result.is_err();
        self.dirty |= result.is_err();
        result
    }

    pub fn retry_write(&mut self) -> io::Result<()> {
        if self.dirty {
            self.rewrite()?;
        }
        Ok(())
    }

    /// The front of the queue that fits one batch request.
    pub fn batch(&self, batch_size: usize) -> Vec<&str> {
        let sizes: Vec<usize> = self.lines.iter().map(String::len).collect();
        let n = batch_fit(&sizes, batch_size);
        self.lines.iter().take(n).map(String::as_str).collect()
    }

    /// Only acknowledge events actually in this request. Consent can purge the
    /// queue and other threads can add events while the network is in flight.
    pub fn acknowledge(&mut self, sent: &[String]) -> io::Result<()> {
        let sent: HashSet<&str> = sent.iter().map(String::as_str).collect();
        self.discard(|line| sent.contains(line))
    }

    /// Forget even a queue that was unreadable or failed an earlier rewrite.
    /// An empty in-memory queue is not proof that disk cleanup succeeded.
    pub fn clear(&mut self) -> io::Result<()> {
        self.lines.clear();
        self.bytes = 0;
        let result = remove_if_present(&self.path)
            .and_then(|()| remove_if_present(&self.path.with_extension("jsonl.tmp")));
        self.needs_separator = result.is_err();
        self.dirty = result.is_err();
        result
    }

    /// Drop buffered rows in memory and on disk in the same critical section.
    pub fn discard(&mut self, remove: impl Fn(&str) -> bool) -> io::Result<()> {
        let previous = self.lines.len();
        self.lines.retain(|line| !remove(line));
        if self.lines.len() == previous {
            return Ok(());
        }
        self.bytes = self.lines.iter().map(String::len).sum();
        self.rewrite()
    }

    /// Drops the oldest events past either cap, returning how many.
    fn enforce_caps(&mut self) -> usize {
        let mut dropped = 0;
        while self.lines.len() > MAX_EVENTS || (self.bytes > MAX_BYTES && self.lines.len() > 1) {
            let line = self.lines.pop_front().expect("non-empty");
            self.bytes -= line.len();
            dropped += 1;
        }
        if dropped > 0 {
            log::warn!("fission: queue full, dropped {dropped} oldest events");
        }
        dropped
    }

    fn rewrite(&mut self) -> io::Result<()> {
        let tmp = self.path.with_extension("jsonl.tmp");
        let result = (|| {
            let mut file = BufWriter::new(File::create(&tmp)?);
            for line in &self.lines {
                file.write_all(line.as_bytes())?;
                file.write_all(b"\n")?;
            }
            file.flush()?;
            file.get_ref().sync_data()?;
            drop(file);
            fs::rename(&tmp, &self.path)
        })();
        self.dirty = result.is_err();
        if result.is_ok() {
            self.needs_separator = false;
        } else {
            let _ = remove_if_present(&tmp);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_late_ack_cannot_consume_a_new_queue() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(QUEUE_FILE);
        let mut q = Queue::open(path.clone());
        q.push(line(1)).unwrap();
        q.discard(|_| true).unwrap();
        q.push(line(2)).unwrap();
        q.acknowledge(&[line(1)]).unwrap();
        assert_eq!(Queue::open(path).batch(10), vec![line(2)]);
    }

    fn line(i: usize) -> String {
        format!(r#"{{"n":{i}}}"#)
    }

    #[test]
    fn survives_a_restart_and_skips_a_torn_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.jsonl");
        let mut q = Queue::open(path.clone());
        q.push(line(1)).unwrap();
        q.push(line(2)).unwrap();
        drop(q);
        // A crash mid-write leaves half a line.
        append_line(&path, r#"{"n":3"#).unwrap();

        let mut q = Queue::open(path.clone());
        assert_eq!(q.batch(20), vec![line(1), line(2)]);
        let first = q.batch(1)[0].to_owned();
        q.acknowledge(&[first]).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), format!("{}\n", line(2)));
        assert_eq!(Queue::open(path).batch(20), vec![line(2)]);
    }

    #[test]
    fn recovers_complete_rows_before_a_torn_utf8_character() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(QUEUE_FILE);
        let mut q = Queue::open(path.clone());
        q.push(line(1)).unwrap();
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"{\"name\":\"\xf0\x9f")
            .unwrap();
        let mut q = Queue::open(path.clone());
        q.push(line(2)).unwrap();
        assert_eq!(Queue::open(path).batch(20), vec![line(1), line(2)]);
    }

    #[test]
    fn separates_a_torn_append_from_the_next_successful_row() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(QUEUE_FILE);
        let mut q = Queue::open(path.clone());
        q.push(line(1)).unwrap();
        let backup = dir.path().join("backup");
        fs::rename(&path, &backup).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(q.push(line(2)).is_err());

        fs::remove_dir(&path).unwrap();
        fs::rename(backup, &path).unwrap();
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"{\"n\":")
            .unwrap();
        q.push(line(3)).unwrap();
        assert_eq!(Queue::open(path).batch(20), vec![line(1), line(3)]);
    }

    #[test]
    fn a_blocked_repair_does_not_prevent_a_new_append() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(QUEUE_FILE);
        append_line(&path, &line(1)).unwrap();
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"{\"n\":")
            .unwrap();
        let tmp = path.with_extension("jsonl.tmp");
        fs::create_dir(&tmp).unwrap();

        let mut q = Queue::open(path.clone());
        q.push(line(2)).unwrap();

        fs::remove_dir(tmp).unwrap();
        assert_eq!(Queue::open(path).batch(20), vec![line(1), line(2)]);
    }

    #[test]
    fn keeps_at_most_max_events_dropping_the_oldest() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.jsonl");
        let mut q = Queue::open(path.clone());
        for i in 0..MAX_EVENTS + 5 {
            q.push(line(i)).unwrap();
        }
        assert_eq!(q.len(), MAX_EVENTS);
        assert_eq!(q.batch(1), vec![line(5)]);
        assert_eq!(Queue::open(path).len(), MAX_EVENTS);
    }

    #[test]
    fn keeps_at_most_max_bytes_dropping_the_oldest() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.jsonl");
        let mut q = Queue::open(path.clone());
        let big = |i: usize| format!(r#"{{"n":{i},"pad":"{}"}}"#, "x".repeat(MAX_BYTES / 3));
        for i in 0..4 {
            q.push(big(i)).unwrap();
        }
        assert_eq!(q.len(), 2);
        assert!(q.batch(1)[0].starts_with(r#"{"n":2"#));
        assert_eq!(Queue::open(path).len(), 2);
    }
}
