#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tab {
    #[default]
    Live,
    Models,
    Activity,
    System,
}

impl Tab {
    pub const ALL: [Self; 4] = [Self::Live, Self::Models, Self::Activity, Self::System];

    pub fn title(self, c: crate::i18n::I18nCatalog, compact: bool) -> &'static str {
        use crate::i18n::MsgKey::*;
        let keys = match self {
            Self::Live => (TabLive, TabLiveCompact),
            Self::Models => (TabModels, TabModelsCompact),
            Self::Activity => (TabActivity, TabActivityCompact),
            Self::System => (TabSystem, TabSystemCompact),
        };
        c.text(if compact { keys.1 } else { keys.0 })
    }
}
