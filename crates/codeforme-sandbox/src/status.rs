//! The helper's report to codeforme, one line per message, over an inherited pipe.
//!
//! The command's own output must stay the command's, so the helper and init talk to their
//! caller on a descriptor of their own ([`crate::STATUS_FD`]): the host process id of init
//! (to kill the whole namespace), notes for the user, and the reason a start-up failed.

use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

/// One line of the report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    /// Host process id of init, the first process of the new PID namespace.
    Pid(u32),
    /// Part of the protection is missing, or something was left out on purpose.
    Note(String),
    /// Set-up failed; nothing ran.
    Error(String),
    /// Follows an `Error` that is a refusal on purpose and not a failure of this machine:
    /// carrying on without the sandbox would leave something that must be hidden visible.
    Refused,
    /// The command is about to be executed. If it is not followed by `ExecError`, the exit
    /// status of the helper is the command's.
    Exec,
    /// The program could not be executed (errno, text).
    ExecError(i32, String),
}

impl Message {
    pub fn render(&self) -> String {
        let one_line = |s: &str| s.replace(['\n', '\r'], " ");
        match self {
            Message::Pid(p) => format!("pid {p}\n"),
            Message::Note(t) => format!("note {}\n", one_line(t)),
            Message::Error(t) => format!("error {}\n", one_line(t)),
            Message::Refused => "refused\n".to_string(),
            Message::Exec => "exec\n".to_string(),
            Message::ExecError(e, t) => format!("exec-error {e} {}\n", one_line(t)),
        }
    }

    pub fn parse(line: &str) -> Option<Message> {
        let (word, rest) = line.split_once(' ').unwrap_or((line, ""));
        Some(match word {
            "pid" => Message::Pid(rest.trim().parse().ok()?),
            "note" => Message::Note(rest.to_string()),
            "error" => Message::Error(rest.to_string()),
            "refused" => Message::Refused,
            "exec" => Message::Exec,
            "exec-error" => {
                let (errno, text) = rest.split_once(' ').unwrap_or((rest, ""));
                Message::ExecError(errno.parse().ok()?, text.to_string())
            }
            _ => return None,
        })
    }
}

/// What the helper has said so far.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Report {
    pub init_pid: Option<u32>,
    pub notes: Vec<String>,
    pub error: Option<String>,
    /// The error was a refusal (see [`Message::Refused`]).
    pub refused: bool,
    pub exec: bool,
    pub exec_error: Option<(i32, String)>,
    pending: String,
}

impl Report {
    /// Add bytes read from the pipe; a line is acted on once it is complete.
    pub fn feed(&mut self, bytes: &[u8]) {
        self.pending.push_str(&String::from_utf8_lossy(bytes));
        while let Some(i) = self.pending.find('\n') {
            let line: String = self.pending.drain(..=i).collect();
            match Message::parse(line.trim_end_matches('\n')) {
                Some(Message::Pid(p)) => self.init_pid = Some(p),
                Some(Message::Note(t)) => self.notes.push(t),
                Some(Message::Error(t)) => self.error = Some(t),
                Some(Message::Refused) => self.refused = true,
                Some(Message::Exec) => self.exec = true,
                Some(Message::ExecError(e, t)) => self.exec_error = Some((e, t)),
                None => {}
            }
        }
    }

    /// True if the helper reached `exec` and the program started.
    pub fn started(&self) -> bool {
        self.exec && self.exec_error.is_none() && self.error.is_none()
    }
}

/// The writing end, in the helper and in init.
pub struct Status {
    fd: OwnedFd,
}

impl Status {
    /// Take over [`crate::STATUS_FD`]; `None` if the caller did not pass one.
    ///
    /// # Safety
    /// The descriptor must not be in use elsewhere in this process.
    pub unsafe fn from_inherited() -> Option<Status> {
        // SAFETY: a plain query on a descriptor number.
        if unsafe { libc::fcntl(crate::STATUS_FD, libc::F_GETFD) } < 0 {
            return None;
        }
        // SAFETY: open (checked above) and, by the contract, not owned by anyone else.
        Some(Status {
            fd: unsafe { OwnedFd::from_raw_fd(crate::STATUS_FD) },
        })
    }

    /// Best effort: if the reader is gone there is nobody to tell.
    pub fn send(&self, m: &Message) {
        let mut f = std::mem::ManuallyDrop::new(unsafe {
            // SAFETY: borrows the descriptor for one write; ManuallyDrop keeps it open.
            std::fs::File::from_raw_fd(self.fd.as_raw_fd())
        });
        let _ = f.write_all(m.render().as_bytes());
    }

    pub fn note(&self, text: impl Into<String>) {
        self.send(&Message::Note(text.into()));
    }

    /// Mark the descriptor close-on-exec: it must survive until the `exec` has succeeded or
    /// failed, and then vanish so the command does not inherit it.
    pub fn close_on_exec(&self) {
        // SAFETY: plain fcntl on a descriptor we own.
        unsafe {
            libc::fcntl(self.fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_round_trip() {
        for m in [
            Message::Pid(4242),
            Message::Note("the .git is a symbolic link".into()),
            Message::Error("cannot mount /proc: EPERM".into()),
            Message::Refused,
            Message::Exec,
            Message::ExecError(2, "No such file or directory".into()),
        ] {
            assert_eq!(Message::parse(m.render().trim_end()), Some(m));
        }
    }

    #[test]
    fn newlines_in_text_cannot_forge_a_second_message() {
        let line = Message::Note("a\nexec".into()).render();
        let mut r = Report::default();
        r.feed(line.as_bytes());
        assert!(!r.exec);
        assert_eq!(r.notes, ["a exec"]);
    }

    #[test]
    fn a_report_is_assembled_from_split_reads() {
        let mut r = Report::default();
        r.feed(b"pid 12");
        assert_eq!(r.init_pid, None);
        r.feed(b"34\nnote x\nex");
        r.feed(b"ec\n");
        assert_eq!(r.init_pid, Some(1234));
        assert_eq!(r.notes, ["x"]);
        assert!(r.started());
        r.feed(b"exec-error 2 gone\n");
        assert!(!r.started());
        assert_eq!(r.exec_error, Some((2, "gone".into())));
    }

    #[test]
    fn garbage_is_ignored() {
        let mut r = Report::default();
        r.feed(b"pid notanumber\nwhat\n\n");
        assert_eq!(r, Report::default());
    }
}
