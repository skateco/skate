//! The CLI's part in a volume move's login (openspec change `add-movable-storage-class`,
//! design D5).
//!
//! The source node logs in to the target's deploy user itself, but the deploy private
//! key stays on the CLI host: the source's gateway relays the login's one sign request
//! over the CLI's deploy session to the source, and a [`MoveSigner`] answers it with the
//! deploy key, from its key file or the user's ssh-agent.
//!
//! What this checks: it signs at most once per move; only a request naming the move's
//! target; only an SSH public-key login for the target's deploy user, with a key it
//! offered. What it can't check: which host the login is really for. The data signed
//! carries the SSH session id, which the CLI can't tie to a host, so a compromised source
//! could use the one signature to log in to another node as the deploy user, for one
//! session (design D5, "trust the source's declared target").
use crate::gateway_session::SignAnswer;
use crate::skatelet::protocol::{SignReply, SignRequest};
use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use russh::keys::agent::client::AgentClient;
use russh::keys::ssh_key::private::KeypairData;
use russh::keys::ssh_key::{HashAlg, PrivateKey, PublicKey, Signature};
use std::path::PathBuf;

/// Where the deploy key is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeployKeySource {
    /// A private key file, as `key` or `default_key` in the cluster config.
    File(PathBuf),
    /// The user's ssh-agent: at `SSH_AUTH_SOCK`, or at this socket.
    Agent(Option<PathBuf>),
}

impl DeployKeySource {
    /// The source for a node's configured deploy `key`: its file, else the ssh-agent, as
    /// the CLI's own deploy connections use.
    pub fn for_key(key: Option<&str>) -> Self {
        match key.map(str::trim).filter(|k| !k.is_empty()) {
            Some(k) => DeployKeySource::File(PathBuf::from(shellexpand::tilde(k).as_ref())),
            None => DeployKeySource::Agent(None),
        }
    }

    async fn agent(
        socket: &Option<PathBuf>,
    ) -> Result<AgentClient<tokio::net::UnixStream>, String> {
        let client = match socket {
            Some(path) => AgentClient::connect_uds(path).await,
            None => AgentClient::connect_env().await,
        };
        client.map_err(|e| format!("can't reach ssh-agent: {}", e))
    }

    fn load(path: &PathBuf) -> Result<PrivateKey, String> {
        russh::keys::load_secret_key(path, None)
            .map_err(|e| format!("can't load deploy key {}: {}", path.display(), e))
    }

    /// The public keys a login may use: the key file's, or every ssh-agent identity.
    pub async fn public_keys(&self) -> Result<Vec<PublicKey>, String> {
        match self {
            DeployKeySource::File(path) => Ok(vec![Self::load(path)?.public_key().clone()]),
            DeployKeySource::Agent(socket) => {
                let keys = Self::agent(socket)
                    .await?
                    .request_identities()
                    .await
                    .map_err(|e| format!("can't list ssh-agent keys: {}", e))?;
                if keys.is_empty() {
                    return Err("ssh-agent has no keys".to_string());
                }
                Ok(keys)
            }
        }
    }

    async fn sign(
        &self,
        key: &PublicKey,
        hash_alg: Option<HashAlg>,
        data: &[u8],
    ) -> Result<Signature, String> {
        match self {
            DeployKeySource::File(path) => {
                let private = Self::load(path)?;
                if private.public_key().key_data() != key.key_data() {
                    return Err("the request is for another key".to_string());
                }
                use russh::keys::signature::Signer;
                match private.key_data() {
                    KeypairData::Rsa(kp) => (kp, hash_alg).try_sign(data),
                    kd => kd.try_sign(data),
                }
                .map_err(|e| format!("signing failed: {}", e))
            }
            DeployKeySource::Agent(socket) => Self::agent(socket)
                .await?
                .sign_request_signature(key, hash_alg, data)
                .await
                .map_err(|e| format!("ssh-agent didn't sign: {}", e)),
        }
    }
}

/// Signs one move's login: once, for `target`'s deploy `user`, with the deploy key.
pub struct MoveSigner {
    target: String,
    user: String,
    source: DeployKeySource,
    offered: Vec<PublicKey>,
    used: bool,
}

impl MoveSigner {
    /// A signer for a move to node `target`, whose deploy user is `user`. Loads the
    /// public keys to offer, so a missing key or agent fails before the move starts.
    pub async fn new(target: &str, user: &str, source: DeployKeySource) -> Result<Self, String> {
        let offered = source.public_keys().await?;
        Ok(MoveSigner {
            target: target.to_string(),
            user: user.to_string(),
            source,
            offered,
            used: false,
        })
    }

    /// The keys to offer, in OpenSSH format.
    pub fn public_keys(&self) -> Vec<String> {
        self.offered
            .iter()
            .filter_map(|k| k.to_openssh().ok())
            .collect()
    }

