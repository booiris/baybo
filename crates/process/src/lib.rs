use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Output};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};

pub mod host_tool;

pub use host_tool::{
    BUN_BINARY_ENV, HOME_INSTALL_DIRS, HostTool, NODE_BINARY_ENV, is_executable, lookup_on_path,
};

pub const PROCESS_TOKEN_ENV: &str = "BAYBO_PROCESS_TOKEN";

static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

tokio::task_local! {
    static CURRENT_SCOPE: ProcessScope;
}

/// Observe just the managed groups spawned by one execution, including the
/// interval between dropping a child (which signals it) and actual exit.
#[derive(Clone, Default)]
pub struct ProcessScope(Arc<Mutex<BTreeSet<i32>>>);

impl ProcessScope {
    /// Capture before spawning a task. Tokio task locals do not propagate.
    pub fn inherit<F: Future>(future: F) -> impl Future<Output = F::Output> {
        let scope = CURRENT_SCOPE.try_with(Clone::clone).ok();
        async move {
            match scope {
                Some(scope) => scope.run(future).await,
                None => future.await,
            }
        }
    }

    pub async fn run<F: Future>(self, future: F) -> F::Output {
        CURRENT_SCOPE.scope(self, future).await
    }

    /// Final only after all producers in this scope have exited.
    pub fn exited(&self) -> bool {
        let mut groups = self.0.lock();
        groups.retain(|pgid| group_alive(*pgid));
        groups.is_empty()
    }
}

#[derive(Debug)]
pub struct ProcessManagerConfig {
    pub ledger_dir: Option<PathBuf>,
}

#[derive(Debug)]
pub struct ProcessManager {
    ledger_dir: Option<PathBuf>,
    prior: PriorProcesses,
    tracked: Mutex<BTreeMap<i32, TrackedProcess>>,
}

#[derive(Debug, Default)]
struct PriorProcesses {
    incomplete: bool,
    signalled: Vec<(i32, String)>,
}

#[derive(Debug)]
struct TrackedProcess {
    label: String,
    token: String,
}

#[derive(Serialize, Deserialize)]
struct PersistedProcess {
    pgid: i32,
    label: String,
    token: String,
}

impl ProcessManager {
    pub fn from_config(config: ProcessManagerConfig) -> Arc<Self> {
        let mut prior = PriorProcesses::default();
        let ledger_dir = config.ledger_dir.and_then(|dir| {
            if let Err(error) = std::fs::create_dir_all(&dir) {
                tracing::warn!(
                    %error,
                    path = %dir.display(),
                    "failed to initialize process crash ledger; crash recovery is disabled"
                );
                return None;
            }
            prior = recover_ledger(&dir, group_has_token);
            let reaped = prior.signalled.len();
            if reaped > 0 {
                tracing::warn!(reaped, path = %dir.display(), "reaped process groups from a prior runtime");
            }
            Some(dir)
        });
        Arc::new(Self {
            ledger_dir,
            prior,
            tracked: Mutex::new(BTreeMap::new()),
        })
    }

    /// Check only the groups found at boot. A new scan of the ledger would
    /// also include legitimate children of the current process.
    pub async fn prior_processes_exited(&self) -> bool {
        if self.ledger_dir.is_none() || self.prior.incomplete {
            return false;
        }
        if self.prior.signalled.is_empty() {
            return true;
        }
        let groups = self.prior.signalled.clone();
        tokio::task::spawn_blocking(move || {
            groups
                .iter()
                .all(|(pgid, token)| matches!(group_has_token(*pgid, token), Ok(false)))
        })
        .await
        .unwrap_or(false)
    }

    pub fn transient() -> Arc<Self> {
        Self::from_config(ProcessManagerConfig { ledger_dir: None })
    }

    pub fn spawn(
        self: &Arc<Self>,
        command: &mut Command,
        label: impl Into<String>,
    ) -> io::Result<ManagedChild> {
        let label = label.into();
        let token = next_token();
        command
            .env(PROCESS_TOKEN_ENV, &token)
            .process_group(0)
            .kill_on_drop(true);
        let mut child = command.spawn()?;
        let Some(pid) = child.id() else {
            let _ = child.start_kill();
            return Err(io::Error::other("spawned child has no process id"));
        };
        let pgid = pid as i32;
        let _ = CURRENT_SCOPE.try_with(|scope| scope.0.lock().insert(pgid));
        self.register(pgid, &label, &token);
        Ok(ManagedChild {
            child: Some(child),
            registration: Registration {
                manager: Arc::clone(self),
                pgid,
                armed: true,
            },
        })
    }

