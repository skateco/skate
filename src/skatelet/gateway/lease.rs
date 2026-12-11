//! The gateway's `lease` operation, and the per-object lock a compare-and-set apply
//! holds (openspec change `cluster-write-lease`, design D1 and D5).
//!
//! The lease is an exclusive `flock` on `<var>/write-lease` held by the session's own
//! process: the kernel drops it whenever that process exits, so a client that crashes or
//! loses its connection never leaves the cluster locked.
use crate::skatelet::gateway_io::FrameSink;
use crate::skatelet::protocol::{LEASE_EVENT, LeaseAnswer, LeaseHolder, Response};
use crate::supported_resources::SupportedResources;
use fs2::FileExt;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

/// File under the var path whose lock is the node's write lease; it holds the holder.
pub(crate) const LEASE_FILE: &str = "write-lease";
/// Directory under the var path holding one lock file per object applied with `expect`.
pub(crate) const OBJECT_LOCK_DIR: &str = "locks";
/// Longest command a lease request may name.
const MAX_COMMAND: usize = 256;

pub(crate) struct Lease {
    /// Set from the session's hello, which the relay binds to the deploy key.
    pub deployer: String,
    pub command: String,
}

impl Lease {
    pub(crate) fn prepare(command: String) -> Result<Lease, String> {
        if command.is_empty()
            || command.len() > MAX_COMMAND
            || command.chars().any(char::is_control)
        {
            return Err(format!("invalid lease command {:?}", command));
        }
        Ok(Lease {
            deployer: String::new(),
            command,
        })
    }

    /// Takes the lease, or reports its holder and fails. Once granted, holds it until
    /// `input` ends, fails, or (on the gateway socket) is idle past the read timeout.
    pub(crate) fn run(
        &self,
        var_path: &Path,
        input: &mut dyn Read,
        sink: &FrameSink,
    ) -> Result<(), String> {
        let path = var_path.join(LEASE_FILE);
        let mut file = open_lock_file(&path)?;
        if let Err(e) = file.try_lock_exclusive() {
            if e.kind() != fs2::lock_contended_error().kind() {
                return Err(format!("failed to lock {}: {}", path.display(), e));
            }
            let holder = read_holder(&mut file);
            answer(sink, false, holder.clone())?;
            return Err(match holder {
                Some(h) => format!("the cluster write lease is held by {}", h),
                None => "the cluster write lease is held".to_string(),
            });
        }
        let holder = LeaseHolder {
            deployer: self.deployer.clone(),
            command: self.command.clone(),
            since: chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false),
        };
        write_holder(&mut file, Some(&holder))
            .map_err(|e| format!("failed to record the lease holder: {}", e))?;
        answer(sink, true, None)?;

        // heartbeats are read and dropped; the lease lasts as long as they keep coming
        let mut buf = [0u8; 64];
        loop {
            match input.read(&mut buf) {
                Ok(0) => break,
                Ok(_) => continue,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        let _ = write_holder(&mut file, None);
        let _ = FileExt::unlock(&file);
        Ok(())
    }
}

fn open_lock_file(path: &Path) -> Result<File, String> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .open(path)
        .map_err(|e| format!("failed to open {}: {}", path.display(), e))
}

fn read_holder(file: &mut File) -> Option<LeaseHolder> {
    let mut contents = String::new();
    file.seek(SeekFrom::Start(0)).ok()?;
    file.read_to_string(&mut contents).ok()?;
    serde_json::from_str(&contents).ok()
}

fn write_holder(file: &mut File, holder: Option<&LeaseHolder>) -> std::io::Result<()> {
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    if let Some(h) = holder {
        file.write_all(&serde_json::to_vec(h)?)?;
    }
    file.sync_data()
}

fn answer(sink: &FrameSink, granted: bool, holder: Option<LeaseHolder>) -> Result<(), String> {
    let answer = LeaseAnswer { granted, holder };
    sink.send(&Response::Event {
        data: serde_json::json!({ LEASE_EVENT: answer }),
    })
    .map_err(|e| e.to_string())
}

/// Locks `resource` on this node until the returned file is dropped, so checking its copy
/// and applying it happen with no other compare-and-set apply of it in between. Names are
/// validated DNS labels, so they're safe in a file name.
pub(crate) fn lock_object(var_path: &Path, resource: &SupportedResources) -> Result<File, String> {
    let dir = var_path.join(OBJECT_LOCK_DIR);
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("failed to create {}: {}", dir.display(), e))?;
    let name = resource.name();
    let path = dir.join(format!("{}.{}.{}", resource, name.namespace, name.name).to_lowercase());
    let file = open_lock_file(&path)?;
    file.lock_exclusive()
        .map_err(|e| format!("failed to lock {}: {}", path.display(), e))?;
    Ok(file)
}
