//! The hidden top-level window receives Explorer's TaskbarCreated broadcast.
use crate::{
    i18n::{I18nCatalog, MsgKey},
    overlay::panel::QuickPanel,
    tray::TrayAvailability,
};
use tokio::sync::watch;

pub(crate) fn labels(panel: &QuickPanel) -> [&'static str; 3] {
    let catalog = I18nCatalog::new(panel.settings.locale);
    [
        catalog.text(MsgKey::PanelTitle),
        catalog.text(MsgKey::PanelOpenConsole),
        catalog.text(MsgKey::PanelQuit),
    ]
}

#[cfg(any(target_os = "windows", test))]
pub(crate) fn replay_label(panel: &QuickPanel) -> Option<(&'static str, uuid::Uuid, u64)> {
    let crate::overlay::panel::PanelAction::ReplayHistory {
        session_id: id,
        timestamp_ms: ts,
    } = panel.replay_action()?
    else {
        return None;
    };
    let catalog = I18nCatalog::new(panel.settings.locale);
    Some((catalog.text(MsgKey::BtnReplay), id, ts))
}

pub(crate) fn taskbar_created(
    status: &watch::Sender<TrayAvailability>,
    add: impl FnOnce() -> bool,
) {
    status.send_replace(if add() {
        TrayAvailability::Available
    } else {
        TrayAvailability::Unavailable
    });
}

/// Premultiplied BGRA and a matching, WORD-aligned monochrome AND mask.
pub(crate) fn helmet(size: usize) -> (Vec<[u8; 4]>, Vec<u8>) {
    let mut pixels = vec![[0; 4]; size * size];
    let stride = size.div_ceil(16) * 2;
    let mut mask = vec![0xff; stride * size];
    for (i, pixel) in pixels.iter_mut().enumerate() {
        let (x, y) = (i % size, i / size);
        let mut color = [0u16; 4];
        for sy in 0..4 {
            for sx in 0..4 {
                let sample = |pos: usize, offset: usize| {
                    ((4 * pos + offset) as f32 + 0.5) * 8. / size as f32
                };
                let dx = (sample(x, sx) - 16.).abs();
                let y = sample(y, sy);
                let radius = dx * dx + (y - 15.).powi(2);
                let visor = (dx - 3.).max(0.).powi(2) + (y - 17.).powi(2);
                let tint = if (dx - 4.).abs() < 1.2 && (y - 17.).abs() < 2.5 {
                    [234, 241, 244, 255]
                } else if visor <= 64. {
                    [24, 21, 20, 255]
                } else if radius <= 144. {
                    [40, 78, 217, 255]
                } else if radius <= 169. || (dx < 15. && (12.0..=21.0).contains(&y)) {
                    [38, 34, 32, 255]
                } else {
                    continue;
                };
                for (c, v) in color.iter_mut().zip(tint) {
                    *c += v;
                }
            }
        }
        *pixel = color.map(|v| ((v + 8) / 16) as u8);
        if pixel[3] > 0 {
            mask[y * stride + x / 8] &= !(0x80 >> (x % 8));
        }
    }
    (pixels, mask)
}

#[cfg(target_os = "windows")]
pub use os::start;

