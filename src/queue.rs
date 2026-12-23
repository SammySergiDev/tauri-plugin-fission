//! The disk queue: one serialized envelope per line (JSON Lines) under
//! `app_data_dir()/fission/`. An event is appended as it arrives, so it
//! survives a crash the moment `push` returns; the file is rewritten
//! (temp file, then rename) only when sent events leave the front.

use std::{
    collections::{HashSet, VecDeque},
    fs::{self, File, OpenOptions},
    io::{self, Write},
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
}

/// The queue's file in the plugin's data directory.
pub const QUEUE_FILE: &str = "queue.jsonl";

/// Appends one line to the file without the queue: the panic hook's path
/// when the queue is locked by the thread that panicked.
pub fn append_line(path: &Path, line: &str) -> io::Result<()> {
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(format!("{line}\n").as_bytes())?;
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
        let text = fs::read_to_string(&path).unwrap_or_default();
        let lines: VecDeque<String> = text
            .lines()
            .filter(|l| {
                serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(l).is_ok()
            })
            .map(str::to_owned)
            .collect();
        let bytes = lines.iter().map(String::len).sum();
        let mut queue = Self { path, lines, bytes };
        let kept = queue.lines.len();
        queue.enforce_caps();
        if queue.lines.len() != kept || text.lines().count() != kept {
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

    /// Adds one serialized envelope at the back, on disk first.
    pub fn push(&mut self, line: String) -> io::Result<()> {
        self.bytes += line.len();
        self.lines.push_back(line);
        if self.enforce_caps() > 0 {
            return self.rewrite();
        }
        append_line(&self.path, self.lines.back().expect("just pushed"))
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
        remove_if_present(&self.path)?;
        remove_if_present(&self.path.with_extension("jsonl.tmp"))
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

    fn rewrite(&self) -> io::Result<()> {
        let tmp = self.path.with_extension("jsonl.tmp");
        {
            let mut file = File::create(&tmp)?;
            for line in &self.lines {
                file.write_all(line.as_bytes())?;
                file.write_all(b"\n")?;
            }
            file.sync_data()?;
        }
        fs::rename(tmp, &self.path)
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
