use std::{sync::Arc, time::Duration};

use futures::{TryStreamExt, stream::BoxStream};
use tiny_skia::{FillRule, LineCap, Paint, PathBuilder, Pixmap, Stroke, Transform};
use tokio::sync::{broadcast, oneshot, watch};
use zbus::object_server::SignalEmitter;
use zbus::{
    Connection, MatchRule, MessageStream, ObjectPath, Variant, connection::Builder, message::Type,
};

use super::{PanelAction, QuickPanel, TrayAvailability, TrayHost};

const ITEM_PATH: &str = "/StatusNotifierItem";
const WATCHER: &str = "org.kde.StatusNotifierWatcher";
const WATCHER_PATH: &str = "/StatusNotifierWatcher";
const DBUS: &str = "org.freedesktop.DBus";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

type IconPixmap = Vec<(i32, i32, Vec<u8>)>;

#[derive(Clone, PartialEq, Eq)]
struct Snapshot {
    title: String,
    tooltip: String,
    status: &'static str,
    replay: Option<PanelAction>,
}

impl From<&QuickPanel> for Snapshot {
    fn from(panel: &QuickPanel) -> Self {
        let pending = panel.permission_pending
            || panel.session_state == Some(crate::control::SessionState::Reviewing);
        Self {
            title: format!("FountainDive · {}", panel.status_label()),
            tooltip: panel.tray_tooltip(),
            status: if pending { "NeedsAttention" } else { "Active" },
            replay: panel.replay_action(),
        }
    }
}

struct Item {
    icon: Vec<u8>,
    clicks: broadcast::Sender<PanelAction>,
    current: Snapshot,
}

#[zbus::interface(name = "org.kde.StatusNotifierItem")]
impl Item {
    fn activate(&self, _x: i32, _y: i32) {
        let _ = self.clicks.send(PanelAction::TogglePanel);
    }
    fn secondary_activate(&self, _x: i32, _y: i32) {
        let _ = self.clicks.send(
            self.current
                .replay
                .clone()
                .unwrap_or(PanelAction::TogglePanel),
        );
    }
    fn context_menu(&self, x: i32, y: i32) {
        self.activate(x, y);
    }

