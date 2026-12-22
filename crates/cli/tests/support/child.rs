use std::{
    process::{Child, Command, Output, Stdio},
    sync::mpsc,
    time::Duration,
};

pub(crate) struct ChildGuard(Option<Child>);
impl ChildGuard {
    pub(crate) fn start(command: &mut Command) -> Self {
        Self(Some(
            command
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        ))
    }
    pub(crate) fn finish(mut self) -> Output {
        self.0.take().unwrap().wait_with_output().unwrap()
    }
    pub(crate) fn interrupt(&self) {
        if let Some(child) = &self.0 {
            let _ = Command::new("kill")
                .args(["-INT", &child.id().to_string()])
                .output();
        }
    }
    pub(crate) fn take_stdout(&mut self) -> std::process::ChildStdout {
        self.0.as_mut().unwrap().stdout.take().unwrap()
    }
}
impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.interrupt();
        if let Some(mut child) = self.0.take() {
            let id = child.id().to_string();
            let (send, receive) = mpsc::channel();
            let waiter = std::thread::spawn(move || {
                let _ = send.send(child.wait());
            });
            if receive.recv_timeout(Duration::from_secs(10)).is_err() {
                let _ = Command::new("kill").args(["-TERM", &id]).output();
            }
            waiter.join().unwrap();
        }
    }
}