    pub fn tracked_len(&self) -> usize {
        self.tracked.lock().len()
    }

    pub fn kill_all_now(&self) {
        for pgid in self.snapshot_groups() {
            signal_group(pgid, libc::SIGKILL);
        }
    }

    pub async fn shutdown_all(&self, grace: Duration) {
        let groups = self.snapshot_groups();
        for pgid in &groups {
            signal_group(*pgid, libc::SIGTERM);
        }
        let deadline = tokio::time::Instant::now() + grace;
        loop {
            let alive: Vec<i32> = groups
                .iter()
                .copied()
                .filter(|pgid| group_alive(*pgid))
                .collect();
            if alive.is_empty() {
                return;
            }
            if tokio::time::Instant::now() >= deadline {
                for pgid in alive {
                    signal_group(pgid, libc::SIGKILL);
                }
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn register(&self, pgid: i32, label: &str, token: &str) {
        self.tracked.lock().insert(
            pgid,
            TrackedProcess {
                label: label.to_string(),
                token: token.to_string(),
            },
        );
        let Some(dir) = self.ledger_dir.as_deref() else {
            return;
        };
        let record = PersistedProcess {
            pgid,
            label: label.to_string(),
            token: token.to_string(),
        };
        let path = ledger_path(dir, token);
        match serde_json::to_vec(&record) {
            Ok(json) => {
                if let Err(error) = std::fs::write(&path, json) {
                    tracing::warn!(
                        %error,
                        path = %path.display(),
                        "failed to write process crash ledger entry"
                    );
                }
            }
            Err(error) => tracing::warn!(
                %error,
                "failed to serialize process crash ledger entry"
            ),
        }
    }

    fn unregister(&self, pgid: i32) {
        let removed = self.tracked.lock().remove(&pgid);
        if let (Some(dir), Some(record)) = (self.ledger_dir.as_deref(), removed) {
            let path = ledger_path(dir, &record.token);
            if let Err(error) = std::fs::remove_file(&path)
                && error.kind() != io::ErrorKind::NotFound
            {
                tracing::warn!(
                    %error,
                    path = %path.display(),
                    "failed to remove process crash ledger entry"
                );
            }
            tracing::debug!(pgid, label = %record.label, "process group released");
        }
    }

    fn snapshot_groups(&self) -> Vec<i32> {
        self.tracked.lock().keys().copied().collect()
    }
}

pub struct ManagedChild {
    child: Option<Child>,
    registration: Registration,
}

impl ManagedChild {
    pub fn id(&self) -> Option<u32> {
        self.child.as_ref().and_then(Child::id)
    }

    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child.as_mut()?.stdin.take()
    }

    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.as_mut()?.stdout.take()
    }

    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child.as_mut()?.stderr.take()
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        let status = match self.child.as_mut() {
            Some(child) => child.try_wait()?,
            None => return Err(io::Error::other("child already consumed")),
        };
        if status.is_some() {
            self.finish();
        }
        Ok(status)
    }

    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        let result = match self.child.as_mut() {
            Some(child) => child.wait().await,
            None => Err(io::Error::other("child already consumed")),
        };
        self.finish();
        result
    }

    pub async fn wait_with_output(mut self) -> io::Result<Output> {
        let Some(child) = self.child.take() else {
            return Err(io::Error::other("child already consumed"));
        };
        let result = child.wait_with_output().await;
        self.finish();
        result
    }

    pub fn start_kill(&mut self) -> io::Result<()> {
        signal_group(self.registration.pgid, libc::SIGKILL);
        match self.child.as_mut() {
            Some(child) => child.start_kill(),
            None => Ok(()),
        }
    }

    pub async fn shutdown(&mut self, grace: Duration) -> io::Result<ExitStatus> {
        signal_group(self.registration.pgid, libc::SIGTERM);
        let wait = async {
            match self.child.as_mut() {
                Some(child) => child.wait().await,
                None => Err(io::Error::other("child already consumed")),
            }
        };
        let result = match tokio::time::timeout(grace, wait).await {
            Ok(result) => result,
            Err(_) => {
                signal_group(self.registration.pgid, libc::SIGKILL);
                match self.child.as_mut() {
                    Some(child) => child.wait().await,
                    None => Err(io::Error::other("child already consumed")),
                }
            }
        };
        self.finish();
        result
    }

    fn finish(&mut self) {
        if self.registration.armed {
            signal_group(self.registration.pgid, libc::SIGKILL);
            self.registration.disarm();
        }
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        if self.registration.armed {
            signal_group(self.registration.pgid, libc::SIGKILL);
            if let Some(child) = self.child.as_mut() {
                let _ = child.start_kill();
            }
            self.registration.disarm();
        }
    }
}

