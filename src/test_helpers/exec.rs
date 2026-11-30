use crate::exec::ShellExec;
use std::error::Error;
use std::sync::{Arc, Mutex};

/// A `ShellExec` that records every command and returns empty output.
#[derive(Clone, Default)]
pub struct RecordingExec {
    calls: Arc<Mutex<Vec<String>>>,
}

impl RecordingExec {
    fn record(&self, command: &str, args: &[&str]) {
        let line = [vec![command], args.to_vec()].concat().join(" ");
        self.calls.lock().unwrap().push(line);
    }

    pub fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    /// Calls whose command is `podman`.
    pub fn podman_calls(&self) -> Vec<String> {
        self.calls()
            .into_iter()
            .filter(|c| c == "podman" || c.starts_with("podman "))
            .collect()
    }
}

impl ShellExec for RecordingExec {
    fn exec(
        &self,
        command: &str,
        args: &[&str],
        _stdin: Option<String>,
    ) -> Result<String, Box<dyn Error>> {
        self.record(command, args);
        Ok(String::new())
    }

    fn exec_stdout(
        &self,
        command: &str,
        args: &[&str],
        _stdin: Option<String>,
    ) -> Result<(), Box<dyn Error>> {
        self.record(command, args);
        Ok(())
    }
}
