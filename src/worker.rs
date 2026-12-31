use crate::{api::App, client::Client, config::Capability, model::*};
use anyhow::{Context, Result, bail};
use std::{
    collections::VecDeque,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::Semaphore,
    task::JoinSet,
};

pub async fn run(app: App) -> Result<()> {
    let global = Arc::new(Semaphore::new(app.config.slots));
    let local = Client::local(&app.config)?;
    let mut workers = JoinSet::new();
    for capability in &app.config.capabilities {
        for slot in 0..capability.slots {
            workers.spawn(worker_loop(
                app.clone(),
                capability.clone(),
                global.clone(),
                local.clone(),
                slot,
            ));
        }
    }
    while let Some(result) = workers.join_next().await {
        if let Err(error) = result {
            app.shutdown.cancel();
            while workers.join_next().await.is_some() {}
            return Err(error.into());
        }
    }
    Ok(())
}
async fn worker_loop(
    app: App,
    cap: Capability,
    global: Arc<Semaphore>,
    local: Client,
    mut next: usize,
) {
    loop {
        let permit = tokio::select! {
            _ = app.shutdown.cancelled() => return,
            permit = global.clone().acquire_owned() => match permit { Ok(p) => p, Err(_) => return },
        };
        let mut origins = vec![local.clone()];
        origins.extend(app.peer_clients());
        let origin = &origins[next % origins.len()];
        next += 1;
        if !(if origin.node_id == app.config.node_id {
            app.permissions
                .snapshot()
                .policy
                .allows_capability(&cap.name)
        } else {
            app.origin_identity(&origin.node_id)
                .is_some_and(|id| app.permissions.allows(&id, &cap.name))
        }) {
            drop(permit);
            tokio::select! {_=app.shutdown.cancelled()=>return,_=tokio::time::sleep(Duration::from_millis(200))=>{}}
            continue;
        }
        let claim_gate = tokio::select! {
            _ = app.shutdown.cancelled() => return,
            gate = app.admission.claims.lock() => gate,
        };
        let readiness = app.admission.readiness(
            &app.config.admission,
            app.inventory
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref(),
            &cap,
            None,
            now(),
        );
        let disk = app.disk_readiness();
        if !disk.accepting || (app.config.admission.guard_all && !readiness.accepting) {
            drop(claim_gate);
            drop(permit);
            tokio::select! {_=app.shutdown.cancelled()=>return,_=tokio::time::sleep(Duration::from_millis(200))=>{}}
            continue;
        }
        let offer = readiness.offer.filter(|_| readiness.accepting);
        let claim = tokio::select! {
            _ = app.shutdown.cancelled() => return,
            result = claim_from(origin, &app.config.node_id, &cap.name, cap.kind == CapabilityKind::Agent, offer, disk) => result,
        };
        let reservation = match &claim {
            Ok(Some(claim)) => Some(
                app.admission.reserve(
                    &claim.task.id,
                    cap.resources.max(
                        claim
                            .task
                            .request
                            .requirements
                            .as_ref()
                            .map_or(Default::default(), |r| r.estimate()),
                    ),
                ),
            ),
            _ => None,
        };
        drop(claim_gate);
        match claim {
            Ok(Some(claim)) => {
                // Validate a peer's response before using its identifiers as filesystem paths.
                if uuid::Uuid::parse_str(&claim.task.id).is_err()
                    || claim.task.origin_node != origin.node_id
                    || claim.task.request.capability != cap.name
                    || (claim.task.request.agent_only && cap.kind != CapabilityKind::Agent)
                    || claim.task.worker_node.as_deref() != Some(&app.config.node_id)
                    || claim.task.status != Status::Running
                    || claim.task.request.validate().is_err()
                    || !(6..=300).contains(&claim.lease_secs)
                {
                    tracing::warn!(node=%origin.node_id, "invalid claim response");
                    continue;
                }
                let _awake = app.power.task();
                {
                    let mut activity = app.activity.lock().unwrap_or_else(|e| e.into_inner());
                    *activity.entry(cap.name.clone()).or_default() += 1;
                }
                tracing::info!(task=%claim.task.id, origin=%origin.node_id, capability=%cap.name, "task started");
                if cap.kind == CapabilityKind::Agent {
                    crate::inventory::started(
                        &app.managed_agents,
                        &claim.task.id,
                        &origin.node_id,
                        &cap.name,
                        cap.harness.as_deref(),
                        cap.model.as_deref(),
                    );
                }
                let outcome =
                    if let Some(reason) = app.execution_denial(origin, &claim.task, &cap.name) {
                        Outcome::error(Status::Interrupted, format!("execution denied: {reason}"))
                    } else {
                        execute(&app, &cap, origin, &claim).await
                    };
                if cap.kind == CapabilityKind::Agent {
                    crate::inventory::finished(&app.managed_agents, &claim.task.id, outcome.status);
                }
                let committed = report(&app, origin, &claim, outcome).await;
                if cap.kind == CapabilityKind::Agent
                    && let Some(status) = committed
                {
                    crate::inventory::finished(&app.managed_agents, &claim.task.id, status);
                }
                {
                    let mut activity = app.activity.lock().unwrap_or_else(|e| e.into_inner());
                    *activity.entry(cap.name.clone()).or_default() -= 1;
                }
            }
            Ok(None) => {}
            Err(_) => {
                tracing::debug!(node=%origin.node_id, "origin unavailable");
            }
        }
        drop(reservation);
        drop(permit);
        tokio::select! { _ = app.shutdown.cancelled() => return, _ = tokio::time::sleep(Duration::from_millis(200)) => {} }
    }
}
async fn claim_from(
    origin: &Client,
    worker: &str,
    capability: &str,
    agent_profile: bool,
    offer: Option<crate::resources::Offer>,
    disk: crate::resources::DiskReadiness,
) -> Result<Option<Claim>> {
    let info: NodeInfo = origin.get("/v1/node").await?;
    if info.node_id != origin.node_id || info.protocol != 1 {
        bail!("peer identity or protocol mismatch");
    }
    origin
        .post(
            "/v1/claim",
            &ClaimRequest {
                // Old origins reject unknown claim fields. Upgraded workers
                // still enforce disk locally while serving an old origin.
                disk: info.disk.is_some().then_some(disk),
                offer: if info.resource_admission_version == Some(1) {
                    offer
                } else {
                    None
                },
                agent_profile,
                worker_node: worker.into(),
                capability: capability.into(),
            },
        )
        .await
}
async fn report(app: &App, origin: &Client, claim: &Claim, outcome: Outcome) -> Option<Status> {
    let status = outcome.status;
    let completion = Completion {
        lease_token: claim.lease_token.clone(),
        outcome,
    };
    let path = format!("/v1/tasks/{}/complete", claim.task.id);
    // Completion is idempotent under the same lease; never create a new task here.
    // The lease cannot outlive this window, so later attempts could not succeed.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(claim.lease_secs);
    for attempt in 1.. {
        match origin.post::<Task>(&path, &completion).await {
            Ok(_) => {
                tracing::info!(task=%claim.task.id, ?status, "task reported");
                return Some(status);
            }
            Err(error) => {
                tracing::warn!(task=%claim.task.id, origin=%origin.node_id, attempt,
                    ?status, failure=%crate::client::failure_kind(&error),
                    exit_code=completion.outcome.exit_code,
                    stdout_bytes=completion.outcome.stdout.len(),
                    stderr_bytes=completion.outcome.stderr.len(),
                    "completion request failed; task will not be replayed");
                let expired = tokio::time::Instant::now() >= deadline;
                if attempt >= 3
                    && (expired || app.shutdown.is_cancelled() || !crate::client::transient(&error))
                {
                    break;
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(if attempt < 3 { 200 } else { 1000 })).await;
    }
    tracing::warn!(task=%claim.task.id, "completion unacknowledged; inspect origin before resubmitting");
    origin
        .get::<Task>(&format!("/v1/tasks/{}", claim.task.id))
        .await
        .ok()
        .filter(|task| task.status.terminal())
        .map(|task| task.status)
}
async fn execute(app: &App, cap: &Capability, origin: &Client, claim: &Claim) -> Outcome {
    let confirmed = tokio::time::Instant::now();
    // Renew before starting: a delayed claim response must not start an expired task.
    let renewal = LeaseRequest {
        lease_token: claim.lease_token.clone(),
    };
    let renew_path = format!("/v1/tasks/{}/renew", claim.task.id);
    if let Err(error) = origin.post::<Task>(&renew_path, &renewal).await {
        let failure = crate::client::failure_kind(&error);
        tracing::warn!(task=%claim.task.id, origin=%origin.node_id, %failure,
            "initial lease confirmation failed; no process started");
        return Outcome::error(
            Status::Interrupted,
            format!("could not confirm lease before execution: {failure}"),
        );
    }
    if let Some(reason) = app.disk_readiness().fresh_reason(now()) {
        return Outcome::error(
            Status::Interrupted,
            format!(
                "{reason}: data/work filesystem reserve unavailable before workspace creation; no process started"
            ),
        );
    }
    let workspace = app
        .config
        .data_dir
        .join("work")
        .join(&origin.node_id)
        .join(&claim.task.id);
    if let Err(e) = crate::config::private_dir(&workspace) {
        return Outcome::error(Status::Failed, format!("workspace creation failed: {e}"));
    }
    let outcome = run_command(
        app,
        cap,
        claim,
        origin,
        &renew_path,
        &renewal,
        &workspace,
        confirmed,
    )
    .await;
    if let Err(error) = tokio::fs::remove_dir_all(&workspace).await {
        tracing::warn!(%error, task=%claim.task.id, "workspace cleanup failed");
    }
    outcome
}
#[allow(clippy::too_many_arguments)]
async fn run_command(
    app: &App,
    cap: &Capability,
    claim: &Claim,
    origin: &Client,
    renew_path: &str,
    renewal: &LeaseRequest,
    workspace: &std::path::Path,
    // When the last successful renewal was sent; the origin's lease starts later.
    mut confirmed: tokio::time::Instant,
) -> Outcome {
    let executable = match std::env::current_exe() {
        Ok(path) => path,
        Err(error) => {
            return Outcome::error(
                Status::Failed,
                format!("locate execution guardian: {error}"),
            );
        }
    };
    let mut command = Command::new(executable);
    command
        .arg("guard")
        .arg("--parent")
        .arg(std::process::id().to_string())
        .arg("--timeout")
        .arg(
            claim
                .task
                .request
                .timeout_secs
                .min(cap.max_timeout_secs)
                .to_string(),
        )
        .arg("--program")
        .arg(&cap.program)
        .arg("--")
        .args(&cap.args)
        .current_dir(workspace)
        .env_clear()
        .envs(&cap.env)
        .env("CITTA_TASK_ID", &claim.task.id)
        .env("CITTA_ORIGIN_NODE", &origin.node_id)
        .env("CITTA_WORKER_NODE", &app.config.node_id)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(false);
    #[cfg(unix)]
    command.process_group(0);
    if let Some(reason) = app.execution_denial(origin, &claim.task, &cap.name) {
        return Outcome::error(Status::Interrupted, format!("execution denied: {reason}"));
    }
    if app.config.admission.guard_all || claim.task.request.requirements.is_some() {
        let readiness = app.admission.readiness(
            &app.config.admission,
            app.inventory
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref(),
            cap,
            Some(&claim.task.id),
            now(),
        );
        let allowed =
            readiness.accepting
                && readiness.offer.as_ref().is_some_and(|offer| {
                    claim.task.request.requirements.as_ref().is_none_or(|req| {
                        offer.fits(req, &app.config.node_id, &origin.node_id, now())
                    })
                });
        if !allowed {
            return Outcome::error(
                Status::Interrupted,
                "resource capacity changed before execution; no process started",
            );
        }
    }
    if let Some(reason) = app.disk_readiness().fresh_reason(now()) {
        return Outcome::error(
            Status::Interrupted,
            format!(
                "{reason}: data/work filesystem reserve unavailable before execution; no process started"
            ),
        );
    }
    let identity = app
        .execution_identity(origin, &claim.task)
        .unwrap_or_default();
    let (mut child, authorization) = match app
        .permissions
        .launch(&identity, &cap.name, || command.spawn().map_err(Into::into))
    {
        Ok(child) => child,
        Err(e) => return Outcome::error(Status::Failed, format!("spawn failed: {e}")),
    };
    let process_group = ProcessGroup(child.id());
    let mut stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let input = serde_json::to_vec(&claim.task.request.input).expect("JSON input");
    let timeout = Duration::from_secs(claim.task.request.timeout_secs.min(cap.max_timeout_secs));
    // Agent stderr is a diagnostic transcript, not the final response. Keep
    // draining it so verbose tools cannot terminate an otherwise valid task.
    // The shared tail survives dropping the execution future on interruption.
    let agent_stderr = (cap.kind == CapabilityKind::Agent)
        .then(|| Arc::new(Mutex::new(DiagnosticTail::default())));
    let mut outcome = {
        let execution = async {
            let write = async {
                stdin.write_all(&input).await?;
                stdin.write_all(b"\n").await?;
                stdin.shutdown().await?;
                drop(stdin);
                Ok::<_, anyhow::Error>(())
            };
            let diagnostics = async {
                if let Some(tail) = &agent_stderr {
                    drain_diagnostics(stderr, tail).await?;
                    Ok(String::new())
                } else {
                    read_bounded(stderr).await
                }
            };
            let wait = async { child.wait().await.context("wait for worker") };
            let (_, stdout, stderr, status) =
                tokio::try_join!(write, read_bounded(stdout), diagnostics, wait)?;
            Ok::<_, anyhow::Error>(Outcome {
                status: if status.success() {
                    Status::Succeeded
                } else {
                    Status::Failed
                },
                stdout,
                stderr,
                exit_code: status.code(),
                error: if status.success() {
                    None
                } else {
                    Some("worker exited unsuccessfully".into())
                },
            })
        };
        tokio::pin!(execution);
        let deadline = tokio::time::sleep(timeout);
        tokio::pin!(deadline);
        let mut heartbeat =
            tokio::time::interval(Duration::from_secs((claim.lease_secs / 3).clamp(1, 3)));
        heartbeat.tick().await;
        // Stop with a third of the lease left, before the origin can declare it lost.
        let tolerance = Duration::from_millis(claim.lease_secs * 1000 * 2 / 3);
        let mut interrupted = false;
        loop {
            tokio::select! {
                biased;
                _ = authorization.revoked() => break Outcome::error(Status::Interrupted,"device permissions revoked during execution"),
                _ = app.shutdown.cancelled() => break Outcome::error(Status::Interrupted, "worker daemon is shutting down"),
                _ = &mut deadline => break Outcome::error(Status::Failed, "execution timeout exceeded"),
                result = &mut execution => break result.unwrap_or_else(|e| Outcome::error(Status::Failed, e.to_string())),
                _ = heartbeat.tick() => {
                    if let Some(reason) = app.execution_denial(origin,&claim.task,&cap.name) {
                        tracing::warn!(task=%claim.task.id, origin=%origin.node_id, %reason,
                            "execution authorization lost; terminating task process group");
                        break Outcome::error(Status::Interrupted,format!("execution authorization lost: {reason}"));
                    }
                    // Ride out a brief failure while the lease is certainly still ours,
                    // then fail closed. Never execute through a partition.
                    let sent = tokio::time::Instant::now();
                    let (failure, retry) = tokio::select! {
                        _ = app.shutdown.cancelled() => (Some("worker_shutdown".to_owned()), false),
                        _ = &mut deadline => (Some("execution_deadline".to_owned()), false),
                        result = tokio::time::timeout_at(confirmed + tolerance, origin.post::<Task>(renew_path, renewal)) => match result {
                            Ok(Ok(_)) => (None, false),
                            Ok(Err(e)) => (Some(crate::client::failure_kind(&e)), crate::client::transient(&e)),
                            Err(_) => (Some("timeout".to_owned()), false),
                        },
                    };
                    if failure.is_none() {
                        confirmed = sent;
                        if interrupted {
                            interrupted = false;
                            tracing::info!(task=%claim.task.id, origin=%origin.node_id, "lease renewal recovered; task continued");
                        }
                    }
                    if let Some(failure) = &failure
                        && retry
                        && confirmed.elapsed() < tolerance
                    {
                        if !interrupted {
                            tracing::warn!(task=%claim.task.id, origin=%origin.node_id, %failure,
                                "lease renewal failed; retrying while the lease is valid");
                        }
                        interrupted = true;
                        heartbeat.reset_after(Duration::from_millis(500));
                        continue;
                    }
                    if let Some(failure) = failure {
                        tracing::warn!(task=%claim.task.id, origin=%origin.node_id, %failure,
                            "lease renewal stopped; terminating task process group");
                        break Outcome::error(Status::Interrupted, format!("lease renewal stopped: {failure}"));
                    }
                }
            }
        }
    };
    drop(process_group);
    if tokio::time::timeout(Duration::from_secs(2), child.wait())
        .await
        .is_err()
    {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
    if let Some(tail) = agent_stderr {
        outcome.stderr = tail.lock().unwrap_or_else(|e| e.into_inner()).render();
    }
    outcome
}

#[derive(Default)]
struct DiagnosticTail {
    bytes: VecDeque<u8>,
    observed: u64,
}
impl DiagnosticTail {
    fn append(&mut self, bytes: &[u8]) {
        self.observed = self.observed.saturating_add(bytes.len() as u64);
        if bytes.len() >= MAX_OUTPUT {
            self.bytes.clear();
            self.bytes.extend(&bytes[bytes.len() - MAX_OUTPUT..]);
        } else {
            let discard = (self.bytes.len() + bytes.len()).saturating_sub(MAX_OUTPUT);
            self.bytes.drain(..discard);
            self.bytes.extend(bytes);
        }
    }

    fn render(&self) -> String {
        let bytes: Vec<_> = self.bytes.iter().copied().collect();
        // Diagnostics may contain split or invalid UTF-8. Replacement characters
        // can expand the encoding, so bound the rendered text as well as storage.
        let text = String::from_utf8_lossy(&bytes);
        if self.observed <= MAX_OUTPUT as u64 && text.len() <= MAX_OUTPUT {
            return text.into_owned();
        }
        let mut start = text.len().saturating_sub(MAX_OUTPUT - 256);
        while !text.is_char_boundary(start) {
            start += 1;
        }
        let retained = &text[start..];
        format!(
            "[Citta agent stderr truncated: {} raw bytes observed; retaining {} UTF-8 bytes]\n{}",
            self.observed,
            retained.len(),
            retained
        )
    }
}

async fn drain_diagnostics(
    mut reader: impl AsyncRead + Unpin,
    tail: &Mutex<DiagnosticTail>,
) -> Result<()> {
    let mut buffer = [0u8; 8192];
    loop {
        let size = reader.read(&mut buffer).await?;
        if size == 0 {
            return Ok(());
        }
        tail.lock()
            .unwrap_or_else(|e| e.into_inner())
            .append(&buffer[..size]);
    }
}

async fn read_bounded(mut reader: impl AsyncRead + Unpin) -> Result<String> {
    let mut output = Vec::new();
    let mut buffer = [0u8; 8192];
    loop {
        let size = reader.read(&mut buffer).await?;
        if size == 0 {
            break;
        }
        if output.len() + size > MAX_OUTPUT {
            bail!("worker output exceeds 256 KiB per stream");
        }
        output.extend_from_slice(&buffer[..size]);
    }
    String::from_utf8(output).context("worker output must be UTF-8")
}
struct ProcessGroup(Option<u32>);
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.0 {
            // Ask the guardian to terminate and reap its separate job group.
            // The guardian also watches parent death and the wall-time deadline.
            unsafe {
                libc::kill(-(pid as i32), libc::SIGTERM);
            }
        }
    }
}

/// A small execution guardian survives daemon death long enough to terminate its
/// job process group. It receives no mesh credentials. Children must not escape
/// the group; arbitrary/untrusted programs require an OS sandbox or container.
static GUARD_STOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
extern "C" fn stop_guard(_: libc::c_int) {
    GUARD_STOP.store(true, std::sync::atomic::Ordering::Relaxed);
}

pub fn guard(parent: u32, timeout: u64, program: &std::path::Path, args: &[String]) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        anyhow::ensure!(
            unsafe { libc::getpgrp() == libc::getpid() },
            "guardian must lead its own process group"
        );
        // The handler only sets a lock-free atomic. Child exec resets caught signal
        // handlers. Install before spawning so cancellation cannot orphan a job.
        unsafe {
            libc::signal(libc::SIGTERM, stop_guard as *const () as libc::sighandler_t);
        }
        if unsafe { libc::getppid() } != parent as i32 {
            bail!("daemon exited before execution");
        }
        let mut child = std::process::Command::new(program)
            .args(args)
            .process_group(0)
            .spawn()
            .context("spawn capability")?;
        let group = JobGroup(child.id());
        let deadline = std::time::Instant::now() + Duration::from_secs(timeout);
        let code = loop {
            if GUARD_STOP.load(std::sync::atomic::Ordering::Relaxed)
                || unsafe { libc::getppid() } != parent as i32
                || std::time::Instant::now() >= deadline
            {
                break 125;
            }
            if let Some(status) = child.try_wait()? {
                break status.code().unwrap_or(1);
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        // Terminate remaining descendants even when the direct child succeeded.
        drop(group);
        let _ = child.wait();
        std::process::exit(code);
    }
    #[cfg(not(unix))]
    bail!("execution guardian requires Unix")
}
struct JobGroup(u32);
impl Drop for JobGroup {
    fn drop(&mut self) {
        #[cfg(unix)]
        unsafe {
            libc::kill(-(self.0 as i32), libc::SIGKILL);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn agent_diagnostics_are_drained_and_keep_the_last_bytes() {
        let mut source = vec![b'x'; MAX_OUTPUT * 3];
        source.extend_from_slice(b"last diagnostic\n");
        let tail = Mutex::new(DiagnosticTail::default());
        drain_diagnostics(source.as_slice(), &tail).await.unwrap();
        let tail = tail.lock().unwrap();
        assert_eq!(tail.observed, source.len() as u64);
        assert_eq!(tail.bytes.len(), MAX_OUTPUT);
        let result = tail.render();
        assert!(result.len() <= MAX_OUTPUT);
        assert!(result.starts_with("[Citta agent stderr truncated:"));
        assert!(result.contains(&format!("{} raw bytes observed", source.len())));
        assert!(result.ends_with("last diagnostic\n"));
    }

    #[test]
    fn diagnostic_tail_bounds_utf8_and_invalid_bytes_after_decoding() {
        for source in [
            "\u{1f642}".repeat(MAX_OUTPUT).into_bytes(),
            vec![0xff; MAX_OUTPUT / 2],
        ] {
            let mut tail = DiagnosticTail::default();
            // Deliberately split code points and exercise ring-buffer eviction.
            for chunk in source.chunks(7) {
                tail.append(chunk);
            }
            tail.append(b"end");
            let result = tail.render();
            assert!(result.len() <= MAX_OUTPUT);
            assert!(result.starts_with("[Citta agent stderr truncated:"));
            assert!(result.ends_with("end"));
        }
        let mut short = DiagnosticTail::default();
        short.append("small \u{1f642}\n".as_bytes());
        assert_eq!(short.render(), "small \u{1f642}\n");
    }
}
