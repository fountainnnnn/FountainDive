//! Native hosts publish availability changes even while no menu is open.
use futures::stream::BoxStream;
use tokio::sync::watch;

use crate::{
    config::HudStyle,
    overlay::panel::{PanelAction, QuickPanel},
};

#[cfg(all(target_os = "linux", feature = "tray"))]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "windows")]
mod win32;

pub fn platform_tray() -> std::sync::Arc<dyn TrayHost> {
    #[cfg(all(target_os = "linux", feature = "tray"))]
    {
        return linux::start();
    }
    #[cfg(target_os = "windows")]
    {
        return win32::start();
    }
    #[cfg(target_os = "macos")]
    {
        return macos::start();
    }
    #[allow(unreachable_code)]
    std::sync::Arc::new(NoopTrayHost)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TrayAvailability {
    Available,
    #[default]
    Unavailable,
}

impl TrayAvailability {
    /// Fall back to the last visible HUD style when `TrayOnly` has no active tray icon.
    pub fn resolved_style(self, style: HudStyle, last_visible: HudStyle) -> HudStyle {
        if style == HudStyle::TrayOnly && self == Self::Unavailable {
            if last_visible == HudStyle::TrayOnly {
                HudStyle::Pill
            } else {
                last_visible
            }
        } else {
            style
        }
    }

    pub fn is_hud_visible(self, style: HudStyle, last_visible: HudStyle) -> bool {
        self.resolved_style(style, last_visible) != HudStyle::TrayOnly
    }
}

pub trait TrayHost: Send + Sync {
    fn availability(&self) -> watch::Receiver<TrayAvailability>;
    fn actions(&self) -> BoxStream<'static, PanelAction>;
    fn update(&self, panel: QuickPanel) -> std::io::Result<()>;
}

/// Headless hosts keep the fallback companion available for their entire lifetime.
#[derive(Default)]
pub struct NoopTrayHost;

impl TrayHost for NoopTrayHost {
    fn availability(&self) -> watch::Receiver<TrayAvailability> {
        watch::channel(TrayAvailability::Unavailable).1
    }
    fn actions(&self) -> BoxStream<'static, PanelAction> {
        Box::pin(futures::stream::pending())
    }
    fn update(&self, _: QuickPanel) -> std::io::Result<()> {
        Ok(())
    }
}
