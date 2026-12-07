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
    /// Prefixes whose next N matching commands fail.
    failing_first: Arc<Mutex<Vec<(String, usize)>>>,
    /// Commands starting with this take `.1` and are counted in flight.
    slow: Option<(String, std::time::Duration, InFlight)>,
}

/// How many slow commands ran at once, across the clones sharing it.
#[derive(Clone, Default)]
pub struct InFlight(Arc<Mutex<(usize, usize)>>);

impl InFlight {
    pub fn max(&self) -> usize {
        self.0.lock().unwrap().1
    }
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
            failing_first: Arc::default(),
            slow: None,
        }
    }

    /// Makes every `exec` whose command line starts with `prefix` take `delay`, counting
    /// how many run at once in `in_flight`.
    pub fn slow_on(
        mut self,
        prefix: &str,
        delay: std::time::Duration,
        in_flight: InFlight,
    ) -> Self {
        self.slow = Some((prefix.to_string(), delay, in_flight));
        self
    }

    /// Makes every `exec` whose command line starts with `prefix` fail.
    pub fn fail_on(self, prefix: &str) -> Self {
        self.failing.lock().unwrap().push(prefix.to_string());
        self
    }

    /// Makes the first `n` `exec`s whose command line starts with `prefix` fail.
    pub fn fail_first(self, prefix: &str, n: usize) -> Self {
        self.failing_first
            .lock()
            .unwrap()
            .push((prefix.to_string(), n));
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
        if let Some((prefix, delay, in_flight)) = &self.slow
            && line.starts_with(prefix.as_str())
        {
            {
                let mut f = in_flight.0.lock().unwrap();
                f.0 += 1;
                f.1 = f.1.max(f.0);
            }
            std::thread::sleep(*delay);
            in_flight.0.lock().unwrap().0 -= 1;
        }
        {
            let mut first = self.failing_first.lock().unwrap();
            if let Some((_, n)) = first
                .iter_mut()
                .find(|(p, n)| *n > 0 && line.starts_with(p.as_str()))
            {
                *n -= 1;
                return Err(format!("{} failed", line).into());
            }
        }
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