struct Registration {
    manager: Arc<ProcessManager>,
    pgid: i32,
    armed: bool,
}

impl Registration {
    fn disarm(&mut self) {
        if self.armed {
            self.manager.unregister(self.pgid);
            self.armed = false;
        }
    }
}

fn next_token() -> String {
    let sequence = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("bp-{}-{sequence}-{nanos}", std::process::id())
}

fn ledger_path(dir: &Path, token: &str) -> PathBuf {
    dir.join(format!("{token}.json"))
}

fn signal_group(pgid: i32, signal: i32) {
    unsafe {
        libc::kill(-pgid, signal);
    }
}

fn group_alive(pgid: i32) -> bool {
    let result = unsafe { libc::kill(-pgid, 0) };
    result == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

fn recover_ledger(dir: &Path, identify: impl Fn(i32, &str) -> io::Result<bool>) -> PriorProcesses {
    let mut prior = PriorProcesses::default();
    let Ok(entries) = std::fs::read_dir(dir) else {
        prior.incomplete = true;
        return prior;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            prior.incomplete = true;
            continue;
        };
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let Some(record) = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<PersistedProcess>(&bytes).ok())
            .filter(|record| record.pgid > 0 && !record.token.is_empty())
        else {
            prior.incomplete = true;
            tracing::warn!("unreadable process crash ledger entry");
            continue;
        };
        match identify(record.pgid, &record.token) {
            Ok(true) => {
                signal_group(record.pgid, libc::SIGKILL);
                prior.signalled.push((record.pgid, record.token));
            }
            Ok(false) => {
                let _ = std::fs::remove_file(path);
            }
            Err(error) => {
                prior.incomplete = true;
                tracing::warn!(pgid = record.pgid, %error, "prior process identity unconfirmed");
            }
        }
    }
    prior
}

fn group_has_token(pgid: i32, token: &str) -> io::Result<bool> {
    let gone = || unsafe { libc::kill(-pgid, 0) } == -1
        && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
    if gone() {
        return Ok(false);
    }
    let needle = format!("{PROCESS_TOKEN_ENV}={token}");
    let result = check_group_members(pgid, process_ids()?, |pid| {
        match has_token(pid, &needle) {
            // A dead leader can remain in the group until its parent reaps it.
            Err(_) if is_zombie(pid) => Ok(false),
            other => other,
        }
    });
    if result.is_err() && gone() {
        return Ok(false);
    }
    result
}

fn check_group_members(
    pgid: i32,
    pids: Vec<i32>,
    inspect: impl Fn(i32) -> io::Result<bool>,
) -> io::Result<bool> {
    // One positive match proves ownership. A negative needs a complete scan.
    let mut inspected = false;
    let mut failure = None;
    for pid in pids {
        let group = unsafe { libc::getpgid(pid) };
        if group < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ESRCH) {
                failure = Some(error);
            }
        } else if group == pgid {
            match inspect(pid) {
                Ok(true) => return Ok(true),
                Ok(false) => inspected = true,
                Err(error) => failure = Some(error),
            }
        }
    }
    match failure {
        Some(error) => Err(error),
        None if inspected => Ok(false),
        None => Err(io::Error::other("no visible process group members")),
    }
}

#[cfg(target_os = "linux")]
fn process_ids() -> io::Result<Vec<i32>> {
    let mut pids = Vec::new();
    for entry in std::fs::read_dir("/proc")? {
        if let Some(pid) = entry?.file_name().to_str().and_then(|s| s.parse().ok()) {
            pids.push(pid);
        }
    }
    Ok(pids)
}

#[cfg(target_os = "linux")]
fn is_zombie(pid: i32) -> bool {
    std::fs::read(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        stat.rsplit(|byte| *byte == b')')
            .next()
            .is_some_and(|fields| fields.starts_with(b" Z "))
    })
}

