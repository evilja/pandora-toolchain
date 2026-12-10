use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

// pndc's own console — everything it and the tools it spawns print to stdout and stderr — kept in a
// file the HTTP API can serve. Under Docker that output otherwise exists only in `docker compose
// logs` on the host, which nobody holding an API token can read: a command stuck at "Working…" left
// its explanation on a machine the person debugging it had no shell on.
pub const CONSOLE_DIR: &str = "DB/logs";
pub const CONSOLE_FILE: &str = "pndc.log";
// One rotation step: the live file plus one previous, so at most twice this on disk. Large enough
// to hold a few days of an ordinary bot, and the previous file is what survives a restart loop.
const ROTATE_BYTES: u64 = 16 * 1024 * 1024;
// A line that never ends — a progress bar redrawn with `\r`, a tool dumping binary — is written out
// in pieces of this size rather than buffered without bound.
const MAX_LINE_BYTES: usize = 64 * 1024;

pub fn console_path() -> PathBuf {
    Path::new(CONSOLE_DIR).join(CONSOLE_FILE)
}

pub fn previous_console_path() -> PathBuf {
    Path::new(CONSOLE_DIR).join(format!("{CONSOLE_FILE}.1"))
}

struct Sink {
    file: Option<File>,
    bytes: u64,
}

impl Sink {
    fn open() -> Sink {
        let _ = std::fs::create_dir_all(CONSOLE_DIR);
        let file = OpenOptions::new().create(true).append(true).open(console_path()).ok();
        let bytes = file.as_ref().and_then(|f| f.metadata().ok()).map(|m| m.len()).unwrap_or(0);
        Sink { file, bytes }
    }

    // Each stored line is `<unix seconds> <O|E> <text>`, so a reader can cut by time and tell the
    // two streams apart after they have been interleaved into one file.
    fn line(&mut self, tag: char, text: &[u8]) {
        if self.bytes >= ROTATE_BYTES {
            self.file = None;
            let _ = std::fs::rename(console_path(), previous_console_path());
            *self = Sink::open();
        }
        let Some(file) = self.file.as_mut() else { return };
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let text = String::from_utf8_lossy(text);
        let text = text.trim_end_matches(['\r', '\n']);
        let record = format!("{now} {tag} {text}\n");
        if file.write_all(record.as_bytes()).is_ok() {
            self.bytes += record.len() as u64;
        }
    }
}

// Splits what arrives on one stream into lines for the sink, holding a partial line until it ends.
struct LineSplitter {
    tag: char,
    pending: Vec<u8>,
}

impl LineSplitter {
    fn feed(&mut self, chunk: &[u8], mut emit: impl FnMut(char, &[u8])) {
        for &byte in chunk {
            if byte == b'\n' {
                emit(self.tag, &self.pending);
                self.pending.clear();
            } else {
                self.pending.push(byte);
                if self.pending.len() >= MAX_LINE_BYTES {
                    emit(self.tag, &self.pending);
                    self.pending.clear();
                }
            }
        }
    }
}

// Puts a pipe in front of fd 1 and fd 2 and starts a thread per stream that copies every byte to
// the original descriptor first — so `docker compose logs` and a terminal see exactly what they
// did before — and then to the console file. Returns whether capture is running.
//
// The copy threads are the only readers of those pipes, so nothing in them may stop: a reader that
// died would leave the next `println!` blocked on a full pipe and the whole bot with it. Every
// failure past setup is therefore swallowed — a file that cannot be written only stops the file.
#[cfg(unix)]
pub fn capture() -> bool {
    use std::os::fd::FromRawFd;

    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    let sink = Arc::new(Mutex::new(Sink::open()));
    let mut capturing = false;
    for (fd, tag) in [(libc::STDOUT_FILENO, 'O'), (libc::STDERR_FILENO, 'E')] {
        let mut pipe = [0; 2];
        // SAFETY: plain descriptor calls on descriptors this function owns; every one is checked
        // and the originals are only replaced once both ends of the new pipe exist.
        unsafe {
            if libc::pipe(pipe.as_mut_ptr()) != 0 {
                continue;
            }
            // Neither the read end nor the saved original may leak into the tools pndc spawns: a
            // child holding the read end open keeps it alive after pndc stops reading, and one
            // holding the original writes past the capture.
            libc::fcntl(pipe[0], libc::F_SETFD, libc::FD_CLOEXEC);
            let original = libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0);
            if original < 0 || libc::dup2(pipe[1], fd) < 0 {
                libc::close(pipe[0]);
                libc::close(pipe[1]);
                if original >= 0 {
                    libc::close(original);
                }
                continue;
            }
            libc::close(pipe[1]);
            if let Ok(mut fds) = CAPTURED_FDS.lock() {
                fds.push(pipe[0]);
            }
            let reader = File::from_raw_fd(pipe[0]);
            let original = File::from_raw_fd(original);
            spawn_copy(reader, original, tag, Arc::clone(&sink));
            capturing = true;
        }
    }
    if capturing {
        // SAFETY: registers a plain `extern "C"` function with no captured state.
        unsafe {
            libc::atexit(drain_at_exit);
        }
    }
    capturing
}

