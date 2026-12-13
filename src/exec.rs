//! Run a subprocess with a time limit. Its diagnostics go to the journal and
//! never into an error message, because errors end up in the state file.
use crate::Result;
use std::{
    ffi::OsStr,
    io::{Read, Write},
    os::unix::process::CommandExt,
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

pub struct Cmd {
    inner: Command,
    what: String,
    limit: Duration,
    input: Option<String>,
}

/// `what` names the step in errors, for example "git fetch".
pub fn cmd(program: &str, what: &str) -> Cmd {
    let mut inner = Command::new(program);
    // Its own process group, so that the time limit reaches whatever it starts.
    inner.stdin(Stdio::null()).process_group(0);
    Cmd {
        inner,
        what: what.to_owned(),
        limit: Duration::from_secs(60),
        input: None,
    }
}

impl Cmd {
    pub fn arg(mut self, arg: impl AsRef<OsStr>) -> Self {
        self.inner.arg(arg);
        self
    }
    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.inner.args(args);
        self
    }
    pub fn dir(mut self, dir: &Path) -> Self {
        self.inner.current_dir(dir);
        self
    }
    pub fn env(mut self, key: &str, value: impl AsRef<OsStr>) -> Self {
        self.inner.env(key, value);
        self
    }
    pub fn limit(mut self, seconds: u64) -> Self {
        self.limit = Duration::from_secs(seconds);
        self
    }
    pub fn input(mut self, data: String) -> Self {
        self.inner.stdin(Stdio::piped());
        self.input = Some(data);
        self
    }
    /// For a probe whose failure is an answer and not worth a journal line.
    pub fn quiet(mut self) -> Self {
        self.inner.stderr(Stdio::null());
        self
    }

    /// Standard output of a successful run.
    pub fn output(mut self) -> Result<String> {
        self.inner.stdout(Stdio::piped());
        let deadline = Instant::now() + self.limit;
        let mut child = self.spawn()?;
        let mut pipe = child.stdout.take().ok_or("missing pipe")?;
        let (done, read) = mpsc::channel();
        thread::spawn(move || {
            let mut data = Vec::new();
            let _ = done.send(pipe.read_to_end(&mut data).map(|_| data));
        });
        let status = self.wait(&mut child, deadline)?;
        // Something the child started may still hold the pipe open.
        let data = match read.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Ok(data)) => data,
            Ok(Err(_)) => return Err(format!("{}: cannot read output", self.what)),
            Err(_) => return Err(self.timed_out(&mut child)),
        };
        if !status.success() {
            return Err(format!("{} failed", self.what));
        }
        String::from_utf8(data).map_err(|_| format!("{}: output is not UTF-8", self.what))
    }

    /// Whether the command succeeded. Its output is discarded.
    pub fn succeeds(mut self) -> Result<bool> {
        self.inner.stdout(Stdio::null());
        let mut child = self.spawn()?;
        let deadline = Instant::now() + self.limit;
        Ok(self.wait(&mut child, deadline)?.success())
    }

    /// Run for effect. Standard output joins standard error in the journal.
    pub fn run(mut self) -> Result<()> {
        self.inner.stdout(std::io::stderr());
        let mut child = self.spawn()?;
        let deadline = Instant::now() + self.limit;
        if self.wait(&mut child, deadline)?.success() {
            Ok(())
        } else {
            Err(format!("{} failed", self.what))
        }
    }

    fn spawn(&mut self) -> Result<Child> {
        let mut child = self
            .inner
            .spawn()
            .map_err(|e| format!("cannot run {}: {e}", self.what))?;
        if let Some(data) = self.input.take() {
            let mut pipe = child.stdin.take().ok_or("missing pipe")?;
            // A child that exits early closes the pipe. Its exit status tells the story.
            let _ = pipe.write_all(data.as_bytes());
        }
        Ok(child)
    }

    fn wait(&self, child: &mut Child, deadline: Instant) -> Result<ExitStatus> {
        loop {
            match child
                .try_wait()
                .map_err(|e| format!("{}: {e}", self.what))?
            {
                Some(status) => return Ok(status),
                None if Instant::now() >= deadline => return Err(self.timed_out(child)),
                None => thread::sleep(Duration::from_millis(20)),
            }
        }
    }

    // End the child and everything in its process group.
    fn timed_out(&self, child: &mut Child) -> String {
        let _ = Command::new("kill")
            .args(["-KILL", "--", &format!("-{}", child.id())])
            .stderr(Stdio::null())
            .status();
        let _ = child.kill();
        let _ = child.wait();
        format!("{} timed out after {}s", self.what, self.limit.as_secs())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str) -> Cmd {
        cmd("sh", "step").args(["-c", script])
    }

    #[test]
    fn output_and_status() {
        assert_eq!(sh("echo hi").output().unwrap(), "hi\n");
        assert_eq!(sh("cat").input("in".into()).output().unwrap(), "in");
        assert!(!sh("exit 3").quiet().succeeds().unwrap());
        // What the child printed stays out of the error.
        assert_eq!(
            sh("echo secret >&2; exit 1").quiet().output().unwrap_err(),
            "step failed"
        );
    }

    #[test]
    fn the_limit_covers_what_the_child_starts() {
        let dir = std::env::temp_dir().join(format!("srvctl-exec-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mark = dir.join("survivor");
        // A grandchild that would write the file after the limit has passed.
        let script = format!("(sleep 2; echo late >{}) & wait", mark.display());
        let started = Instant::now();
        assert_eq!(
            sh(&script).limit(0).run().unwrap_err(),
            "step timed out after 0s"
        );
        // The child exits at once, and its grandchild keeps the pipe open.
        let slow = sh("sleep 30 & echo early").limit(1).output();
        assert_eq!(slow.unwrap_err(), "step timed out after 1s");
        assert!(started.elapsed() < Duration::from_secs(10));
        thread::sleep(Duration::from_millis(2500));
        assert!(!mark.exists(), "a grandchild outlived the time limit");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
