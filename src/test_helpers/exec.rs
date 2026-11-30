use crate::exec::ShellExec;
use std::collections::VecDeque;
use std::error::Error;
use std::sync::{Arc, Mutex};

/// A `ShellExec` that records every command and returns empty output.
#[derive(Clone, Default)]
pub struct RecordingExec {
    calls: Arc<Mutex<Vec<String>>>,
    stdins: Arc<Mutex<Vec<Option<String>>>>,
    responses: Arc<Mutex<VecDeque<String>>>,
    failing: Arc<Mutex<Vec<String>>>,
}

impl RecordingExec {
    fn record(&self, command: &str, args: &[&str]) {
        let line = [vec![command], args.to_vec()].concat().join(" ");
        self.calls.lock().unwrap().push(line);
    }

    pub fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    /// The stdin given to each `exec_stdout` call, in order.
    pub fn stdins(&self) -> Vec<Option<String>> {
        self.stdins.lock().unwrap().clone()
    }
    pub fn with_responses(responses: &[&str]) -> Self {
        Self {
            calls: Arc::default(),
            stdins: Arc::default(),
            responses: Arc::new(Mutex::new(
                responses.iter().map(|s| s.to_string()).collect(),
            )),
            failing: Arc::default(),
        }
    }

    /// Makes every `exec` whose command line starts with `prefix` fail.
    pub fn fail_on(self, prefix: &str) -> Self {
        self.failing.lock().unwrap().push(prefix.to_string());
        self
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
        let line = [vec![command], args.to_vec()].concat().join(" ");
        if self
            .failing
            .lock()
            .unwrap()
            .iter()
            .any(|p| line.starts_with(p))
        {
            return Err(format!("{} failed", line).into());
        }
        Ok(self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_default())
    }

    fn exec_stdout(
        &self,
        command: &str,
        args: &[&str],
        stdin: Option<String>,
    ) -> Result<(), Box<dyn Error>> {
        self.record(command, args);
        self.stdins.lock().unwrap().push(stdin);
        Ok(())
    }
}
