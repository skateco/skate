//! How apply, reschedule and drain present what went wrong: node warnings under the
//! operation they came from, one line per rejected node, and a closing summary that groups
//! failures sharing a reason.

use crate::scheduler::RejectedNode;
use colored::Colorize;
use itertools::Itertools;
use std::fmt;

/// Why each of `rejected` couldn't take a pod, one indented line per node, to follow an
/// error's first line.
pub fn node_reasons(rejected: &[RejectedNode]) -> String {
    if rejected.is_empty() {
        return " no node to choose from".to_string();
    }
    rejected
        .iter()
        .map(|r| format!("\n  {}: {}", r.node_name, r.reason))
        .collect()
}

/// `text` with every line after the first indented by `indent`, so a multi-line message
/// reads as one item.
pub fn hang(text: &str, indent: &str) -> String {
    text.trim_end().replace('\n', &format!("\n{indent}"))
}

/// The warnings a node printed while running an operation that succeeded, one per line.
pub fn warnings(stderr: &str) -> Vec<String> {
    stderr
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|l| l.strip_prefix("warning: ").unwrap_or(l).to_string())
        .collect()
}

/// An operation's outcome line followed by the node's warnings about it, as one string so
/// operations running at once don't interleave.
pub fn with_warnings(line: String, stderr: &str) -> String {
    let mut out = line;
    for w in warnings(stderr) {
        out.push_str(&format!("\n    {} {}", "⚠".yellow(), w));
    }
    out
}

/// Something that failed: what, on which node, and why.
#[derive(Debug, Clone, PartialEq)]
pub struct Failure {
    pub what: String,
    pub node: Option<String>,
    pub reason: String,
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.node {
            Some(n) => write!(f, "{} on {}: {}", self.what, n, self.reason),
            None => write!(f, "{}: {}", self.what, self.reason),
        }
    }
}

/// The closing summary of `failures`, already printed in full as they happened: one line
/// per failure, except that failures with the same reason share a line, with what failed
/// listed under it (nodes merged per object). Only each reason's first line is shown.
pub fn summary(failures: &[Failure]) -> Vec<String> {
    let first_line = |r: &str| r.lines().next().unwrap_or_default().trim_end().to_string();
    let mut lines = vec![];
    for (reason, group) in &failures.iter().chunk_by_reason(|f| first_line(&f.reason)) {
        if group.len() == 1 {
            let f = group[0];
            let what = match &f.node {
                Some(n) => format!("{} on {}", f.what, n),
                None => f.what.clone(),
            };
            lines.push(format!("  {what}: {reason}"));
            continue;
        }
        lines.push(format!("  {reason} ({})", group.len()));
        for (what, same) in &group.iter().chunk_by_reason(|f| f.what.clone()) {
            let nodes = same.iter().filter_map(|f| f.node.as_deref()).join(", ");
            match nodes.is_empty() {
                true => lines.push(format!("    {what}")),
                false => lines.push(format!("    {what} on {nodes}")),
            }
        }
    }
    lines
}

/// Groups items by a key, in the order each key first appears.
trait ChunkByReason<'a, T: 'a>: Iterator<Item = &'a T> + Sized {
    fn chunk_by_reason(self, key: impl Fn(&T) -> String) -> Vec<(String, Vec<&'a T>)> {
        let mut groups: Vec<(String, Vec<&'a T>)> = vec![];
        for item in self {
            let k = key(item);
            match groups.iter_mut().find(|(g, _)| *g == k) {
                Some((_, items)) => items.push(item),
                None => groups.push((k, vec![item])),
            }
        }
        groups
    }
}

impl<'a, T: 'a, I: Iterator<Item = &'a T>> ChunkByReason<'a, T> for I {}

#[cfg(test)]
mod tests {
    use super::*;

    fn failure(what: &str, node: Option<&str>, reason: &str) -> Failure {
        Failure {
            what: what.to_string(),
            node: node.map(str::to_string),
            reason: reason.to_string(),
        }
    }

    #[test]
    fn summary_groups_failures_with_the_same_reason() {
        let sudo = "failed to read the sudo password: not a terminal";
        let failures = vec![
            failure("daemonset skate/coredns", Some("slop"), sudo),
            failure(
                "pod test-move/db",
                None,
                "stays on flim: can't place it\n  slop: x",
            ),
            failure("daemonset skate/coredns", Some("slim"), sudo),
            failure("daemonset skate/nginx", Some("slop"), sudo),
        ];
        assert_eq!(
            summary(&failures),
            vec![
                format!("  {sudo} (3)"),
                "    daemonset skate/coredns on slop, slim".to_string(),
                "    daemonset skate/nginx on slop".to_string(),
                "  pod test-move/db: stays on flim: can't place it".to_string(),
            ]
        );
    }

    #[test]
    fn warnings_drop_blank_lines_and_the_warning_prefix() {
        assert_eq!(
            warnings("warning: dns cleanup failed: x\n\nfailed to stop p: y\n"),
            vec!["dns cleanup failed: x", "failed to stop p: y"]
        );
    }

    #[test]
    fn node_reasons_put_each_node_on_its_own_line() {
        let rejected = vec![
            RejectedNode {
                node_name: "a".to_string(),
                reason: "node is cordoned".to_string(),
            },
            RejectedNode {
                node_name: "b".to_string(),
                reason: "pod must run on node a".to_string(),
            },
        ];
        assert_eq!(
            node_reasons(&rejected),
            "\n  a: node is cordoned\n  b: pod must run on node a"
        );
        assert_eq!(hang("x\n  a: y", "  "), "x\n    a: y");
    }
}
