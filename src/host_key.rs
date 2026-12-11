//! Pinned SSH host keys (openspec change `pin-node-host-keys`).
//!
//! Each node's host key is stored in the cluster config as an OpenSSH public key line.
//! The CLI checks it on every connection, and passes it to a source node for a volume
//! move so the source checks the target too. A node without a pinned key is still
//! reached, with a warning, until `skate cluster pin-host-keys` pins it.
use russh::keys::{HashAlg, PublicKey};
use std::collections::HashSet;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

const FETCH_TIMEOUT: Duration = Duration::from_secs(5);

/// Parses a pinned key: `<type> <base64> [comment]`.
pub fn parse(line: &str) -> Result<PublicKey, String> {
    PublicKey::from_openssh(line.trim()).map_err(|e| format!("invalid host key {:?}: {}", line, e))
}

/// The form a key is pinned in: `<type> <base64>`, without a comment.
pub fn encode(key: &PublicKey) -> String {
    let mut key = key.clone();
    key.set_comment("");
    key.to_openssh()
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// `SHA256:...`, as `ssh` and `ssh-keygen -l` show it.
pub fn fingerprint(key: &PublicKey) -> String {
    key.fingerprint(HashAlg::Sha256).to_string()
}

/// The fingerprint of a pinned key line, or the line itself if it doesn't parse.
pub fn fingerprint_of(line: &str) -> String {
    parse(line)
        .map(|k| fingerprint(&k))
        .unwrap_or_else(|_| line.to_string())
}

/// Whether `presented` is the key `pinned` names. Comments don't count.
pub fn matches(pinned: &PublicKey, presented: &PublicKey) -> bool {
    pinned.key_data() == presented.key_data()
}

/// The base64 part of a pinned key line, as async-ssh2-tokio's `ServerCheckMethod::PublicKey`
/// wants it.
pub fn base64_part(line: &str) -> Result<String, String> {
    let key = parse(line)?;
    let encoded = encode(&key);
    encoded
        .split_whitespace()
        .nth(1)
        .map(str::to_string)
        .ok_or_else(|| format!("invalid host key {:?}", line))
}

/// Reads the host key `host:port` presents, without logging in.
pub async fn fetch(host: &str, port: u16) -> Result<PublicKey, String> {
    struct Capture(Arc<Mutex<Option<PublicKey>>>);

    impl russh::client::Handler for Capture {
        type Error = russh::Error;

        async fn check_server_key(&mut self, key: &PublicKey) -> Result<bool, Self::Error> {
            *self.0.lock().unwrap() = Some(key.clone());
            // Ends the handshake: the key is all that's needed.
            Ok(false)
        }
    }

    let seen = Arc::new(Mutex::new(None));
    let config = Arc::new(russh::client::Config::default());
    let result = tokio::time::timeout(
        FETCH_TIMEOUT,
        russh::client::connect(config, (host, port), Capture(seen.clone())),
    )
    .await;
    if let Some(key) = seen.lock().unwrap().take() {
        return Ok(key);
    }
    match result {
        Err(_) => Err(format!(
            "no answer from {}:{} within {}s",
            host,
            port,
            FETCH_TIMEOUT.as_secs()
        )),
        Ok(Err(e)) => Err(format!(
            "can't read the host key of {}:{}: {}",
            host, port, e
        )),
        Ok(Ok(_)) => Err(format!("{}:{} presented no host key", host, port)),
    }
}

/// What the user's `~/.ssh/known_hosts` says about a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KnownHosts {
    /// It lists this key for the host.
    Match,
    /// It lists a different key for the host.
    Changed,
    /// It doesn't list the host, or can't be read.
    Absent,
}

pub fn check_known_hosts(host: &str, port: u16, key: &PublicKey) -> KnownHosts {
    match russh::keys::check_known_hosts(host, port, key) {
        Ok(true) => KnownHosts::Match,
        Ok(false) => KnownHosts::Absent,
        Err(russh::keys::Error::KeyChanged { .. }) => KnownHosts::Changed,
        Err(_) => KnownHosts::Absent,
    }
}

