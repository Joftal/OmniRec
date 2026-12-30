//! Bound system tools used to inspect installers. Never leave a pipe reader or
//! an abandoned blocking worker holding an update package after cancellation.
use super::*;
use std::io::{Read, Seek};
use std::time::Instant;

pub(super) struct Probe<'a> {
    deadline: Instant,
    cancel: Option<&'a AtomicBool>,
}

impl<'a> Probe<'a> {
    pub(super) fn new(seconds: u64, cancel: Option<&'a AtomicBool>) -> Self {
        Self {
            deadline: Instant::now() + Duration::from_secs(seconds),
            cancel,
        }
    }

    pub(super) fn check(&self) -> Result<()> {
        ensure!(
            !self.cancel.is_some_and(|flag| flag.load(Ordering::Acquire)),
            "cancelled"
        );
        ensure!(
            Instant::now() < self.deadline,
            Notice(text(
                "安装包检查超时，请重试或手动安装。",
                "Installer verification timed out. Retry or install manually."
            ))
        );
        Ok(())
    }

    pub(super) fn run(&self, cmd: &mut Command) -> Result<String> {
        self.check()?;
        // Some tools can fill a pipe before they terminate. Capture only stdout,
        // using an anonymous file so that waiting for exit cannot deadlock.
        let mut output = tempfile::tempfile()?;
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(output.try_clone()?)
            .stderr(Stdio::null())
            .spawn()?;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if let Err(error) = self.check() {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(error);
                    }
                    std::thread::sleep(Duration::from_millis(40));
                }
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(error.into());
                }
            }
        };
        self.check()?;
        ensure!(status.success(), "Installer inspection failed");
        output.rewind()?;
        let mut value = String::new();
        output.take(64 * 1024).read_to_string(&mut value)?;
        Ok(value.trim().to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sleeper() -> Command {
        #[cfg(windows)]
        let mut cmd = Command::new("ping.exe");
        #[cfg(windows)]
        cmd.args(["-n", "12", "127.0.0.1"]);
        #[cfg(not(windows))]
        let mut cmd = Command::new("/bin/sleep");
        #[cfg(not(windows))]
        cmd.arg("12");
        cmd
    }

    #[test]
    fn inspection_terminates_a_stalled_child_on_timeout_or_cancel() {
        for cancel in [false, true] {
            let flag = AtomicBool::new(false);
            let start = Instant::now();
            std::thread::scope(|scope| {
                if cancel {
                    scope.spawn(|| {
                        std::thread::sleep(Duration::from_millis(150));
                        flag.store(true, Ordering::Release);
                    });
                }
                let error = Probe::new(if cancel { 10 } else { 1 }, Some(&flag))
                    .run(&mut sleeper())
                    .unwrap_err();
                assert_eq!(error.is::<Notice>(), !cancel);
            });
            assert!(start.elapsed() < Duration::from_secs(6));
        }
    }
}