    /// Checks `req` and signs it. Returns the SSH signature blob.
    pub async fn sign(&mut self, req: &SignRequest) -> Result<Vec<u8>, String> {
        if self.used {
            return Err(format!(
                "already signed the login for the move to node {}; a move gets one signature",
                self.target
            ));
        }
        if req.target != self.target {
            return Err(format!(
                "the request is for node {}, but the move goes to node {}",
                req.target, self.target
            ));
        }
        let key = PublicKey::from_openssh(&req.key)
            .map_err(|e| format!("invalid key in the request: {}", e))?;
        if !self.offered.iter().any(|k| k.key_data() == key.key_data()) {
            return Err("the request is for a key that wasn't offered".to_string());
        }
        let hash_alg = match req.hash_alg.as_deref() {
            None => None,
            Some(h) => Some(HashAlg::new(h).map_err(|e| format!("invalid hash {:?}: {}", h, e))?),
        };
        let data = BASE64
            .decode(&req.data)
            .map_err(|e| format!("invalid data in the request: {}", e))?;
        check_userauth(&data, &self.user, &key)?;
        // a refused or failed signature still uses up the move's one signature
        self.used = true;
        let sig = self.source.sign(&key, hash_alg, &data).await?;
        Ok(encode_signature(&sig))
    }
}

#[async_trait]
impl SignAnswer for MoveSigner {
    async fn answer(&mut self, request: SignRequest) -> SignReply {
        match self.sign(&request).await {
            Ok(sig) => SignReply {
                signature: Some(BASE64.encode(sig)),
                error: None,
            },
            Err(e) => SignReply {
                signature: None,
                error: Some(e),
            },
        }
    }
}

/// The SSH wire form of a signature: string algorithm, string signature.
fn encode_signature(sig: &Signature) -> Vec<u8> {
    let mut out = vec![];
    put_string(&mut out, sig.algorithm().as_str().as_bytes());
    put_string(&mut out, sig.as_bytes());
    out
}

fn put_string(out: &mut Vec<u8>, s: &[u8]) {
    out.extend(&(s.len() as u32).to_be_bytes());
    out.extend(s);
}

fn take_string<'a>(data: &mut &'a [u8]) -> Option<&'a [u8]> {
    if data.len() < 4 {
        return None;
    }
    let len = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
    let rest = &data[4..];
    if rest.len() < len {
        return None;
    }
    let (s, rest) = rest.split_at(len);
    *data = rest;
    Some(s)
}

/// SSH_MSG_USERAUTH_REQUEST
const USERAUTH_REQUEST: u8 = 50;

/// Checks `data` is what an SSH public-key login signs (RFC 4252 section 7): a session
/// id, then a userauth request for `user`, service `ssh-connection`, method `publickey`,
/// with a signature, for `key`. Refuses anything else, so a node can't get other data
/// signed with the deploy key.
fn check_userauth(data: &[u8], user: &str, key: &PublicKey) -> Result<(), String> {
    let bad = |what: &str| Err(format!("the data to sign isn't an SSH login: {}", what));
    let mut d = data;
    match take_string(&mut d) {
        Some(id) if !id.is_empty() => {}
        _ => return bad("no session id"),
    }
    if d.first() != Some(&USERAUTH_REQUEST) {
        return bad("not a userauth request");
    }
    d = &d[1..];
    let Some(u) = take_string(&mut d) else {
        return bad("no user");
    };
    if u != user.as_bytes() {
        return Err(format!(
            "the login is for user {:?}, not the deploy user {:?}",
            String::from_utf8_lossy(u),
            user
        ));
    }
    if take_string(&mut d) != Some(b"ssh-connection") {
        return bad("not for ssh-connection");
    }
    if take_string(&mut d) != Some(b"publickey") {
        return bad("not a public-key login");
    }
    if d.first() != Some(&1) {
        return bad("no signature flag");
    }
    d = &d[1..];
    if take_string(&mut d).is_none() {
        return bad("no algorithm");
    }
    let blob = key
        .to_bytes()
        .map_err(|e| format!("can't encode the key: {}", e))?;
    if take_string(&mut d) != Some(&blob[..]) {
        return bad("for another key");
    }
    if !d.is_empty() {
        return bad("trailing data");
    }
    Ok(())
}