/// How a key that isn't pinned yet may be accepted.
pub enum Trust<'a> {
    /// Only if its fingerprint is this one (`--host-key-fingerprint`).
    Fingerprint(&'a str),
    /// If known_hosts lists it; otherwise if `confirm` says so, after showing it.
    Ask(&'a dyn Fn(&str) -> bool),
}

/// Decides which key to pin for a node, given the key it presented.
///
/// - Already pinned and `replace` unset: the presented key must match.
/// - Pinned and `replace` set, or not pinned: the presented key is accepted if it
///   matches the expected fingerprint, or known_hosts lists it, or the user confirms it.
///   A known_hosts entry with a different key refuses it.
///
/// Returns the key line to store.
pub fn decide(
    node: &str,
    pinned: Option<&str>,
    replace: bool,
    presented: &PublicKey,
    known_hosts: KnownHosts,
    trust: Trust<'_>,
) -> Result<String, String> {
    let presented_fp = fingerprint(presented);
    if let Some(pinned) = pinned {
        let pinned_key = parse(pinned)?;
        if matches(&pinned_key, presented) {
            return Ok(encode(&pinned_key));
        }
        if !replace {
            return Err(changed_message(node, pinned, &presented_fp));
        }
    }
    match trust {
        Trust::Fingerprint(expected) => {
            if expected.trim() == presented_fp {
                Ok(encode(presented))
            } else {
                Err(format!(
                    "node {} presented host key {}, not the expected {}",
                    node,
                    presented_fp,
                    expected.trim()
                ))
            }
        }
        Trust::Ask(confirm) => match known_hosts {
            // A pin being replaced is always shown next to the new key and asked about,
            // even when known_hosts already lists the new key.
            KnownHosts::Match if pinned.is_none() => Ok(encode(presented)),
            KnownHosts::Changed => Err(format!(
                "node {} presented host key {}, but ~/.ssh/known_hosts lists a different key for it. \
                 Check the node's key (`ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub` on the node), \
                 or pass --host-key-fingerprint",
                node, presented_fp
            )),
            KnownHosts::Match | KnownHosts::Absent => {
                let prompt = match pinned {
                    Some(old) => format!(
                        "Node {} now presents host key {} (pinned: {}). Pin the new key?",
                        node,
                        presented_fp,
                        fingerprint_of(old)
                    ),
                    None => format!("Node {} presents host key {}. Pin it?", node, presented_fp),
                };
                if confirm(&prompt) {
                    Ok(encode(presented))
                } else {
                    Err(format!(
                        "host key {} of node {} not accepted",
                        presented_fp, node
                    ))
                }
            }
        },
    }
}

/// [`decide`] for a config node, looking it up in `~/.ssh/known_hosts` first.
pub fn decide_for(
    node: &crate::config::Node,
    pinned: Option<&str>,
    replace: bool,
    presented: &PublicKey,
    trust: Trust<'_>,
) -> Result<String, String> {
    let port = node.port.unwrap_or(22);
    let known = known_hosts_for_replace(
        check_known_hosts(&node.host, port, presented),
        pinned,
        replace,
        |k| check_known_hosts(&node.host, port, k),
    );
    decide(&node.name, pinned, replace, presented, known, trust)
}

/// After a reinstall known_hosts usually still lists the old key. When `replace` is set and
/// the key known_hosts lists is the pinned one being replaced, known_hosts says nothing about
/// the presented key, so it's treated as not listing the host. `lookup` checks a key against
/// known_hosts.
fn known_hosts_for_replace(
    known: KnownHosts,
    pinned: Option<&str>,
    replace: bool,
    lookup: impl Fn(&PublicKey) -> KnownHosts,
) -> KnownHosts {
    if known != KnownHosts::Changed || !replace {
        return known;
    }
    match pinned.map(parse) {
        Some(Ok(pinned_key)) if lookup(&pinned_key) == KnownHosts::Match => KnownHosts::Absent,
        _ => known,
    }
}

/// Asks on a terminal. Without one (scripts, CI) accepts, as `ssh -o
/// StrictHostKeyChecking=accept-new` does, and says so.
pub fn ask_or_accept(prompt: &str) -> bool {
    use std::io::IsTerminal;
    if std::io::stdin().is_terminal() {
        crate::drain::ask(prompt)
    } else {
        eprintln!(
            "{} No terminal to ask on, so pinning it; pass --host-key-fingerprint to check it instead.",
            prompt
                .trim_end_matches(" Pin it?")
                .trim_end_matches(" Pin the new key?")
        );
        true
    }
}

/// The error for a node whose key differs from the pinned one.
pub fn changed_message(node: &str, pinned: &str, presented_fp: &str) -> String {
    format!(
        "the SSH host key of node {} has changed: pinned {}, presented {}. \
         Someone may be intercepting the connection. If the node was reinstalled, \
         check its key and run `skate cluster pin-host-keys --node {} --replace`",
        node,
        fingerprint_of(pinned),
        presented_fp,
        node
    )
}

/// Warns, once per node per command, that a node has no pinned key.
pub fn warn_unpinned(node: &str) {
    static WARNED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let first = WARNED
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .insert(node.to_string());
    if first {
        eprintln!(
            "warning: node {} has no pinned SSH host key, so its identity isn't checked; \
             run `skate cluster pin-host-keys` to pin it",
            node
        );
    }
}

/// A fixed ed25519 public key per `seed`, for tests.
#[cfg(test)]
pub(crate) fn test_key(seed: u8) -> PublicKey {
    let private: russh::keys::PrivateKey =
        russh::keys::ssh_key::private::Ed25519Keypair::from_seed(&[seed; 32]).into();
    private.public_key().clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU8, Ordering};

    /// A new key each call.
    fn key() -> PublicKey {
        static SEED: AtomicU8 = AtomicU8::new(1);
        test_key(SEED.fetch_add(1, Ordering::Relaxed))
    }

    fn yes(_: &str) -> bool {
        true
    }

    fn no(_: &str) -> bool {
        false
    }

    #[test]
    fn encode_parses_back_without_a_comment() {
        let mut k = key();
        k.set_comment("root@node");
        let line = encode(&k);
        assert!(line.starts_with("ssh-ed25519 "), "{line}");
        assert_eq!(line.split_whitespace().count(), 2, "{line}");
        assert!(matches(&parse(&line).unwrap(), &k));
        assert_eq!(
            base64_part(&line).unwrap(),
            line.split_whitespace().nth(1).unwrap()
        );
    }

    #[test]
    fn pinned_key_that_matches_is_kept() {
        let k = key();
        let pinned = encode(&k);
        let got = decide(
            "n1",
            Some(&pinned),
            false,
            &k,
            KnownHosts::Absent,
            Trust::Ask(&no),
        );
        assert_eq!(got, Ok(pinned));
    }

    #[test]
    fn changed_key_is_refused_without_replace() {
        let pinned = encode(&key());
        let err = decide(
            "n1",
            Some(&pinned),
            false,
            &key(),
            KnownHosts::Match,
            Trust::Ask(&yes),
        )
        .unwrap_err();
        assert!(
            err.contains("has changed") && err.contains("--replace"),
            "{err}"
        );
    }

    #[test]
    fn changed_key_is_replaced_when_confirmed() {
        let new = key();
        let got = decide(
            "n1",
            Some(&encode(&key())),
            true,
            &new,
            KnownHosts::Absent,
            Trust::Ask(&yes),
        );
        assert_eq!(got, Ok(encode(&new)));
    }

    #[test]
    fn replacing_a_pin_asks_even_when_known_hosts_lists_the_new_key() {
        let old = encode(&key());
        let new = key();
        let asked = std::cell::RefCell::new(String::new());
        let confirm = |p: &str| -> bool {
            *asked.borrow_mut() = p.to_string();
            true
        };
        let got = decide(
            "n1",
            Some(&old),
            true,
            &new,
            KnownHosts::Match,
            Trust::Ask(&confirm),
        );
        assert_eq!(got, Ok(encode(&new)));
        let prompt = asked.borrow();
        assert!(
            prompt.contains(&fingerprint(&new)) && prompt.contains(&fingerprint_of(&old)),
            "{prompt}"
        );
    }

    #[test]
    fn replace_is_not_blocked_by_known_hosts_listing_the_old_pinned_key() {
        let old = key();
        let new = key();
        let known_hosts = std::env::temp_dir().join(format!(
            "skate-known-hosts-{}-{}",
            std::process::id(),
            fingerprint(&new).replace(['/', '+', ':'], "_")
        ));
        std::fs::write(&known_hosts, format!("10.9.8.7 {}\n", encode(&old))).unwrap();
        // The same lookup decide_for makes, pointed at a file instead of ~/.ssh.
        let lookup = |k: &PublicKey| match russh::keys::check_known_hosts_path(
            "10.9.8.7",
            22,
            k,
            &known_hosts,
        ) {
            Ok(true) => KnownHosts::Match,
            Ok(false) => KnownHosts::Absent,
            Err(russh::keys::Error::KeyChanged { .. }) => KnownHosts::Changed,
            Err(_) => KnownHosts::Absent,
        };
        assert_eq!(lookup(&new), KnownHosts::Changed);
        assert_eq!(
            known_hosts_for_replace(lookup(&new), Some(&encode(&old)), true, lookup),
            KnownHosts::Absent
        );
        // A third key in known_hosts still refuses.
        let other = key();
        let lookup_other = |k: &PublicKey| {
            if matches(k, &other) {
                KnownHosts::Match
            } else {
                KnownHosts::Changed
            }
        };
        assert_eq!(
            known_hosts_for_replace(KnownHosts::Changed, Some(&encode(&old)), true, lookup_other),
            KnownHosts::Changed
        );
        // Without --replace nothing changes.
        assert_eq!(
            known_hosts_for_replace(lookup(&new), Some(&encode(&old)), false, lookup),
            KnownHosts::Changed
        );
        let _ = std::fs::remove_file(&known_hosts);
    }

    #[test]
    fn unpinned_key_listed_in_known_hosts_is_accepted_without_asking() {
        let k = key();
        let ask = |_: &str| -> bool { panic!("should not ask") };
        let got = decide("n1", None, false, &k, KnownHosts::Match, Trust::Ask(&ask));
        assert_eq!(got, Ok(encode(&k)));
    }

    #[test]
    fn unpinned_key_contradicting_known_hosts_is_refused() {
        let err = decide(
            "n1",
            None,
            false,
            &key(),
            KnownHosts::Changed,
            Trust::Ask(&yes),
        )
        .unwrap_err();
        assert!(err.contains("known_hosts"), "{err}");
    }

    #[test]
    fn unpinned_key_is_asked_about_and_can_be_declined() {
        let err = decide(
            "n1",
            None,
            false,
            &key(),
            KnownHosts::Absent,
            Trust::Ask(&no),
        )
        .unwrap_err();
        assert!(err.contains("not accepted"), "{err}");
    }

    #[test]
    fn expected_fingerprint_must_match() {
        let k = key();
        let fp = fingerprint(&k);
        assert_eq!(
            decide(
                "n1",
                None,
                false,
                &k,
                KnownHosts::Changed,
                Trust::Fingerprint(&fp)
            ),
            Ok(encode(&k))
        );
        let err = decide(
            "n1",
            None,
            false,
            &key(),
            KnownHosts::Absent,
            Trust::Fingerprint(&fp),
        )
        .unwrap_err();
        assert!(err.contains("not the expected"), "{err}");
    }

    #[tokio::test]
    async fn fetch_reports_an_unreachable_host() {
        // Port 1 on localhost: nothing listens there.
        let err = fetch("127.0.0.1", 1).await.unwrap_err();
        assert!(err.contains("127.0.0.1:1"), "{err}");
    }
}
