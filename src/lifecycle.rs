use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::Context;
use crate::compose::containers::snapshot_services;
use crate::compose::{self, StartOptions};
use crate::daemon::ipc::{self, DaemonMessage, Notifier, ServiceHealth, ServiceState};
use crate::db::Project;
use crate::error::{Error, Result};
use crate::term::Loader;

const LOCK_POLL_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LifecycleOperation {
    Start,
    Stop,
    Restart,
}

impl LifecycleOperation {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Restart => "restart",
        }
    }

    pub fn active_state(self) -> &'static str {
        match self {
            Self::Start => "starting",
            Self::Stop => "stopping",
            Self::Restart => "restarting",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "start" => Some(Self::Start),
            "stop" => Some(Self::Stop),
            "restart" => Some(Self::Restart),
            _ => None,
        }
    }
}

fn lock_path(project_id: i64) -> PathBuf {
    let socket = ipc::socket_path();
    let base = socket.parent().map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/tmp"));
    base.join("locks").join(format!("project-{project_id}.lock"))
}

fn try_flock(fd: libc::c_int, operation: libc::c_int) -> Result<bool> {
    // SAFETY: `fd` is a valid open file descriptor and `flock` has no pointer arguments.
    let rc = unsafe { libc::flock(fd, operation) };
    if rc == 0 {
        return Ok(true);
    }
    let error = std::io::Error::last_os_error();
    if error.kind() == ErrorKind::WouldBlock {
        return Ok(false);
    }
    Err(error.into())
}

fn write_operation(file: &mut File, operation: LifecycleOperation) -> Result<()> {
    let bytes = operation.as_str().as_bytes();
    file.seek(SeekFrom::Start(0))?;
    file.write_all(bytes)?;
    file.set_len(bytes.len() as u64)?;
    file.flush()?;
    Ok(())
}

/// Exclusive per-project advisory lock held for the lifetime of a lifecycle operation.
pub struct ProjectLock {
    _file: File,
}

impl ProjectLock {
    pub async fn acquire(ctx: &Context, project: &Project, operation: LifecycleOperation) -> Result<Self> {
        let path = lock_path(project.id);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = OpenOptions::new().create(true).truncate(false).read(true).write(true).open(&path)?;
        let fd = file.as_raw_fd();

        if !try_flock(fd, libc::LOCK_EX | libc::LOCK_NB)? {
            let label = match active_operation(project.id) {
                Some(active) => format!("Waiting for {} on {}", active.active_state(), project.name),
                None => format!("Waiting for active operation on {}", project.name),
            };
            let loader = Loader::start(label, !ctx.verbose);
            loop {
                tokio::select! {
                    () = ctx.cancel.cancelled() => {
                        loader.stop();
                        return Err(Error::failure("Interrupted"));
                    }
                    () = tokio::time::sleep(LOCK_POLL_INTERVAL) => {}
                }
                if try_flock(fd, libc::LOCK_EX | libc::LOCK_NB)? {
                    loader.stop();
                    break;
                }
            }
        }

        write_operation(&mut file, operation)?;
        Ok(Self { _file: file })
    }
}

/// Returns the lifecycle operation currently running for `project_id`, if any.
pub fn active_operation(project_id: i64) -> Option<LifecycleOperation> {
    let mut file = File::open(lock_path(project_id)).ok()?;
    let fd = file.as_raw_fd();
    if try_flock(fd, libc::LOCK_SH | libc::LOCK_NB).ok()? {
        let _ = try_flock(fd, libc::LOCK_UN);
        return None;
    }
    let mut content = String::new();
    file.read_to_string(&mut content).ok()?;
    LifecycleOperation::parse(&content)
}

#[derive(Debug, Clone)]
pub struct LifecycleRequest {
    pub operation: LifecycleOperation,
    pub start: StartOptions,
    /// Extra `podman-compose down` arguments for `stop`.
    pub down_args: Vec<String>,
}

/// Runs a start/stop/restart and reports its begin, end state or abort to the daemon.
pub async fn run(ctx: &Context, project: &Project, request: &LifecycleRequest, notifier: &mut Notifier) -> Result<()> {
    let operation = request.operation;
    let _lock = ProjectLock::acquire(ctx, project, operation).await?;
    let stop_state = if operation == LifecycleOperation::Stop && notifier.is_active() {
        snapshot(project).await.1
    } else {
        Vec::new()
    };

    notifier.send(DaemonMessage::Begin { project_id: project.id, project: project.name.clone(), operation }).await;
    let result = match operation {
        LifecycleOperation::Start => compose::start(ctx, project, &request.start).await,
        LifecycleOperation::Restart => compose::restart(ctx, project, &request.start).await,
        LifecycleOperation::Stop => compose::stop(ctx, project, &request.down_args, request.start.detached).await,
    };

    match result {
        Ok(()) => {
            if notifier.is_active() {
                let (health, state) = if operation == LifecycleOperation::Stop {
                    (Vec::new(), stop_state)
                } else {
                    snapshot(project).await
                };
                let message = DaemonMessage::End {
                    project_id: project.id,
                    project: project.name.clone(),
                    operation,
                    health,
                    state,
                };
                notifier.send(message).await;
            }
            Ok(())
        }
        Err(error) => {
            notifier
                .send(DaemonMessage::Abort { project_id: project.id, project: project.name.clone(), operation })
                .await;
            Err(error)
        }
    }
}

/// Current per-service health and state of a project.
pub async fn snapshot(project: &Project) -> (Vec<ServiceHealth>, Vec<ServiceState>) {
    let containers = compose::project_containers(project).await.unwrap_or_default();
    let services = snapshot_services(&containers);
    let health = services
        .iter()
        .filter_map(|service| Some(ServiceHealth { service: service.service.clone(), status: service.health? }))
        .collect();
    let state =
        services.into_iter().map(|service| ServiceState { service: service.service, status: service.status }).collect();
    (health, state)
}