/// Keys and sign requests for tests.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use crate::test_helpers::tempdir::TempDir;
    use russh::keys::ssh_key::LineEnding;

    pub(crate) fn new_key(seed: u8) -> PrivateKey {
        russh::keys::ssh_key::private::Ed25519Keypair::from_seed(&[seed; 32]).into()
    }

    pub(crate) fn key_file(dir: &TempDir, key: &PrivateKey) -> DeployKeySource {
        let path = dir.path().join("deploy");
        std::fs::write(&path, key.to_openssh(LineEnding::LF).unwrap().as_bytes()).unwrap();
        DeployKeySource::File(path)
    }

    pub(crate) fn userauth(user: &str, key: &PublicKey) -> Vec<u8> {
        let mut d = vec![];
        put_string(&mut d, b"session-id-from-the-key-exchange");
        d.push(USERAUTH_REQUEST);
        put_string(&mut d, user.as_bytes());
        put_string(&mut d, b"ssh-connection");
        put_string(&mut d, b"publickey");
        d.push(1);
        put_string(&mut d, key.algorithm().as_str().as_bytes());
        put_string(&mut d, &key.to_bytes().unwrap());
        d
    }

    pub(crate) fn request(target: &str, user: &str, key: &PublicKey) -> SignRequest {
        SignRequest {
            target: target.into(),
            key: key.to_openssh().unwrap(),
            hash_alg: None,
            data: BASE64.encode(userauth(user, key)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use crate::test_helpers::tempdir::TempDir;
    use russh::keys::signature::Verifier;
    use russh::keys::ssh_key::Algorithm;

    fn verify(key: &PublicKey, data: &[u8], blob: &[u8]) {
        let mut b = blob;
        let alg = take_string(&mut b).unwrap();
        let sig = take_string(&mut b).unwrap();
        assert!(b.is_empty());
        let sig = Signature::new(
            Algorithm::new(std::str::from_utf8(alg).unwrap()).unwrap(),
            sig.to_vec(),
        )
        .unwrap();
        Verifier::verify(key, data, &sig).unwrap();
    }

    #[tokio::test]
    async fn signs_one_login_for_the_target_with_the_key_file() {
        let dir = TempDir::new();
        let key = new_key(1);
        let mut signer = MoveSigner::new("slim", "skate-deploy", key_file(&dir, &key))
            .await
            .unwrap();
        assert_eq!(
            signer.public_keys(),
            [key.public_key().to_openssh().unwrap()]
        );
        let req = request("slim", "skate-deploy", key.public_key());
        let blob = signer.sign(&req).await.unwrap();
        verify(key.public_key(), &BASE64.decode(&req.data).unwrap(), &blob);
    }

    #[tokio::test]
    async fn refuses_a_second_request() {
        let dir = TempDir::new();
        let key = new_key(1);
        let mut signer = MoveSigner::new("slim", "skate-deploy", key_file(&dir, &key))
            .await
            .unwrap();
        let req = request("slim", "skate-deploy", key.public_key());
        signer.sign(&req).await.unwrap();
        let reply = signer.answer(req).await;
        assert!(reply.signature.is_none());
        assert!(reply.error.unwrap().contains("one signature"));
    }

    #[tokio::test]
    async fn refuses_another_target_user_key_or_data() {
        let dir = TempDir::new();
        let key = new_key(1);
        let other = new_key(2);
        let source = key_file(&dir, &key);
        let refused = |req: SignRequest, expect: &'static str| {
            let source = source.clone();
            async move {
                let mut signer = MoveSigner::new("slim", "skate-deploy", source)
                    .await
                    .unwrap();
                let e = signer.sign(&req).await.unwrap_err();
                assert!(e.contains(expect), "{e}");
            }
        };
        refused(
            request("flim", "skate-deploy", key.public_key()),
            "is for node flim, but the move goes to node slim",
        )
        .await;
        refused(request("slim", "root", key.public_key()), "user \"root\"").await;
        refused(
            request("slim", "skate-deploy", other.public_key()),
            "wasn't offered",
        )
        .await;
        let mut arbitrary = request("slim", "skate-deploy", key.public_key());
        arbitrary.data = BASE64.encode(b"some other protocol's challenge");
        refused(arbitrary, "isn't an SSH login").await;
    }

    #[tokio::test]
    async fn signs_with_an_agent_backed_key() {
        // a short path: socket paths are limited to about 100 bytes
        let socket = PathBuf::from(format!("/tmp/skate-agent-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&socket);
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let incoming = futures::stream::unfold(listener, |l| async move {
            let accepted = l.accept().await.map(|(s, _)| s);
            Some((accepted, l))
        });
        tokio::spawn(russh::keys::agent::server::serve(Box::pin(incoming), ()));
        let key = new_key(1);
        AgentClient::connect_uds(&socket)
            .await
            .unwrap()
            .add_identity(&key, &[])
            .await
            .unwrap();

        let source = DeployKeySource::Agent(Some(socket.clone()));
        let mut signer = MoveSigner::new("slim", "skate-deploy", source)
            .await
            .unwrap();
        let req = request("slim", "skate-deploy", key.public_key());
        let blob = signer.sign(&req).await.unwrap();
        verify(key.public_key(), &BASE64.decode(&req.data).unwrap(), &blob);
        assert!(signer.sign(&req).await.is_err());
        let _ = std::fs::remove_file(&socket);
    }

    #[test]
    fn the_key_source_follows_the_node_config() {
        assert_eq!(DeployKeySource::for_key(None), DeployKeySource::Agent(None));
        assert_eq!(
            DeployKeySource::for_key(Some(" ")),
            DeployKeySource::Agent(None)
        );
        assert_eq!(
            DeployKeySource::for_key(Some("/k/deploy")),
            DeployKeySource::File("/k/deploy".into())
        );
    }
}
