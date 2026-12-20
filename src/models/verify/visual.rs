use super::{Arc, Check, Ctx, ModelError, Rect, Verdict, Verify, cancellable, evaluate};
use crate::models::{Decider, VerifyFramesInput};
use futures::future::BoxFuture;

pub(in crate::models) struct Visual {
    pub decider: Arc<dyn Decider>,
    pub os_first: bool,
    pub roi: Option<Rect>,
}

impl Verify for Visual {
    fn assess(&self, ctx: Ctx, check: Check) -> BoxFuture<'static, Result<Verdict, ModelError>> {
        let decider = self.decider.clone();
        let roi = self.roi;
        let local = roi.is_some() || check.target_roi.is_some() || self.os_first;
        Box::pin(async move {
            cancellable(&ctx, async {
                if local
                    && let result @ (Verdict::Confirmed { .. } | Verdict::Contradicted { .. }) =
                        evaluate(&check, roi)
                {
                    return Ok(result);
                }
                // Keep OS metadata and clipboard digests local.
                decider
                    .verify_frames(
                        ctx.clone(),
                        VerifyFramesInput {
                            before: check.before.frame,
                            after: check.after.frame,
                            expected_effect: check.expected_effect,
                            stop_condition: check.stop_condition,
                        },
                    )
                    .await
            })
            .await
        })
    }
}