    #[zbus(property)]
    fn category(&self) -> &str {
        "ApplicationStatus"
    }
    #[zbus(property)]
    fn id(&self) -> &str {
        "fountaindive"
    }
    #[zbus(property)]
    fn title(&self) -> &str {
        &self.current.title
    }
    #[zbus(property)]
    fn status(&self) -> &str {
        self.current.status
    }
    #[zbus(property)]
    fn item_is_menu(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn icon_name(&self) -> &str {
        ""
    }
    #[zbus(property)]
    fn icon_pixmap(&self) -> IconPixmap {
        vec![(32, 32, self.icon.clone())]
    }
    #[zbus(property)]
    fn overlay_icon_name(&self) -> &str {
        ""
    }
    #[zbus(property)]
    fn attention_icon_name(&self) -> &str {
        ""
    }
    #[zbus(property)]
    fn attention_accessible_desc(&self) -> &str {
        ""
    }
    #[zbus(property)]
    fn menu(&self) -> ObjectPath<'static> {
        ObjectPath::from_static_str("/NO_DBUSMENU").unwrap()
    }
    #[zbus(property)]
    fn tool_tip(&self) -> (&str, IconPixmap, &str, &str) {
        ("", vec![], self.title(), &self.current.tooltip)
    }
    #[zbus(signal)]
    async fn new_title(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn new_tool_tip(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn new_status(emitter: &SignalEmitter<'_>, status: &str) -> zbus::Result<()>;
}

async fn refresh(bus: &Connection, current: Snapshot, registered: bool) -> zbus::Result<()> {
    let item = bus.object_server().interface::<_, Item>(ITEM_PATH).await?;
    let emitter = item.signal_emitter();
    let mut state = item.get_mut().await;
    let old = std::mem::replace(&mut state.current, current);
    let title = old.title != state.current.title;
    if title || registered {
        state.title_changed(emitter).await?;
        Item::new_title(emitter).await?;
    }
    if title || old.tooltip != state.current.tooltip || registered {
        state.tool_tip_changed(emitter).await?;
        Item::new_tool_tip(emitter).await?;
    }
    if old.status != state.current.status || registered {
        state.status_changed(emitter).await?;
        Item::new_status(emitter, state.status()).await?;
    }
    Ok(())
}

// Small, static version of the companion. SNI uses network-order ARGB32,
// while tiny-skia stores premultiplied RGBA.
fn helmet() -> Vec<u8> {
    const COAL: u32 = 0x202226;
    const MILK: u32 = 0xf4f1ea;
    let mut image = Pixmap::new(32, 32).unwrap();
    let mut paint = Paint::default();
    let mut mark = |x: f32, y: f32, dx: f32, dy: f32, width: f32, rgb: u32| {
        paint.set_color_rgba8((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8, 255);
        if dx == 0. && dy == 0. {
            let circle = PathBuilder::from_circle(x, y, width / 2.).unwrap();
            image.fill_path(
                &circle,
                &paint,
                FillRule::Winding,
                Transform::identity(),
                None,
            );
        } else {
            let mut path = PathBuilder::new();
            path.move_to(x, y);
            path.line_to(x + dx, y + dy);
            let stroke = Stroke {
                width,
                line_cap: LineCap::Round,
                ..Stroke::default()
            };
            image.stroke_path(
                &path.finish().unwrap(),
                &paint,
                &stroke,
                Transform::identity(),
                None,
            );
        }
    };
    for side in [-1., 1.] {
        mark(16. + side * 13., 14., 0., 5., 4., COAL);
        mark(16. + side * 5., 26., side * 5., 2.5, 4., COAL);
    }
    mark(16., 15., 0., 0., 26., COAL);
    mark(16., 15., 0., 0., 24., 0xd94e28);
    mark(13., 2.5, 6., 0., 2.5, COAL);
    mark(9., 7.5, 3., -1.5, 1.3, 0xff9871);
    mark(13., 17., 6., 0., 18., COAL);
    mark(13., 17., 6., 0., 14., 0x141518);
    for x in [12., 20.] {
        mark(x, 15.5, 0., 3., 2.5, MILK);
    }
    image
        .pixels()
        .iter()
        .flat_map(|pixel| {
            let color = pixel.demultiply();
            [color.alpha(), color.red(), color.green(), color.blue()]
        })
        .collect()
}

struct LinuxTray {
    availability: watch::Receiver<TrayAvailability>,
    clicks: broadcast::Sender<PanelAction>,
    latest: watch::Sender<Snapshot>,
    _shutdown: oneshot::Sender<()>,
}

impl TrayHost for LinuxTray {
    fn availability(&self) -> watch::Receiver<TrayAvailability> {
        self.availability.clone()
    }
    fn actions(&self) -> BoxStream<'static, PanelAction> {
        Box::pin(futures::stream::unfold(
            self.clicks.subscribe(),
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
        let next = Snapshot::from(&panel);
        self.latest.send_if_modified(|current| {
            if *current == next {
                return false;
            }
            *current = next;
            true
        });
        Ok(())
    }
}

pub(super) fn start() -> Arc<dyn TrayHost> {
    start_on(Builder::session())
}

fn start_on(builder: Builder<'static>) -> Arc<dyn TrayHost> {
    let (publish, availability) = watch::channel(TrayAvailability::Unavailable);
    let (clicks, _) = broadcast::channel(16);
    let (latest, updates) = watch::channel(Snapshot::from(&QuickPanel::default()));
    let (shutdown, mut stop_rx) = oneshot::channel();
    let tray = Arc::new(LinuxTray {
        availability,
        clicks: clicks.clone(),
        latest,
        _shutdown: shutdown,
    });
    let _ = std::thread::Builder::new()
        .name("fountaindive-tray".into())
        .spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            runtime.block_on(async {
                let builder = builder.serve_at(
                    ITEM_PATH,
                    Item {
                        icon: helmet(),
                        current: updates.borrow().clone(),
                        clicks,
                    },
                );
                tokio::select! {
                    _ = &mut stop_rx => {}
                    _ = monitor(builder, &publish, updates) => {
                        publish.send_replace(TrayAvailability::Unavailable);
                    }
                }
            });
        });
    tray
}

struct WatcherState {
    owner: String,
    phase: Phase,
}

#[derive(PartialEq, Eq)]
enum Phase {
    Waiting,
    Registering,
    Ready,
}

impl WatcherState {
    fn new(owner: String) -> Self {
        let phase = if owner.is_empty() {
            Phase::Waiting
        } else {
            Phase::Registering
        };
        Self { owner, phase }
    }

    fn needs_registration(&self) -> bool {
        self.phase == Phase::Registering
    }

    fn host_changed(&mut self, present: bool) {
        if !present {
            self.phase = Phase::Waiting;
        } else if !self.owner.is_empty() && self.phase == Phase::Waiting {
            self.phase = Phase::Registering;
        }
    }

    fn registered(&mut self, has_host: bool) {
        if self.needs_registration() {
            self.phase = if has_host {
                Phase::Ready
            } else {
                Phase::Waiting
            };
        }
    }

    fn availability(&self) -> TrayAvailability {
        match self.phase {
            Phase::Ready => TrayAvailability::Available,
            _ => TrayAvailability::Unavailable,
        }
    }
}

async fn monitor(
    builder: Builder<'static>,
    publish: &watch::Sender<TrayAvailability>,
    mut updates: watch::Receiver<Snapshot>,
) -> zbus::Result<()> {
    let bus = builder
        .method_timeout(Duration::from_secs(3))
        .build()
        .await?;
    // Subscribe before looking up the owner so a shell restart can't slip by.
    let mut names = MessageStream::for_match_rule(
        MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(DBUS)
            .interface(DBUS)
            .member("NameOwnerChanged")
            .add_arg(WATCHER)
            .build()?,
        &bus,
        None,
    )
    .await?;
    let mut hosts = MessageStream::for_match_rule(
        MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(WATCHER)
            .interface(WATCHER)
            .path(WATCHER_PATH)
            .build()?,
        &bus,
        None,
    )
    .await?;
    let owner = match bus
        .call_method(
            Some(DBUS),
            "/org/freedesktop/DBus",
            Some(DBUS),
            "GetNameOwner",
            &WATCHER,
        )
        .await
    {
        Ok(reply) => reply.body().deserialize::<String>()?,
        Err(_) => String::new(),
    };
    let mut state = WatcherState::new(owner);
    loop {
        // A lost owner or host invalidates even an in-flight registration.
        tokio::select! {
            biased;
            change = names.try_next() => {
                let Some(change) = change? else { return Ok(()) };
                let owner = change.body().deserialize::<(&str, &str, String)>()?.2;
                state = WatcherState::new(owner);
            }
            host = host_change(&mut hosts, &state.owner) => {
                let Some(present) = host? else { return Ok(()) };
                state.host_changed(present);
            }
            result = register(&bus, &state.owner), if state.needs_registration() => {
                state.registered(result.unwrap_or(false));
                if state.phase == Phase::Ready {
                    let next = updates.borrow_and_update().clone();
                    refresh(&bus, next, true).await?;
                }
            }
            // Closing the snapshot stream is normal host teardown. The
            // shutdown receiver owns termination; only bus loss publishes
            // a last Unavailable transition.
            Ok(()) = updates.changed(), if !state.needs_registration() => {
                let next = updates.borrow_and_update().clone();
                refresh(&bus, next, false).await?;
            }
        }
        let status = state.availability();
        if *publish.borrow() != status {
            publish.send_replace(status);
        }
    }
}

async fn host_change(hosts: &mut MessageStream, owner: &str) -> zbus::Result<Option<bool>> {
    while let Some(signal) = hosts.try_next().await? {
        let header = signal.header();
        if header.sender().is_none_or(|name| name.as_str() != owner) {
            continue;
        }
        match header.member().map(|name| name.as_str()) {
            Some("StatusNotifierHostRegistered") => return Ok(Some(true)),
            Some("StatusNotifierHostUnregistered") => return Ok(Some(false)),
            _ => {}
        }
    }
    Ok(None)
}

async fn register(bus: &Connection, owner: &str) -> zbus::Result<bool> {
    let service = bus
        .unique_name()
        .expect("session bus assigns a unique name");
    bus.call_method(
        Some(owner),
        WATCHER_PATH,
        Some(WATCHER),
        "RegisterStatusNotifierItem",
        &service.as_str(),
    )
    .await?;
    let reply = bus
        .call_method(
            Some(owner),
            WATCHER_PATH,
            Some(PROPERTIES),
            "Get",
            &(WATCHER, "IsStatusNotifierHostRegistered"),
        )
        .await?;
    Ok(matches!(reply.body().deserialize()?, Variant::Bool(true)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tray::TrayAvailability::{Available, Unavailable};
    use std::process::Stdio;
    use tokio::{
        io::{AsyncBufReadExt, BufReader},
        process::Command,
        sync::mpsc,
        time::timeout,
    };

    const LIMIT: Duration = Duration::from_secs(3);

    #[test]
    fn only_a_live_watcher_and_verified_host_can_hide_the_companion() {
        let mut state = WatcherState::new(String::new());
        state.host_changed(true);
        assert!(!state.needs_registration());
        assert_eq!(state.availability(), Unavailable);

        let mut state = WatcherState::new(":1.12".into());
        assert!(state.needs_registration());
        state.registered(false);
        assert_eq!(state.availability(), Unavailable);
        state.host_changed(true);
        assert!(state.needs_registration());
        assert_eq!(state.availability(), Unavailable);
        state.registered(true);
        assert_eq!(state.availability(), Available);
        state.host_changed(false);
        assert_eq!(state.availability(), Unavailable);

        state.host_changed(true);
        state.host_changed(false);
        state.registered(true);
        assert_eq!(state.availability(), Unavailable);
    }

    struct Watcher {
        registrations: mpsc::Sender<String>,
        host: watch::Receiver<bool>,
    }

    #[zbus::interface(name = "org.kde.StatusNotifierWatcher")]
    impl Watcher {
        fn register_status_notifier_item(&self, service: &str) {
            self.registrations.try_send(service.to_owned()).unwrap();
        }

        #[zbus(property)]
        fn is_status_notifier_host_registered(&self) -> bool {
            *self.host.borrow()
        }
    }

    async fn check_item(bus: &Connection, service: &str) {
        use std::collections::HashMap;
        use zbus::OwnedVariant;

        let reply = bus
            .call_method(
                Some(service),
                "/StatusNotifierItem",
                Some(PROPERTIES),
                "GetAll",
                &"org.kde.StatusNotifierItem",
            )
            .await
            .unwrap();
        let mut properties: HashMap<String, OwnedVariant> = reply.body().deserialize().unwrap();
        for (key, value) in [
            ("Category", "ApplicationStatus"),
            ("Id", "fountaindive"),
            (
                "Title",
                Snapshot::from(&QuickPanel::default()).title.as_str(),
            ),
            ("Status", "Active"),
            ("IconName", ""),
            ("OverlayIconName", ""),
            ("AttentionIconName", ""),
            ("AttentionAccessibleDesc", ""),
        ] {
            assert_eq!(<&str>::try_from(&properties[key]).unwrap(), value);
        }
        assert!(!bool::try_from(&properties["ItemIsMenu"]).unwrap());
        assert_eq!(
            <&ObjectPath>::try_from(&properties["Menu"])
                .unwrap()
                .as_str(),
            "/NO_DBUSMENU"
        );
        assert_eq!(
            properties["ToolTip"].value_signature().to_string(),
            "(sa(iiay)ss)"
        );
        let pixmaps =
            Vec::<(i32, i32, Vec<u8>)>::try_from(properties.remove("IconPixmap").unwrap()).unwrap();
        let (w, h, bytes) = &pixmaps[0];
        assert_eq!((*w, *h, bytes.len()), (32, 32, 32 * 32 * 4));
        let (pixels, _) = bytes.as_chunks::<4>();
        assert!(pixels.contains(&[255, 0xd9, 0x4e, 0x28]));
        assert_eq!(pixels[0], [0; 4]);
    }

    async fn check_actions(bus: &Connection, service: &str, tray: &dyn TrayHost) {
        use futures::StreamExt;
        let mut actions = tray.actions();
        let mut signals = MessageStream::for_match_rule(
            MatchRule::builder()
                .msg_type(Type::Signal)
                .interface("org.kde.StatusNotifierItem")
                .path(ITEM_PATH)
                .build()
                .unwrap(),
            bus,
            None,
        )
        .await
        .unwrap();
        let mut panel = QuickPanel {
            permission_pending: true,
            active_jobs: 2,
            active_route: Some("llama / local".into()),
            last_trace: Some((uuid::Uuid::new_v4(), 88)),
            ..QuickPanel::default()
        };
        panel.settings.locale = crate::i18n::Locale::ZhCn;
        panel.settings.muted = true;
        tray.update(panel.clone()).unwrap();
        for member in ["NewTitle", "NewToolTip", "NewStatus"] {
            let message = timeout(LIMIT, signals.try_next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(message.header().member().unwrap().as_str(), member);
            if member == "NewStatus" {
                assert_eq!(
                    message.body().deserialize::<String>().unwrap(),
                    "NeedsAttention"
                );
            }
        }
        let reply = bus
            .call_method(
                Some(service),
                ITEM_PATH,
                Some(PROPERTIES),
                "GetAll",
                &"org.kde.StatusNotifierItem",
            )
            .await
            .unwrap();
        let mut properties: std::collections::HashMap<String, zbus::OwnedVariant> =
            reply.body().deserialize().unwrap();
        assert_eq!(
            <&str>::try_from(&properties["Status"]).unwrap(),
            "NeedsAttention"
        );
        type Tip = (String, IconPixmap, String, String);
        let (_, _, title, body) = Tip::try_from(properties.remove("ToolTip").unwrap()).unwrap();
        assert!(title.ends_with(panel.status_label()));
        assert_eq!(body, panel.tray_tooltip());
        tray.update(panel.clone()).unwrap();
        for method in ["Activate", "SecondaryActivate", "ContextMenu"] {
            bus.call_method(
                Some(service),
                "/StatusNotifierItem",
                Some("org.kde.StatusNotifierItem"),
                method,
                &(-24i32, 45i32),
            )
            .await
            .unwrap();
            assert_eq!(
                timeout(LIMIT, actions.next()).await.unwrap(),
                Some(PanelAction::TogglePanel)
            );
        }
        panel.permission_pending = false;
        tray.update(panel.clone()).unwrap();
        let message = timeout(LIMIT, signals.try_next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(message.header().member().unwrap().as_str(), "NewStatus");
        assert_eq!(message.body().deserialize::<String>().unwrap(), "Active");
        bus.call_method(
            Some(service),
            ITEM_PATH,
            Some("org.kde.StatusNotifierItem"),
            "SecondaryActivate",
            &(0i32, 0i32),
        )
        .await
        .unwrap();
        assert_eq!(
            timeout(LIMIT, actions.next()).await.unwrap(),
            panel.replay_action()
        );
    }

    async fn set_host(bus: &Connection, host: &watch::Sender<bool>, present: bool) {
        host.send(present).unwrap();
        let member = if present {
            "StatusNotifierHostRegistered"
        } else {
            "StatusNotifierHostUnregistered"
        };
        bus.emit_signal(None::<&str>, WATCHER_PATH, WATCHER, member, &())
            .await
            .unwrap();
    }

    async fn expect(state: &mut watch::Receiver<TrayAvailability>, expected: TrayAvailability) {
        timeout(LIMIT, state.wait_for(|s| *s == expected))
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn no_bus_keeps_the_companion_visible() {
        let tray = start_on(Builder::address("unix:path=/dev/null"));
        let mut state = tray.availability();
        assert!(
            timeout(LIMIT, state.wait_for(|s| *s == Available))
                .await
                .unwrap()
                .is_err()
        );
        assert_eq!(*state.borrow(), Unavailable);
    }

    // Use a private bus so that losing a watcher or the entire bus never
    // affects a real desktop. Builder::address keeps the test process isolated.
    #[tokio::test]
    async fn tray_tracks_watcher_host_and_connection() {
        let mut daemon = match Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
        {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            child => child.unwrap(),
        };
        let mut address = String::new();
        BufReader::new(daemon.stdout.take().unwrap())
            .read_line(&mut address)
            .await
            .unwrap();
        let address = address.trim();
        let (tx, mut items) = mpsc::channel(8);
        let (host, rx) = watch::channel(true);
        let watcher = Builder::address(address)
            .method_timeout(LIMIT)
            .serve_at(
                "/StatusNotifierWatcher",
                Watcher {
                    registrations: tx,
                    host: rx,
                },
            )
            .name("org.kde.StatusNotifierWatcher")
            .build()
            .await
            .unwrap();
        let tray = start_on(Builder::address(address));
        let mut state = tray.availability();
        let service = timeout(LIMIT, items.recv()).await.unwrap().unwrap();
        assert!(service.starts_with(':'));
        expect(&mut state, Available).await;
        check_item(&watcher, &service).await;
        check_actions(&watcher, &service, &*tray).await;

        set_host(&watcher, &host, false).await;
        expect(&mut state, Unavailable).await;
        set_host(&watcher, &host, true).await;
        assert_eq!(
            timeout(LIMIT, items.recv()).await.unwrap().unwrap(),
            service
        );
        expect(&mut state, Available).await;

        watcher.release_name(WATCHER).await.unwrap();
        expect(&mut state, Unavailable).await;
        host.send(false).unwrap();
        watcher.request_name(WATCHER).await.unwrap();
        assert_eq!(
            timeout(LIMIT, items.recv()).await.unwrap().unwrap(),
            service
        );
        assert!(
            timeout(Duration::from_millis(100), state.changed())
                .await
                .is_err()
        );
        set_host(&watcher, &host, true).await;
        assert_eq!(
            timeout(LIMIT, items.recv()).await.unwrap().unwrap(),
            service
        );
        expect(&mut state, Available).await;

        let title = watcher
            .call_method(
                Some(service.as_str()),
                ITEM_PATH,
                Some(PROPERTIES),
                "Get",
                &("org.kde.StatusNotifierItem", "Title"),
            )
            .await
            .unwrap();
        let title = title.body().deserialize::<zbus::OwnedVariant>().unwrap();
        let mut current = QuickPanel::default();
        current.settings.locale = crate::i18n::Locale::ZhCn;
        assert_eq!(
            <&str>::try_from(&title).unwrap(),
            Snapshot::from(&current).title
        );
        let surviving = state.clone();
        drop(tray);
        timeout(LIMIT, state.changed()).await.unwrap().unwrap_err();
        drop(surviving);
        daemon.kill().await.unwrap();
    }
}