#[cfg(target_os = "windows")]
mod os {
    use super::*;
    use crate::{
        overlay::panel::PanelAction,
        tray::{NoopTrayHost, TrayHost},
    };
    use futures::stream::{self, BoxStream};
    use std::{
        cell::{Cell, OnceCell},
        ptr::{null, null_mut},
        sync::{Arc, mpsc},
        thread,
    };
    use tokio::sync::broadcast;
    use windows_sys::{
        Win32::{
            Foundation::{
                ERROR_CLASS_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, POINT, WPARAM,
            },
            Graphics::Gdi::{CreateBitmap, DeleteObject},
            System::LibraryLoader::GetModuleHandleW,
            UI::{
                HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi},
                Shell::{
                    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIN_SELECT,
                    NOTIFYICONDATAW, Shell_NotifyIconW,
                },
                WindowsAndMessaging::*,
            },
        },
        core::w,
    };

    const CALLBACK: u32 = WM_APP + 2;
    const PING: u32 = WM_APP + 3;
    type Labels = [&'static str; 3];
    type MenuState = (Labels, Option<(&'static str, uuid::Uuid, u64)>, String);

    struct Host {
        hwnd: isize,
        thread: Option<thread::JoinHandle<()>>,
        status: watch::Receiver<TrayAvailability>,
        actions: broadcast::Sender<PanelAction>,
        menu: watch::Sender<MenuState>,
    }

    impl TrayHost for Host {
        fn availability(&self) -> watch::Receiver<TrayAvailability> {
            self.status.clone()
        }
        fn actions(&self) -> BoxStream<'static, PanelAction> {
            Box::pin(stream::unfold(
                self.actions.subscribe(),
                |mut rx| async move {
                    loop {
                        match rx.recv().await {
                            Ok(action) => return Some((action, rx)),
                            Err(broadcast::error::RecvError::Closed) => return None,
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        }
                    }
                },
            ))
        }
        fn update(&self, panel: QuickPanel) -> std::io::Result<()> {
            self.menu
                .send_replace((labels(&panel), replay_label(&panel), panel.tray_tooltip()));
            unsafe { PostMessageW(self.hwnd as HWND, PING, 0, 0) };
            Ok(())
        }
    }

    impl Drop for Host {
        fn drop(&mut self) {
            if let Some(thread) = self.thread.take() {
                unsafe { PostMessageW(self.hwnd as HWND, WM_CLOSE, 0, 0) };
                let _ = thread.join();
            }
        }
    }

    pub fn start() -> Arc<dyn TrayHost> {
        let (ready, window) = mpsc::sync_channel(1);
        let (status, rx) = watch::channel(TrayAvailability::Unavailable);
        let (actions, _) = broadcast::channel(32);
        let (menu, items) = watch::channel((
            labels(&QuickPanel::default()),
            None,
            QuickPanel::default().tray_tooltip(),
        ));
        let sender = actions.clone();
        let Ok(thread) = thread::Builder::new()
            .name("fountaindive-tray".into())
            .spawn(move || {
                run(ready, status, sender, items);
            })
        else {
            return Arc::new(NoopTrayHost);
        };
        let Ok(hwnd) = window.recv() else {
            let _ = thread.join();
            return Arc::new(NoopTrayHost);
        };
        Arc::new(Host {
            hwnd,
            thread: Some(thread),
            status: rx,
            actions,
            menu,
        })
    }

    struct Tray {
        restart: u32,
        data: NOTIFYICONDATAW,
        icon: Cell<HICON>,
        size: Cell<i32>,
        status: watch::Sender<TrayAvailability>,
        actions: broadcast::Sender<PanelAction>,
        items: watch::Receiver<MenuState>,
    }

    thread_local! {
        static TRAY:OnceCell<Tray>=const {OnceCell::new()};
    }

    impl Tray {
        fn publish(&self, command: u32) -> bool {
            let mut data = self.data;
            // szTip is fixed-size. Never cut an astral character in half.
            let mut tip = Vec::with_capacity(data.szTip.len());
            for c in self.items.borrow().2.chars() {
                if tip.len() + c.len_utf16() >= data.szTip.len() {
                    break;
                }
                tip.extend_from_slice(c.encode_utf16(&mut [0; 2]));
            }
            data.szTip[..tip.len()].copy_from_slice(&tip);
            unsafe {
                let size = GetSystemMetricsForDpi(SM_CXSMICON, GetDpiForWindow(data.hWnd));
                if size > 0 && self.size.get() != size {
                    let icon = icon(size);
                    if !icon.is_null() {
                        let old = self.icon.replace(icon);
                        if !old.is_null() {
                            DestroyIcon(old);
                        }
                        self.size.set(size);
                    }
                }
                data.hIcon = self.icon.get();
                !data.hIcon.is_null() && Shell_NotifyIconW(command, &data) != 0
            }
        }
        fn register(&self) {
            taskbar_created(&self.status, || self.publish(NIM_ADD));
        }
        fn verify(&self) {
            if !self.publish(NIM_MODIFY) {
                self.register();
            }
        }
        fn callback(&self, event: u32) {
            let action = match event {
                WM_LBUTTONUP | NIN_SELECT => PanelAction::TogglePanel,
                WM_RBUTTONUP | WM_CONTEXTMENU => {
                    // Release the watch borrow before entering the modal menu loop.
                    let (items, replay, _) = *self.items.borrow();
                    match popup(self.data.hWnd, items, replay.map(|(l, _, _)| l)) {
                        1 => PanelAction::TogglePanel,
                        2 => PanelAction::OpenConsole,
                        3 => PanelAction::Quit,
                        4 => match replay {
                            Some((_, session_id, timestamp_ms)) => PanelAction::ReplayHistory {
                                session_id,
                                timestamp_ms,
                            },
                            None => return,
                        },
                        _ => return,
                    }
                }
                _ => return,
            };
            let _ = self.actions.send(action);
        }
    }

    unsafe extern "system" fn procedure(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        if msg == WM_CLOSE {
            unsafe {
                EndMenu();
                PostQuitMessage(0);
            }
            return 0;
        }
        TRAY.with(|cell| {
            if let Some(tray) = cell.get() {
                if msg == tray.restart {
                    tray.register();
                    return 0;
                }
                if matches!(
                    msg,
                    PING | WM_DPICHANGED | WM_SETTINGCHANGE | WM_DISPLAYCHANGE
                ) {
                    tray.verify();
                    return 0;
                }
                if msg == CALLBACK {
                    tray.callback(lp as u16 as u32);
                    return 0;
                }
            }
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        })
    }

    fn popup(hwnd: HWND, items: Labels, replay: Option<&'static str>) -> i32 {
        unsafe {
            let mut pt = POINT::default();
            if GetCursorPos(&mut pt) == 0 {
                return 0;
            }
            let menu = CreatePopupMenu();
            if menu.is_null() {
                return 0;
            }
            for (index, label) in items.iter().enumerate() {
                let wide: Vec<_> = label.encode_utf16().chain([0]).collect();
                if AppendMenuW(menu, MF_STRING, index + 1, wide.as_ptr()) == 0 {
                    DestroyMenu(menu);
                    return 0;
                }
            }
            if let Some(label) = replay {
                let wide: Vec<_> = label.encode_utf16().chain([0]).collect();
                if AppendMenuW(menu, MF_STRING, 4, wide.as_ptr()) == 0 {
                    DestroyMenu(menu);
                    return 0;
                }
            }
            SetForegroundWindow(hwnd);
            let choice = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
                pt.x,
                pt.y,
                0,
                hwnd,
                null(),
            );
            PostMessageW(hwnd, WM_NULL, 0, 0);
            DestroyMenu(menu);
            choice
        }
    }

    fn icon(size: i32) -> HICON {
        let (pixels, mask) = helmet(size as usize);
        unsafe {
            let color = CreateBitmap(size, size, 1, 32, pixels.as_ptr().cast());
            if color.is_null() {
                return null_mut();
            }
            let mono = CreateBitmap(size, size, 1, 1, mask.as_ptr().cast());
            if mono.is_null() {
                DeleteObject(color);
                return null_mut();
            }
            let icon = CreateIconIndirect(&ICONINFO {
                fIcon: 1,
                hbmColor: color,
                hbmMask: mono,
                ..Default::default()
            });
            DeleteObject(color);
            DeleteObject(mono);
            icon
        }
    }

    fn run(
        ready: mpsc::SyncSender<isize>,
        status: watch::Sender<TrayAvailability>,
        actions: broadcast::Sender<PanelAction>,
        items: watch::Receiver<MenuState>,
    ) {
        unsafe {
            let restart = RegisterWindowMessageW(w!("TaskbarCreated"));
            let class = WNDCLASSW {
                lpfnWndProc: Some(procedure),
                hInstance: GetModuleHandleW(null()),
                lpszClassName: w!("FountainDive.Tray"),
                ..Default::default()
            };
            if restart == 0
                || (RegisterClassW(&class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS)
            {
                return;
            }
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                class.lpszClassName,
                null(),
                WS_POPUP,
                0,
                0,
                0,
                0,
                null_mut(),
                null_mut(),
                class.hInstance,
                null(),
            );
            if hwnd.is_null() {
                return;
            }
            let data = NOTIFYICONDATAW {
                cbSize: size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: hwnd,
                uID: 1,
                uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
                uCallbackMessage: CALLBACK,
                ..Default::default()
            };
            TRAY.with(|cell| {
                cell.get_or_init(|| Tray {
                    restart,
                    data,
                    icon: Cell::new(null_mut()),
                    size: Cell::new(0),
                    status,
                    actions,
                    items,
                })
                .register();
            });
            if ready.send(hwnd as isize).is_ok() {
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            Shell_NotifyIconW(NIM_DELETE, &data);
            DestroyWindow(hwnd);
            TRAY.with(|cell| {
                let icon = cell.get().unwrap().icon.get();
                if !icon.is_null() {
                    DestroyIcon(icon);
                }
                cell.get()
                    .unwrap()
                    .status
                    .send_replace(TrayAvailability::Unavailable);
            });
        }
    }
}
