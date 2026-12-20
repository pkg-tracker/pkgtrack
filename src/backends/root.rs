//! "Ask for the password only the first time": one administrator shell,
//! started through pkexec on first use and kept for later commands.
//!
//! The password itself is never seen or stored: polkit asks for it, as always.
//! Commands reach the shell over an unnamed socket pair. Unlike a pipe, other
//! programs of the same user can't open that through /proc. The shell
//! ends when the socket closes: when the setting is turned off, when Package
//! Tracker quits, or if it crashes.
use super::output::{last_state, push, shell_words};
use anyhow::{bail, Context, Result};
use std::io::{BufRead, BufReader, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

static KEEP: AtomicBool = AtomicBool::new(false);
static SESSION: Mutex<Option<Session>> = Mutex::new(None);

/// Is the password asked for only once?
pub fn kept() -> bool {
    KEEP.load(Ordering::SeqCst)
}

pub fn set_kept(on: bool) {
    KEEP.store(on, Ordering::SeqCst);
}

/// Close the administrator shell, if one is open. Waits for a running command.
pub fn end() {
    let old = SESSION.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(s) = old {
        s.close();
    }
}

/// Run a command in the kept shell, asking for the password if it isn't open yet.
pub fn run(args: &[&str]) -> Result<(Option<i32>, String)> {
    let mut slot = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    if slot.as_mut().is_some_and(|s| !s.alive()) {
        *slot = None;
    }
    if slot.is_none() {
        let mut c = Command::new("pkexec");
        c.arg("sh");
        *slot = Some(Session::start(c)?);
    }
    let Some(s) = slot.as_mut() else { bail!("no administrator session") };
    let r = s.run(args);
    // Never reuse a shell whose state is unknown. The setting may also have
    // been turned off while this ran.
    if r.is_err() || !kept() {
        if let Some(s) = slot.take() {
            s.close();
        }
    }
    r
}

struct Session {
    child: Child,
    input: UnixStream,
    output: BufReader<ChildStdout>,
    /// Marks the end of a command's output.
    mark: String,
}

impl Session {
    /// `shell` is a command that ends up as a POSIX shell reading from stdin.
    fn start(mut shell: Command) -> Result<Session> {
        let mark = std::fs::read_to_string("/proc/sys/kernel/random/uuid").context("cannot make a session id")?;
        let (input, theirs) = UnixStream::pair()?;
        let mut child = shell
            .stdin(Stdio::from(OwnedFd::from(theirs)))
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("failed to start pkexec (is polkit installed?)")?;
        // `shell` still holds our copy of the other end; without this the
        // socket would never report that the shell is gone.
        drop(shell);
        let output = BufReader::new(child.stdout.take().context("no output from the administrator session")?);
        let mut s = Session { child, input, output, mark: format!("pkgtrack-{}", mark.trim()) };
        // Answers only once the password was accepted.
        if s.send("exec 2>&1", false).is_err() {
            s.close();
            bail!("Authorization was cancelled or denied.");
        }
        Ok(s)
    }

    fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn close(self) {
        let Session { mut child, input, output, .. } = self;
        drop(input);
        drop(output);
        let _ = child.wait();
    }

    fn run(&mut self, args: &[&str]) -> Result<(Option<i32>, String)> {
        // In a subshell, and without our socket as its input.
        let (code, log) = self.send(&format!("( {} ) </dev/null", shell_words(args)), true)?;
        if code != 0 {
            push(format!("(exited with code {code})"));
        }
        Ok((Some(code), log))
    }

    fn send(&mut self, line: &str, show: bool) -> Result<(i32, String)> {
        writeln!(self.input, "{line}\nprintf '\\n%s %s\\n' {} \"$?\"", self.mark).context("the administrator session has ended")?;
        let mut log = String::new();
        let mut blanks = 0;
        let mut buf = Vec::new();
        loop {
            buf.clear();
            if self.output.read_until(b'\n', &mut buf)? == 0 {
                bail!("The administrator session ended before the command finished.\n{log}");
            }
            let raw = String::from_utf8_lossy(&buf);
            if let Some(code) = raw.strip_prefix(&self.mark) {
                return Ok((code.trim().parse().context("unexpected reply from the administrator session")?, log));
            }
            let text = last_state(&raw);
            // The mark starts on a new line, which adds an empty one: hold
            // empty lines back until something follows them.
            if text.is_empty() {
                blanks += 1;
                continue;
            }
            for l in std::iter::repeat_n("", std::mem::take(&mut blanks)).chain([text]) {
                log.push_str(l);
                log.push('\n');
                if show {
                    push(l);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_shell_runs_many_commands() {
        let mut s = Session::start(Command::new("sh")).unwrap();
        let pid = |s: &mut Session| s.run(&["sh", "-c", "echo $PPID"]).unwrap();
        assert_eq!(pid(&mut s).0, Some(0));
        let (code, log) = s.run(&["sh", "-c", "echo one; echo; echo two >&2; printf 'no newline'; exit 3"]).unwrap();
        assert_eq!((code, log.as_str()), (Some(3), "one\n\ntwo\nno newline\n"));
        // Arguments stay arguments, and a command can't read the ones after it.
        let odd = "it's $HOME; `id`\nnext";
        assert_eq!(s.run(&["printf", "%s", odd]).unwrap().1, format!("{odd}\n"));
        assert_eq!(s.run(&["cat"]).unwrap(), (Some(0), String::new()));
        assert_eq!(s.run(&["pkgtrack-no-such-command"]).unwrap().0, Some(127));
        // Scripts often write to these by name, which fails on a socket.
        assert_eq!(s.run(&["sh", "-c", "echo a >/dev/stderr; echo b >/dev/stdout"]).unwrap(), (Some(0), "a\nb\n".into()));
        assert!(s.alive());
        s.close(); // returns only if the shell ends with its socket
    }

    #[test]
    fn refused_password_is_an_error() {
        let mut c = Command::new("sh");
        c.args(["-c", "exit 126"]);
        let e = Session::start(c).err().unwrap().to_string();
        assert!(e.contains("cancelled or denied"), "{e}");
    }
}