#[cfg(target_os = "linux")]
fn has_token(pid: i32, needle: &str) -> io::Result<bool> {
    let env = std::fs::read(format!("/proc/{pid}/environ"))?;
    Ok(env
        .split(|byte| *byte == 0)
        .any(|item| item == needle.as_bytes()))
}

#[cfg(target_os = "macos")]
fn process_ids() -> io::Result<Vec<i32>> {
    const PROC_ALL_PIDS: u32 = 1;
    let bytes = unsafe { libc::proc_listpids(PROC_ALL_PIDS, 0, std::ptr::null_mut(), 0) };
    if bytes <= 0 {
        return Err(io::Error::last_os_error());
    }
    let mut pids = vec![0_i32; bytes as usize / std::mem::size_of::<i32>() + 32];
    let capacity = (pids.len() * std::mem::size_of::<i32>()) as i32;
    let read = unsafe { libc::proc_listpids(PROC_ALL_PIDS, 0, pids.as_mut_ptr().cast(), capacity) };
    if read <= 0 || read >= capacity {
        return Err(io::Error::other("incomplete process enumeration"));
    }
    let count = read as usize / std::mem::size_of::<i32>();
    pids.truncate(count);
    pids.retain(|pid| *pid > 0);
    Ok(pids)
}

#[cfg(target_os = "macos")]
fn is_zombie(pid: i32) -> bool {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = size_of::<libc::proc_bsdinfo>() as i32;
    unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        ) == size
            && info.assume_init().pbi_status == libc::SZOMB
    }
}

