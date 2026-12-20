use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::control::SessionState;
use crate::desktop::NormPoint;

/// Numeric on the wire. Unknown versions require an explicit decoder.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "u8")]
pub struct HistoryVersion(u8);

impl HistoryVersion {
    pub const V1: Self = Self(1);
}

impl TryFrom<u8> for HistoryVersion {
    type Error = &'static str;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::V1),
            _ => Err("Unsupported history version"),
        }
    }
}

/// Exactly two normalized axes. No pixel buffers or extra point metadata.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "[f64; 2]")]
pub struct HistoryPoint([f64; 2]);

// Construction rejects NaN, so comparison is reflexive.
impl Eq for HistoryPoint {}

impl TryFrom<[f64; 2]> for HistoryPoint {
    type Error = &'static str;

    fn try_from(axes: [f64; 2]) -> Result<Self, Self::Error> {
        if axes.iter().all(|v| (0.0..=1.0).contains(v)) {
            Ok(Self(axes))
        } else {
            Err("History coordinates must be in [0,1]")
        }
    }
}

impl From<HistoryPoint> for NormPoint {
    fn from(HistoryPoint([x, y]): HistoryPoint) -> Self {
        Self { x, y }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryAction {
    Move,
    Click,
    Drag,
    Scroll,
    Key,
    Text,
    Wait,
    Inspect,
    Launch,
    Focus,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum HistoryDescriptor {
    NonSpatial,
    Point(HistoryPoint),
    Vector {
        from: HistoryPoint,
        to: HistoryPoint,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryDisposition {
    Planned,
    Executed,
    Verified,
    AppliedUnverified,
    Blocked,
    Cancelled,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HistoryStep {
    pub version: HistoryVersion,
    pub action: HistoryAction,
    pub descriptor: HistoryDescriptor,
    /// Session-local display index. No OS names or window titles.
    pub display_ref: u32,
    pub offset_ms: u64,
    pub disposition: HistoryDisposition,
    pub confirmed: bool,
    pub dry_run: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Vec<HistoryStep>")]
pub struct HistorySteps(Vec<HistoryStep>);

impl HistorySteps {
    pub fn steps(&self) -> &[HistoryStep] {
        &self.0
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl TryFrom<Vec<HistoryStep>> for HistorySteps {
    type Error = &'static str;

    fn try_from(steps: Vec<HistoryStep>) -> Result<Self, Self::Error> {
        if steps.is_sorted_by_key(|s| s.offset_ms) {
            Ok(Self(steps))
        } else {
            Err("History step offsets must be monotonic")
        }
    }
}

/// Metadata only. History has no free-form text or payload fields.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HistoryRecord {
    pub timestamp_ms: u64,
    pub session_id: Uuid,
    pub generation_id: u64,
    pub turn_id: u64,
    pub state: SessionState,
    pub elapsed_ms: u64,
    #[serde(default, skip_serializing_if = "HistorySteps::is_empty")]
    pub steps: HistorySteps,
}