// The read ends of the capture pipes, for `drain_at_exit`.
#[cfg(unix)]
static CAPTURED_FDS: Mutex<Vec<libc::c_int>> = Mutex::new(Vec::new());

// `std::process::exit` — a gitsync restart, a setup refusal — ends the process with whatever was
// printed last still in a pipe, and the copy thread dies with it: those lines would reach neither
// the console file nor `docker compose logs`, and they are usually the ones that say why it exited.
// So before the process goes, wait (briefly) for the copy threads to empty the pipes.
#[cfg(unix)]
extern "C" fn drain_at_exit() {
    let _ = std::io::stdout().flush();
    let fds = match CAPTURED_FDS.try_lock() {
        Ok(fds) => fds.clone(),
        Err(_) => return,
    };
    for _ in 0..50 {
        let pending = fds.iter().any(|&fd| {
            let mut queued: libc::c_int = 0;
            // SAFETY: FIONREAD writes one int for a descriptor this module owns.
            unsafe { libc::ioctl(fd, libc::FIONREAD, &mut queued) == 0 && queued > 0 }
        });
        if !pending {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    // The last read is taken; give its write to the file and the original stream a moment.
    std::thread::sleep(std::time::Duration::from_millis(20));
}

// Windows has no descriptor table to swap, and Pandora on Windows runs in a console somebody is
// looking at. The API route says capture is off rather than serving an empty file as if it were one.
#[cfg(not(unix))]
pub fn capture() -> bool {
    false
}

#[cfg(unix)]
fn spawn_copy(mut reader: File, mut original: File, tag: char, sink: Arc<Mutex<Sink>>) {
    let _ = std::thread::Builder::new()
        .name(format!("console-{tag}"))
        .spawn(move || {
            let mut splitter = LineSplitter { tag, pending: Vec::new() };
            let mut buffer = [0u8; 8192];
            loop {
                let read = match reader.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => read,
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                };
                let chunk = &buffer[..read];
                let _ = original.write_all(chunk);
                if let Ok(mut sink) = sink.lock() {
                    splitter.feed(chunk, |tag, line| sink.line(tag, line));
                }
            }
        });
}

pub struct ConsoleQuery<'a> {
    pub lines: usize,
    pub since: Option<u64>,
    pub grep: Option<&'a str>,
}

// The newest `lines` records matching the query, oldest first, across the previous file and the
// live one — the previous file is where the lines before a restart are.
pub fn read_console(query: &ConsoleQuery) -> Vec<String> {
    let needle = query.grep.map(str::to_lowercase).filter(|needle| !needle.is_empty());
    let mut matched: Vec<String> = Vec::new();
    for path in [previous_console_path(), console_path()] {
        let Ok(bytes) = std::fs::read(&path) else { continue };
        let text = String::from_utf8_lossy(&bytes);
        for line in text.lines() {
            if let Some(since) = query.since {
                let at = line.split(' ').next().and_then(|at| at.parse::<u64>().ok()).unwrap_or(0);
                if at < since {
                    continue;
                }
            }
            if let Some(needle) = needle.as_deref() {
                if !line.to_lowercase().contains(needle) {
                    continue;
                }
            }
            matched.push(line.to_string());
        }
    }
    let skip = matched.len().saturating_sub(query.lines);
    matched.split_off(skip)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splitter_holds_partial_lines_and_caps_endless_ones() {
        let mut splitter = LineSplitter { tag: 'O', pending: Vec::new() };
        let mut out: Vec<String> = Vec::new();
        splitter.feed(b"first\nsec", |_, line| out.push(String::from_utf8_lossy(line).into_owned()));
        assert_eq!(out, vec!["first"]);
        splitter.feed(b"ond\n", |_, line| out.push(String::from_utf8_lossy(line).into_owned()));
        assert_eq!(out, vec!["first", "second"]);
        let endless = vec![b'x'; MAX_LINE_BYTES + 10];
        splitter.feed(&endless, |_, line| out.push(String::from_utf8_lossy(line).into_owned()));
        assert_eq!(out.len(), 3);
        assert_eq!(out[2].len(), MAX_LINE_BYTES);
        assert_eq!(splitter.pending.len(), 10);
    }
}
