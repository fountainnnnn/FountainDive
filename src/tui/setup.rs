use super::*;
use crate::config::{UplinkConfig, UplinkKind};
use models::{FormEvent, ProviderForm, credential};
use std::{fs, io::Write};

pub fn detect_config(path: &Path) -> io::Result<Option<AppConfig>> {
    match fs::read_to_string(path) {
        Ok(raw) => AppConfig::from_toml_str(&raw)
            .map(Some)
            .map_err(|_| io::ErrorKind::InvalidData.into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Preset {
    SglangOmni,
    Ollama,
    OpenAI,
    Anthropic,
    DeepSeek,
    Gemini,
    GeminiHttp,
    DashScope(QwenRegion),
    Acp(PathBuf),
    Custom,
    Skip,
}
impl Preset {
    pub fn choices() -> Vec<Self> {
        let mut list = vec![
            Self::SglangOmni,
            Self::Ollama,
            Self::OpenAI,
            Self::Anthropic,
            Self::DeepSeek,
            Self::Gemini,
            Self::GeminiHttp,
            Self::DashScope(QwenRegion::Beijing),
        ];
        let path = std::env::var_os("PATH").unwrap_or_default();
        for name in [
            "codex-acp",
            "claude-agent-acp",
            "qwen",
            "gemini",
            "qodercli",
        ] {
            let bin = format!("{name}{}", std::env::consts::EXE_SUFFIX);
            if let Some(file) = std::env::split_paths(&path)
                .map(|dir| dir.join(&bin))
                .find(|p| p.is_file())
            {
                list.push(Self::Acp(file));
            }
        }
        list.extend([Self::Custom, Self::Skip]);
        list
    }
    fn kind(&self) -> &'static str {
        match self {
            Self::SglangOmni => "sglang-omni",
            Self::Ollama => "ollama",
            Self::OpenAI => "openai-responses",
            Self::Anthropic => "anthropic",
            Self::DeepSeek => "deepseek-chat",
            Self::Gemini => "gemini-live",
            Self::GeminiHttp => "gemini-http",
            Self::DashScope(_) => "qwen-omni-realtime",
            _ => "",
        }
    }
    fn label(&self, ui: Ui) -> String {
        match self {
            Self::Acp(bin) => ui.text(K::SetupDetectedAcp).replace(
                "{name}",
                &ui.safe(&bin.file_name().unwrap_or_default().to_string_lossy()),
            ),
            Self::Custom => ui.text(K::SetupCustom).into(),
            Self::Skip => ui.text(K::SetupStep2Skip).into(),
            _ => models::protocol(self.kind(), ui),
        }
    }
}
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Step {
    #[default]
    Language,
    Model,
    Mode,
}
pub struct Wizard {
    pub step: Step,
    pub locale: Locale,
    pub presets: Vec<Preset>,
    pub selected: usize,
    pub mode: ExecutionMode,
    pub pacing: ActionPacing,
    pub display: Display,
    pub notice: Option<K>,
    pub(super) checks: Checks,
    store: EnvFileStore,
    form: Option<ProviderForm>,
    custom: Option<usize>,
    scroll: Scroll,
}
impl Default for Wizard {
    fn default() -> Self {
        Self::new(&crate::config::default_config_dir().unwrap_or_default())
    }
}
#[derive(PartialEq, Eq, Debug)]
pub enum WizardAction {
    Continue,
    SelfCheck,
    Save,
    Quit,
}
impl Wizard {
    pub fn new(root: &Path) -> Self {
        Self {
            step: Step::Language,
            locale: Locale::detect_system(),
            presets: Preset::choices(),
            selected: 0,
            mode: ExecutionMode::Standard,
            pacing: ActionPacing::Standard,
            display: Display::detect(),
            form: None,
            custom: None,
            notice: None,
            checks: Checks::default(),
            store: EnvFileStore::new(root.join("env")),
            scroll: Scroll::default(),
        }
    }
    fn begin_form(&mut self, kind: &str) {
        let mut form = ProviderForm::new(kind, true);
        if let Preset::DashScope(r) = self.presets[self.selected] {
            form.provider.region = Some(r)
        }
        form.refresh_source(&self.store, &AppConfig::default());
        self.form = Some(form)
    }
    pub(super) fn paste(&mut self, text: &str) {
        if self.step == Step::Model
            && let Some(form) = &mut self.form
        {
            form.paste(text)
        }
    }
    pub fn handle(&mut self, key: KeyCode) -> WizardAction {
        use WizardAction::*;
        self.notice = None;
        let page = self.scroll.page.get().max(1);
        if key == Char('h')
            && !self.form.as_ref().is_some_and(ProviderForm::writing)
            && !self.checks.running
        {
            self.checks = Checks {
                running: true,
                ..Default::default()
            };
            return SelfCheck;
        }
        match self.step {
            Step::Language => {
                let mut i = index(&Locale::ALL, &self.locale);
                if navigate(key, &mut i, Locale::ALL.len(), page) {
                    self.locale = Locale::ALL[i]
                } else if key == Esc {
                    return Quit;
                } else if key == Enter {
                    self.step = Step::Model
                }
            }
            Step::Model => {
                if let Some(form) = &mut self.form {
                    match form.handle(
                        key,
                        self.display.ui(self.locale),
                        &AppConfig::default(),
                        &self.store,
                        page,
                    ) {
                        Ok(FormEvent::Save) => self.step = Step::Mode,
                        Ok(FormEvent::Close) => self.form = None,
                        Err(k) => self.notice = Some(k),
                        _ => {}
                    }
                } else if let Some(i) = &mut self.custom {
                    if key == Esc {
                        self.custom = None
                    } else if key == Enter {
                        let kind = models::kinds()[*i];
                        self.custom = None;
                        self.begin_form(kind);
                    } else {
                        navigate(key, i, models::kinds().len(), page);
                    }
                } else if key == Esc {
                    self.step = Step::Language
                } else if key == Enter {
                    match &self.presets[self.selected] {
                        Preset::Custom => self.custom = Some(0),
                        Preset::Skip | Preset::Acp(_) => self.step = Step::Mode,
                        p => self.begin_form(p.kind()),
                    }
                } else {
                    navigate(key, &mut self.selected, self.presets.len(), page);
                }
            }
            Step::Mode => {
                if key == Esc {
                    self.step = Step::Model
                } else if key == Char('c') {
                    self.pacing = PACING[(index(&PACING, &self.pacing) + 1) % PACING.len()]
                } else if key == Enter {
                    return Save;
                } else {
                    let mut i = index(&MODES, &self.mode);
                    navigate(key, &mut i, MODES.len(), page);
                    self.mode = MODES[i]
                }
            }
        }
        Continue
    }
    pub fn save(&self, path: &Path, store: &EnvFileStore) -> Result<AppConfig, Error> {
        let mut cfg = AppConfig::default();
        cfg.ui.locale = Some(self.locale.tag().into());
        cfg.ui.onboarding_completed = true;
        cfg.control.execution_mode = self.mode;
        cfg.control.pacing = self.pacing;
        let mut pending = None;
        if let Some(form) = &self.form {
            let p = form.prepared();
            *models::route_mut(&mut cfg, form.role) = form.name.as_str().into();
            if matches!(
                crate::models::Catalog.resolve_protocol(&p)?,
                crate::models::WireProtocol::DashScopeRealtime
                    | crate::models::WireProtocol::GeminiLive
                    | crate::models::WireProtocol::OpenAiRealtime
            ) {
                cfg.routing.speech = "passthrough".into()
            }
            if let Some(key) = &form.secret {
                let name =
                    credential(&p).ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
                if store
                    .lookup(&name)?
                    .is_some_and(|existing| existing.expose() != key.expose())
                {
                    return Err(io::Error::from(io::ErrorKind::AlreadyExists).into());
                }
                pending = Some((name, key));
            } else {
                store.resolve(&p)?;
            }
            cfg.providers.insert(form.name.clone(), p);
        } else if let Preset::Acp(bin) = &self.presets[self.selected] {
            let name = bin
                .file_stem()
                .and_then(|s| s.to_str())
                .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
            cfg.uplinks.insert(
                name.into(),
                UplinkConfig {
                    enabled: true,
                    kind: UplinkKind::Acp,
                    executable: bin.to_string_lossy().into_owned(),
                    argv: crate::daemon::acp::AcpPreset::argv_for_binary(name),
                },
            );
        } else if self.presets[self.selected] != Preset::Skip {
            return Err(io::Error::from(io::ErrorKind::InvalidInput).into());
        }
        let raw = toml::to_string(&cfg)?;
        let validated = AppConfig::from_toml_str(&raw)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?
        }
        let mut file = fs::File::create_new(path)?;
        let result = (|| -> Result<(), Error> {
            file.write_all(raw.as_bytes())?;
            file.sync_all()?;
            if let Some((name, key)) = pending {
                store.store(&name, key)?
            }
            Ok(())
        })();
        drop(file);
        if result.is_err() {
            let _ = fs::remove_file(path);
        }
        result?;
        Ok(validated)
    }
    pub fn render(&self, frame: &mut Frame<'_>, notice: &str) {
        let ui = self.display.ui(self.locale);
        let t = |k| ui.text(k);
        let mut page = Page::new(ui, frame.area().width);
        match self.step {
            Step::Language => page.menu(
                K::SetupStep1,
                Locale::ALL.map(|l| ui.language(l).into()),
                index(&Locale::ALL, &self.locale),
            ),
            Step::Model => {
                if let Some(form) = &self.form {
                    form.render(&mut page)
                } else if let Some(i) = self.custom {
                    page.menu(
                        K::ModelsProtocol,
                        models::kinds()
                            .into_iter()
                            .map(|kind| models::protocol(kind, ui)),
                        i,
                    )
                } else {
                    page.menu(
                        K::SetupStep2,
                        self.presets.iter().map(|p| p.label(ui)),
                        self.selected,
                    )
                }
            }
            Step::Mode => {
                page.body.heading(t(K::SetupStep3));
                page.body.blank();
                page.body.push(self.form.as_ref().map_or_else(
                    || self.presets[self.selected].label(ui),
                    |f| ui.safe(&f.name),
                ));
                page.body.blank();
                for mode in MODES {
                    page.body.item(mode == self.mode, t(mode_keys(mode).0))
                }
                page.body.blank();
                page.body.push(t(mode_keys(self.mode).1));
                page.body.blank();
                page.body.push(format!(
                    "[c] {}   {}",
                    t(K::PanelPacing),
                    t(pacing_key(self.pacing))
                ));
                page.hints.extend([("Enter", K::SetupFinish), BACK]);
            }
        }
        if !self.form.as_ref().is_some_and(ProviderForm::writing) {
            page.hints.push(("h", K::SelfCheckBtn))
        }
        page.notice = if let Some(k) = self.notice {
            t(k).into()
        } else if !notice.is_empty() {
            ui.safe(notice)
        } else {
            self.checks.lines(ui).join("   /   ")
        };
        let header = Line::styled(
            format!("{}    {}/3", t(K::SetupTitle), self.step as usize + 1),
            Style::default().bold(),
        );
        page.draw(frame, header, &self.scroll)
    }
}