#[cfg(target_os = "macos")]
fn has_token(pid: i32, needle: &str) -> io::Result<bool> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut size = 0_usize;
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as u32,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    } != 0
        || size < std::mem::size_of::<i32>()
    {
        return Err(io::Error::other("process environment unavailable"));
    }
    let mut buffer = vec![0_u8; size];
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as u32,
            buffer.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    buffer.truncate(size);
    let truncated = || io::Error::other("truncated process arguments");
    let (count, data) = buffer.split_first_chunk::<4>().ok_or_else(truncated)?;
    let argc = usize::try_from(i32::from_ne_bytes(*count)).map_err(|_| truncated())?;
    let path_end = data.iter().position(|b| *b == 0).ok_or_else(truncated)?;
    let data = &data[path_end..];
    let start = data.iter().position(|b| *b != 0).ok_or_else(truncated)?;
    let mut fields = data[start..].split(|byte| *byte == 0);
    for _ in 0..argc {
        fields.next().ok_or_else(truncated)?;
    }
    Ok(fields.any(|field| field == needle.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn wait_for_pid_file(path: &Path) -> i32 {
        for _ in 0..100 {
            if let Ok(raw) = tokio::fs::read_to_string(path).await
                && let Ok(pid) = raw.trim().parse()
            {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("pid file was not written: {}", path.display());
    }

    async fn wait_until_gone(pid: i32) -> bool {
        for _ in 0..100 {
            if unsafe { libc::kill(pid, 0) } != 0 {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }

    #[tokio::test]
    async fn dropping_child_kills_its_process_tree() {
        let temp = tempfile::tempdir().expect("tempdir");
        let pid_file = temp.path().join("grandchild.pid");
        let manager = ProcessManager::transient();
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg(format!("sleep 30 & echo $! > {}; wait", pid_file.display()));
        let child = manager.spawn(&mut command, "drop-tree").expect("spawn");
        let grandchild = wait_for_pid_file(&pid_file).await;
        drop(child);
        if !wait_until_gone(grandchild).await {
            unsafe { libc::kill(grandchild, libc::SIGKILL) };
            panic!("grandchild {grandchild} survived managed-child drop");
        }
        assert_eq!(manager.tracked_len(), 0);
    }

    #[tokio::test]
    async fn clean_wait_kills_unclaimed_descendants() {
        let temp = tempfile::tempdir().expect("tempdir");
        let pid_file = temp.path().join("grandchild.pid");
        let manager = ProcessManager::transient();
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg(format!("sleep 30 & echo $! > {}", pid_file.display()));
        let mut child = manager.spawn(&mut command, "wait-tree").expect("spawn");
        let grandchild = wait_for_pid_file(&pid_file).await;
        child.wait().await.expect("wait");
        if !wait_until_gone(grandchild).await {
            unsafe { libc::kill(grandchild, libc::SIGKILL) };
            panic!("grandchild {grandchild} survived managed-child wait");
        }
        assert_eq!(manager.tracked_len(), 0);
    }

    #[tokio::test]
    async fn process_scope_waits_only_for_its_own_groups() {
        let manager = ProcessManager::transient();
        let mut unrelated = manager
            .spawn(Command::new("sleep").arg("30"), "unrelated")
            .unwrap();
        let scope = ProcessScope::default();
        let mut child = scope
            .clone()
            .run(async move {
                tokio::spawn(ProcessScope::inherit(async move {
                    manager
                        .spawn(Command::new("sleep").arg("30"), "worker")
                        .unwrap()
                }))
                .await
                .unwrap()
            })
            .await;
        assert!(!scope.exited());
        child.shutdown(Duration::from_secs(1)).await.unwrap();
        assert!(scope.exited());
        unrelated.shutdown(Duration::from_secs(1)).await.unwrap();
    }

    #[tokio::test]
    async fn next_manager_reaps_crash_ledger() {
        let temp = tempfile::tempdir().expect("tempdir");
        let ledger = temp.path().join("ledger");
        let pid_file = temp.path().join("grandchild.pid");
        let manager = ProcessManager::from_config(ProcessManagerConfig {
            ledger_dir: Some(ledger.clone()),
        });
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg(format!("sleep 30 & echo $! > {}; wait", pid_file.display()));
        let child = manager.spawn(&mut command, "ledger-tree").expect("spawn");
        let grandchild = wait_for_pid_file(&pid_file).await;
        std::mem::forget(child);

        let next = ProcessManager::from_config(ProcessManagerConfig {
            ledger_dir: Some(ledger),
        });
        if !wait_until_gone(grandchild).await {
            manager.kill_all_now();
            panic!("grandchild {grandchild} survived crash-ledger reap");
        }
        assert!(next.prior_processes_exited().await);
    }

    #[tokio::test]
    async fn unreadable_live_member_preserves_a_valid_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let record = PersistedProcess {
            pgid: unsafe { libc::getpgrp() },
            label: "test".into(),
            token: next_token(),
        };
        let path = ledger_path(dir.path(), &record.token);
        std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        let pid = std::process::id() as i32;
        let prior = recover_ledger(dir.path(), |pgid, _| {
            check_group_members(pgid, vec![pid], |_| {
                Err(io::ErrorKind::PermissionDenied.into())
            })
        });
        assert!(prior.incomplete);
        assert!(prior.signalled.is_empty());
        assert!(path.exists());
        assert!(check_group_members(record.pgid, vec![], |_| Ok(false)).is_err());
        let manager = ProcessManager {
            prior,
            ledger_dir: Some(dir.path().to_owned()),
            tracked: Mutex::default(),
        };
        assert!(!manager.prior_processes_exited().await);
        let retry = recover_ledger(dir.path(), |_, _| Ok(false));
        assert!(!retry.incomplete);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn unreadable_prior_execution_cannot_confirm_exit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("broken.json");
        std::fs::write(&path, b"{").unwrap();
        let manager = ProcessManager::from_config(ProcessManagerConfig {
            ledger_dir: Some(dir.path().to_owned()),
        });
        assert!(!manager.prior_processes_exited().await);
        assert!(path.exists());
    }

    #[test]
    fn configured_manager_creates_ledger_directory_at_construction() {
        let temp = tempfile::tempdir().expect("tempdir");
        let ledger = temp.path().join("nested").join("ledger");

        let manager = ProcessManager::from_config(ProcessManagerConfig {
            ledger_dir: Some(ledger.clone()),
        });

        assert!(ledger.is_dir());
        assert_eq!(manager.ledger_dir.as_deref(), Some(ledger.as_path()));
    }

    #[test]
    fn configured_manager_disables_ledger_when_directory_creation_fails() {
        let temp = tempfile::tempdir().expect("tempdir");
        let file = temp.path().join("not-a-directory");
        std::fs::write(&file, b"occupied").expect("write blocking file");

        let manager = ProcessManager::from_config(ProcessManagerConfig {
            ledger_dir: Some(file.join("ledger")),
        });

        assert!(manager.ledger_dir.is_none());
    }
}
