use super::*;
use crate::{
    control::CommandOutcome,
    desktop::{InputKind, InputSource, Rect},
    overlay::{HudContext, OverlayEvent, PillState, Scene, TrustedPresentation},
};
use std::sync::atomic::{AtomicU64, Ordering};

pub(super) struct Job {
    pub name: String,
    pub adapter: Arc<dyn UplinkAdaptor>,
    pub id: JobRef,
    pub pending: Option<AgentPermissionRequest>,
    card: Option<TrustedPresentation>,
    _grant: GrantGuard,
    finished: CancellationToken,
    cancelling: bool,
}

impl DaemonServer {
    pub(super) async fn uplink_list(&self) -> Vec<UplinkInfo> {
        let current = self.0.job.lock().await;
        self.0
            .routes
            .iter()
            .map(|(name, (kind, adapter))| {
                let job = current.as_ref().filter(|j| j.name == *name);
                UplinkInfo {
                    name: name.clone(),
                    kind: *kind,
                    capabilities: adapter.capabilities(),
                    active_job: job.map(|j| j.id),
                    permission_pending: job.is_some_and(|j| j.pending.is_some()),
                }
            })
            .collect()
    }

    pub(super) async fn start_job(&self, name: String, text: String) -> Response {
        let (_, adapter) = self
            .0
            .routes
            .get(&name)
            .ok_or(Failure::Invalid("unknown_uplink"))?;
        let grant = self.acquire_grant(GrantOwner::Uplink).await?;
        let mut current = self.0.job.lock().await;
        if current.is_some() {
            return Err(Failure::Busy(GrantOwner::Uplink));
        }
        if !matches!(
            self.control().status().await?.state,
            SessionState::Ready | SessionState::Listening
        ) {
            return Err(Failure::Invalid("session_busy"));
        }
        // During an external job the desktop owner may be idle. Its state
        // stream then has no transition on the first Escape. Subscribe only
        // for the lifetime of the job, before the child can start work.
        let events = self
            .0
            .desktop
            .as_ref()
            .filter(|d| d.capabilities().physical_input_monitoring)
            .map(|d| d.events());
        let receipt = adapter.prompt(text).await?;
        let id = receipt.job_ref;
        *current = Some(Job {
            id,
            name,
            adapter: adapter.clone(),
            pending: None,
            card: None,
            _grant: grant,
            finished: CancellationToken::new(),
            cancelling: false,
        });
        drop(current);
        let server = self.clone();
        let adapter = adapter.clone();
        tokio::spawn(async move {
            let follow = server.follow(id, adapter);
            tokio::pin!(follow);
            if let Some(mut events) = events {
                loop {
                    tokio::select! {
                        biased;
                        _ = &mut follow => return,
                        input = events.next() => match input {
                            Some(Ok(event)) if event.source == InputSource::Physical
                                && matches!(&event.kind, InputKind::Key { key, pressed: true } if key.eq_ignore_ascii_case("escape") || key.eq_ignore_ascii_case("esc")) => break,
                            Some(Ok(_)) => continue,
                            Some(Err(e)) => {
                                tracing::warn!(%e, "Uplink input monitoring failed");
                                break;
                            }
                            None => break,
                        }
                    }
                }
                if let Err(e) = server.control().pause().await {
                    tracing::error!(%e, "Failed to pause active uplink");
                }
            }
            follow.await;
        });
        self.refresh_panel().await;
        Ok(IpcResponse::Prompted(receipt))
    }

    pub(super) async fn cancel_active(&self, id: Option<JobRef>) -> Result<(), Failure> {
        let mut current = self.0.job.lock().await;
        if let Some(j) = current.as_mut()
            && id.is_none_or(|id| id == j.id)
        {
            if !j.cancelling {
                match j.adapter.cancel_job(j.id).await {
                    // A terminal event may already be waiting in the event queue.
                    Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
                    _ => j.cancelling = true,
                }
            }
            self.dismiss(j).await;
            j.pending = None;
            let finished = j.finished.clone();
            drop(current);
            finished.cancelled().await;
        } else if id.is_some() {
            return Err(Failure::Invalid("unknown_job"));
        }
        Ok(())
    }

