//! Local decisions with an optional model-backed fallback.
use super::*;

#[derive(Clone)]
pub struct CompositeDecider {
    local: LocalDecider,
    remote: Option<Arc<dyn Decider>>,
}

impl CompositeDecider {
    pub fn new(local: LocalDecider, remote: Option<Arc<dyn Decider>>) -> Self {
        Self { local, remote }
    }
}

pub fn build(
    profile: &ProfileConfig,
    key: Option<&str>,
    wake_words: Vec<String>,
) -> Result<Arc<dyn Decider>, ModelError> {
    let local = LocalDecider { wake_words };
    match profile.adapter.as_str() {
        "local" => Ok(Arc::new(local)),
        "disabled" => super::build(profile, key),
        _ => Ok(Arc::new(CompositeDecider::new(
            local,
            Some(super::build(profile, key)?),
        ))),
    }
}

impl Decider for CompositeDecider {
    fn addressability(&self, ctx: Ctx, transcript: String) -> Decision<AddressabilityVerdict> {
        self.addressability_with_context(ctx, transcript, Vec::new())
    }
    fn addressability_with_context(
        &self,
        ctx: Ctx,
        transcript: String,
        lines: Vec<String>,
    ) -> Decision<AddressabilityVerdict> {
        let lines = recent(lines);
        let local =
            self.local
                .addressability_with_context(ctx.clone(), transcript.clone(), lines.clone());
        let remote = self.remote.clone();
        Box::pin(async move {
            match (local.await?, remote) {
                (AddressabilityVerdict::Uncertain, Some(remote)) => {
                    remote
                        .addressability_with_context(ctx, transcript, lines)
                        .await
                }
                (verdict, _) => Ok(verdict),
            }
        })
    }
    fn verify_frames(&self, ctx: Ctx, input: VerifyFramesInput) -> Decision<Verdict> {
        let local = self.local.verify_frames(ctx.clone(), input.clone());
        let remote = self.remote.clone();
        Box::pin(async move {
            match (local.await?, remote) {
                (Verdict::Uncertain { .. }, Some(remote)) => remote.verify_frames(ctx, input).await,
                (verdict, _) => Ok(verdict),
            }
        })
    }
    fn risk_escalation(&self, ctx: Ctx, input: RiskInput) -> Decision<RiskEscalation> {
        let local = self.local.risk_escalation(ctx.clone(), input.clone());
        let remote = self.remote.clone();
        Box::pin(async move {
            match (local.await?, remote) {
                (RiskEscalation::Allow, Some(remote)) => {
                    match remote.risk_escalation(ctx, input).await {
                        Err(e @ (ModelError::Cancelled | ModelError::DeadlineExceeded)) => Err(e),
                        Err(_) => Ok(RiskEscalation::Review),
                        Ok(verdict) => Ok(verdict),
                    }
                }
                (verdict, _) => Ok(verdict),
            }
        })
    }
    fn rerank_candidates(&self, ctx: Ctx, input: RerankInput) -> Decision<RerankVerdict> {
        let local = self.local.rerank_candidates(ctx.clone(), input.clone());
        let remote = self.remote.clone();
        Box::pin(async move {
            let count = input.candidates.len();
            let verdict = match (local.await?, remote) {
                (RerankVerdict::Uncertain, Some(remote)) => {
                    remote.rerank_candidates(ctx, input).await?
                }
                (verdict, _) => verdict,
            };
            Ok(match verdict {
                RerankVerdict::Selected { index } if index >= count => RerankVerdict::Uncertain,
                other => other,
            })
        })
    }
}