    async fn follow(&self, id: JobRef, adapter: Arc<dyn UplinkAdaptor>) {
        let outcome = loop {
            match adapter.next_event().await {
                Ok(Some(UplinkEvent::Permission(request))) if request.job_ref == id => {
                    let mut current = self.0.job.lock().await;
                    let Some(j) = current.as_mut().filter(|j| j.id == id) else {
                        return;
                    };
                    if j.cancelling {
                        continue;
                    }
                    j.pending = Some(request);
                    drop(current);
                    if let Err(e) = self.show_permission().await
                        && !matches!(e, Failure::Invalid("review_active"))
                    {
                        tracing::warn!(?e, "Uplink permission unavailable");
                    }
                    self.refresh_panel().await;
                }
                Ok(Some(UplinkEvent::Finished { job_ref, outcome })) if job_ref == id => {
                    break outcome;
                }
                Ok(Some(_)) => continue,
                _ => break CommandOutcome::Failed,
            }
        };
        let mut current = self.0.job.lock().await;
        if current.as_ref().is_some_and(|j| j.id == id) {
            let mut job = current.take().unwrap();
            self.dismiss(&mut job).await;
            self.0.overlay.set_companion_outcome(outcome);
            let finished = job.finished.clone();
            drop(job);
            finished.cancel();
        }
        drop(current);
        self.refresh_panel().await;
    }

    fn scene(revision: u64, pill: PillState) -> Scene {
        Scene {
            revision,
            bounds: Rect {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            shapes: vec![],
            pill,
        }
    }

    pub(super) async fn show_permission(&self) -> Response {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let mut current = self.0.job.lock().await;
        let job = current.as_mut().ok_or(Failure::Invalid("unknown_job"))?;
        let request = job
            .pending
            .clone()
            .ok_or(Failure::Invalid("no_permission"))?;
        if job.card.is_some() && self.0.overlay.active_trusted() == job.card {
            return Ok(IpcResponse::Accepted);
        }
        let status = self.control().status().await?;
        if status.state == SessionState::Reviewing {
            return Err(Failure::Invalid("review_active"));
        }
        let overlay = &self.0.overlay;
        let card = TrustedPresentation::AgentPermission {
            presentation_id: NEXT.fetch_add(1, Ordering::Relaxed),
            uplink_name: job.name.clone(),
            request: request.clone(),
        };
        let context = HudContext {
            generation_id: status.generation_id,
            ..Default::default()
        };
        if !overlay.supports_confirmation()
            || !matches!(status.state, SessionState::Ready | SessionState::Listening)
            || overlay
                .present_trusted(
                    Self::scene(status.scene_revision, PillState::Running),
                    context,
                    card.clone(),
                )
                .await
                .inspect_err(|e| tracing::warn!(%e, "Could not present uplink permission"))
                .is_err()
        {
            job.adapter
                .decide_permission(
                    job.id,
                    request.request_id,
                    AgentPermissionDecision::Cancelled,
                )
                .await?;
            job.pending = None;
            return Err(Failure::Invalid("permission_unavailable"));
        }
        job.card = Some(card);
        Ok(IpcResponse::Accepted)
    }

    pub(super) async fn permission_event(&self, event: OverlayEvent) {
        if !matches!(event, OverlayEvent::AgentPermissionDecided { .. }) {
            return;
        }
        let mut current = self.0.job.lock().await;
        let Some(job) = current.as_mut() else { return };
        let Some(card) = &job.card else { return };
        if self.0.overlay.active_trusted().as_ref() != Some(card) {
            return;
        }
        let Some(decision) = card.agent_decision(&event) else {
            return;
        };
        let Some(request) = &job.pending else { return };
        if !matches!(self.control().status().await, Ok(s) if matches!(s.state, SessionState::Ready | SessionState::Listening))
        {
            return;
        }
        match job
            .adapter
            .decide_permission(job.id, request.request_id.clone(), decision.clone())
            .await
        {
            Ok(()) => {
                self.dismiss(job).await;
                job.pending = None;
            }
            Err(e) => tracing::warn!(%e, "Failed to settle uplink permission"),
        }
        drop(current);
        self.refresh_panel().await;
    }

    async fn dismiss(&self, job: &mut Job) {
        if let Some(card) = job.card.take()
            && let Err(e) = self.0.overlay.clear_trusted(card.presentation_id()).await
        {
            tracing::warn!(%e, "Failed to clear uplink permission");
        }
    }
}
