use std::{
    collections::VecDeque,
    sync::{Arc, Mutex as SyncMutex},
    time::Duration,
};

use anyhow::{Result, anyhow};
use serde_json::{Value, json};
use tokio::{
    sync::{Mutex, mpsc, oneshot},
    time::{Instant, interval, sleep, sleep_until},
};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::{
    config::{Camera, EventTransport, PtzMode},
    hub::Hub,
    onvif::{Onvif, events::PushRoutes},
    reolink::{self, control::Control, ptz, wire::Device},
};

#[derive(Clone)]
pub struct CameraTask {
    pub last_identity: Option<String>,
    pub recovery: tokio::sync::watch::Receiver<crate::addresses::RecoverySettings>,
    pub config: Camera,
    pub onvif: Option<Onvif>,
    pub baichuan: Option<Device>,
    pub advertise: Option<Url>,
    pub webhook: Option<Url>,
    pub cgi_webhook: Option<reolink::cgi::Webhook>,
    pub routes: PushRoutes,
    pub hub: Arc<Hub>,
    pub stop: CancellationToken,
}

#[derive(Clone)]
pub struct ControlHandle {
    commands: mpsc::Sender<Command>,
    stops: mpsc::Sender<Command>,
    movement: Arc<SyncMutex<CancellationToken>>,
}

struct Command {
    control: Control,
    replay_id: Option<String>,
    reply: oneshot::Sender<Value>,
    correlation_id: String,
    expires: Instant,
    cancel_move: CancellationToken,
}

struct PresetReturn {
    deadline: Instant,
    preset_id: u32,
    cancel_move: CancellationToken,
    correlation_id: String,
}

impl PresetReturn {
    async fn due(pending: &mut Option<Self>) -> Option<Self> {
        sleep_until(pending.as_ref()?.deadline).await;
        pending.take()
    }
}

impl ControlHandle {
    pub fn enqueue(
        &self,
        control: Control,
        replay_id: Option<String>,
        correlation_id: String,
    ) -> std::result::Result<oneshot::Receiver<Value>, (&'static str, anyhow::Error)> {
        control
            .validate()
            .map_err(|error| ("CONTROL_VALIDATION_FAILED", error))?;
        let (reply, rx) = oneshot::channel();
        let stop = control.ptz_action().is_some_and(ptz::Action::stop);
        let mut movement = self.movement.lock().unwrap();
        let command = Command {
            control,
            replay_id,
            reply,
            correlation_id,
            expires: Instant::now() + Duration::from_secs(15),
            cancel_move: movement.child_token(),
        };
        let sender = if stop { &self.stops } else { &self.commands };
        sender.try_send(command).map_err(|_| {
            (
                "CONTROL_QUEUE_UNAVAILABLE",
                anyhow!("camera command queue unavailable"),
            )
        })?;
        if stop {
            // Stop also cancels older queued movements so they cannot start after it.
            movement.cancel();
            *movement = CancellationToken::new();
        }
        Ok(rx)
    }
}

impl CameraTask {
    pub fn start(
        self,
        enrollment: Option<CancellationToken>,
    ) -> (ControlHandle, impl Future<Output = ()> + Send) {
        let (commands, rx) = mpsc::channel(12);
        let (stops, stop_rx) = mpsc::channel(4);
        let controller = ControlHandle {
            commands,
            stops,
            movement: Arc::new(SyncMutex::new(CancellationToken::new())),
        };
        let task = async move {
            let (selected, mut changes) = tokio::sync::watch::channel(None);
            let monitor = self.monitor_addresses(selected);
            let work = async {
                if self.config.host.values().len() > 1 {
                    tokio::select! {
                        _ = self.stop.cancelled() => return,
                        _ = changes.wait_for(|selected| selected.is_some()) => (),
                    }
                }
                if let (Some(activation), Some(device)) = (&enrollment, &self.baichuan) {
                    tokio::select! {
                        _ = self.stop.cancelled() => return,
                        _ = activation.cancelled() => (),
                        _ = async {
                            if crate::api::factory_setup_pending(device).await {
                                self.hub.availability(&self.config.id, None, "awaiting_enrollment");
                                activation.cancelled().await;
                            }
                        } => (),
                    }
                }
                let settings_lock = Mutex::new(());
                let capabilities = SyncMutex::new(ptz::Capabilities::new(
                    if self.baichuan.is_none() || self.config.ptz == PtzMode::Disabled {
                        "disabled"
                    } else {
                        "pending"
                    },
                ));
                self.hub.section(
                    &self.config.id,
                    "capabilities",
                    "ptz",
                    capabilities.lock().unwrap().snapshot(),
                );
                tokio::join!(
                    self.network_workers(changes, &settings_lock, &capabilities),
                    self.controls(rx, stop_rx, &settings_lock, &capabilities),
                );
            };
            tokio::join!(monitor, work);
        };
        (controller, task)
    }

    async fn monitor_addresses(&self, selected: tokio::sync::watch::Sender<Option<usize>>) {
        let hosts = &self.config.host;
        let count = hosts.values().len();
        if count == 1 {
            return;
        }
        let id = &self.config.id;
        let port = match self.config.event_transport {
            EventTransport::OnvifPull | EventTransport::OnvifPush => self.config.onvif_port,
            _ => self.config.baichuan_port.or(self.config.onvif_port),
        }
        .expect("validated camera transport");
        let mut settings = self.recovery.clone();
        let mut identity = self.last_identity.clone();
        let mut active = None;
        let mut interval = settings.borrow().default_seconds;
        let mut next_recovery = Instant::now();
        let mut last_report = None;
        loop {
            if let Some(observed) = self.hub.identity(id) {
                identity = Some(observed.value);
            }
            let seconds = settings.borrow_and_update().seconds(identity.as_deref());
            if seconds != interval {
                interval = seconds;
                next_recovery = Instant::now() + Duration::from_secs(u64::from(seconds));
            }
            let recover = active.is_some_and(|i| i > 0) && Instant::now() >= next_recovery;
            let next = tokio::select! {
                _ = self.stop.cancelled() => return,
                result = crate::addresses::choose(count, active, recover, |i| self.reachable(i,port,active,identity.as_deref())) => result,
            };
            let changed = next != active;
            if changed {
                if active.is_some() {
                    // Drop the binding before any new request can use a different endpoint.
                    self.hub.identify(id, None);
                }
                if let Some(i) = next {
                    hosts.select(i);
                }
                if let Some(i) = next {
                    let fallback = i > 0;
                    self.hub.diagnostics.log("camera::addresses",
                        if fallback {"CAMERA_ADDRESS_FALLBACK"} else {"CAMERA_ADDRESS_SELECTED"},
                        if fallback {"warn"} else {"info"},None,
                        json!({"cameraId":id,"address":hosts.values()[i],"index":i,"previousIndex":active,"recoverySeconds":seconds}));
                }
                selected.send_replace(next);
                active = next;
            }
            if changed || recover {
                next_recovery = Instant::now() + Duration::from_secs(u64::from(seconds));
            }
            if last_report != Some((active, seconds)) {
                self.hub.address_route(id,json!({"index":active,"address":active.map(|i|&hosts.values()[i]),"count":count,"recoverySeconds":seconds}));
                if active.is_none() {
                    self.hub.availability(id, None, "addresses_unreachable");
                }
                last_report = Some((active, seconds));
            }
            let mut wake = Instant::now() + Duration::from_secs(3);
            if active.is_some_and(|i| i > 0) {
                wake = wake.min(next_recovery);
            }
            tokio::select! {
                _ = self.stop.cancelled() => return,
                _ = settings.changed() => (),
                _ = tokio::time::sleep_until(wake) => (),
            }
        }
    }

    async fn reachable(
        &self,
        index: usize,
        port: u16,
        active: Option<usize>,
        identity: Option<&str>,
    ) -> bool {
        let hosts = &self.config.host;
        let mut available = hosts.reachable(index, port).await;
        if !available
            && self.config.event_transport == EventTransport::Auto
            && let Some(secondary) = self.config.onvif_port.filter(|p| *p != port)
        {
            available = hosts.reachable(index, secondary).await;
        }
        if !available || Some(index) == active {
            return available;
        }
        let Some(expected) = identity else {
            return true;
        };
        let address = &hosts.values()[index];
        let onvif = self.onvif.as_ref().map(|client| client.at(address));
        let device = self.baichuan.clone().map(|mut device| {
            device.host = address.as_str().into();
            device
        });
        let identity = crate::identity::read(onvif.as_ref(), device.as_ref(), self.config.channel);
        matches!(tokio::time::timeout(Duration::from_secs(10),identity).await,
            Ok(Ok(Some(hardware))) if hardware.value == expected || hardware.serial_alias.as_deref() == Some(expected))
    }

    async fn network_workers(
        &self,
        mut changes: tokio::sync::watch::Receiver<Option<usize>>,
        lock: &Mutex<()>,
        caps: &SyncMutex<ptz::Capabilities>,
    ) {
        if self.config.host.values().len() == 1 {
            tokio::join!(self.events(), self.discovery(lock, caps), self.metadata());
            return;
        }
        while !self.stop.is_cancelled() {
            let selection = *changes.borrow_and_update();
            if let Some(index) = selection {
                let address = &self.config.host.values()[index];
                let mut worker = self.clone();
                worker.onvif = self.onvif.as_ref().map(|client| client.at(address));
                if let Some(device) = &mut worker.baichuan {
                    device.host = address.as_str().into();
                }
                if let Some(webhook) = &mut worker.cgi_webhook {
                    webhook.hosts = address.as_str().into();
                }
                worker.stop = self.stop.child_token();
                let network = async {
                    tokio::join!(
                        worker.events(),
                        worker.discovery(lock, caps),
                        worker.metadata()
                    );
                };
                tokio::pin!(network);
                tokio::select! {
                    _ = &mut network => return,
                    _ = self.stop.cancelled() => (),
                    _ = changes.changed() => (),
                }
                worker.stop.cancel();
                network.await;
            } else {
                tokio::select! {
                    _ = self.stop.cancelled() => return,
                    _ = changes.changed() => (),
                }
            }
        }
    }

    async fn events(&self) {
        let id = &self.config.id;
        let mode = self.config.event_transport;
        self.hub.availability(id, None, "starting");
        while !self.stop.is_cancelled() {
            if let Some(onvif) = &self.onvif
                && mode != EventTransport::Baichuan
            {
                let endpoint = tokio::select! {
                    _ = self.stop.cancelled() => break,
                    endpoint = onvif.event_endpoint() => endpoint,
                };
                if let Some(base) = &self.advertise
                    && matches!(mode, EventTransport::Auto | EventTransport::OnvifPush)
                {
                    let result = onvif
                        .run_push(&endpoint, base, &self.routes, id, &self.hub, &self.stop)
                        .await;
                    self.disconnected("onvif", "ONVIF_PUSH_ENDED", result);
                }
                if !self.stop.is_cancelled()
                    && matches!(mode, EventTransport::Auto | EventTransport::OnvifPull)
                {
                    let result = onvif.run_pull(&endpoint, id, &self.hub, &self.stop).await;
                    self.disconnected("onvif", "ONVIF_PULL_ENDED", result);
                }
            }
            if !self.stop.is_cancelled()
                && matches!(mode, EventTransport::Auto | EventTransport::Baichuan)
                && let Some(device) = &self.baichuan
            {
                let result = reolink::events::run(device, id, &self.hub, &self.stop).await;
                self.disconnected("baichuan", "BAICHUAN_EVENTS_ENDED", result);
            }
            tokio::select! {
                _ = self.stop.cancelled() => break,
                _ = sleep(Duration::from_secs(15)) => {}
            }
        }
        self.hub.availability(id, None, "bridge_stopping");
    }

    fn disconnected(&self, source: &'static str, key: &str, result: Result<()>) {
        self.hub.clear_source(&self.config.id, source);
        self.hub.availability(
            &self.config.id,
            None,
            if self.stop.is_cancelled() {
                "bridge_stopping"
            } else {
                "event_transport_unavailable"
            },
        );
        if let Err(error) = result {
            self.hub.diagnostics.error(
                "camera::events",
                key,
                None,
                json!({"cameraId": self.config.id}),
                Some(error),
            );
        }
    }

    async fn discovery(&self, lock: &Mutex<()>, ptz: &SyncMutex<ptz::Capabilities>) {
        let mut refresh = interval(Duration::from_secs(120));
        refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = self.stop.cancelled() => return,
                _ = refresh.tick() => {},
            }
            let identity = tokio::select! {
                _ = self.stop.cancelled() => return,
                result = crate::identity::read(self.onvif.as_ref(), self.baichuan.as_ref(), self.config.channel) => result,
            };
            if identity
                .as_ref()
                .is_err_and(crate::reolink::retry::transient)
            {
                refresh.reset_after(Duration::from_secs(10));
            }
            self.hub.report_identity(&self.config.id, identity);
            let onvif = async {
                if let Some(onvif) = &self.onvif {
                    let discovery = onvif.discover().await;
                    if let Some(info) = discovery.info {
                        self.hub.section(&self.config.id, "info", "onvif", info);
                    }
                    if let Some(rules) = discovery.rules {
                        self.hub
                            .section(&self.config.id, "rules", "onvif", json!(rules));
                    }
                    self.hub.section(
                        &self.config.id,
                        "capabilities",
                        "onvif",
                        discovery.capabilities,
                    );
                }
            };
            let baichuan = async {
                if let Some(device) = &self.baichuan {
                    let _guard = lock.lock().await;
                    if let Err(error) = reolink::discover(
                        device,
                        self.webhook.as_ref(),
                        &self.config.id,
                        &self.hub,
                        self.config.ptz,
                        ptz,
                    )
                    .await
                    {
                        self.hub.diagnostics.error(
                            "camera::discovery",
                            "BAICHUAN_DISCOVERY_FAILED",
                            None,
                            json!({"cameraId": self.config.id}),
                            Some(error),
                        );
                    }
                }
            };
            let cgi_webhook = async {
                if let Some(webhook) = &self.cgi_webhook {
                    let status = webhook.configure().await;
                    if status["verified"] != true {
                        self.hub.diagnostics.error(
                            "camera::discovery",
                            "CGI_WEBHOOK_SETUP_FAILED",
                            None,
                            json!({"cameraId": self.config.id}),
                            None,
                        );
                    }
                    self.hub
                        .section(&self.config.id, "capabilities", "native_webhook", status);
                }
            };
            tokio::select! {
                _ = self.stop.cancelled() => return,
                _ = async { tokio::join!(onvif, baichuan, cgi_webhook); } => {},
            }
        }
    }

    async fn controls(
        &self,
        mut rx: mpsc::Receiver<Command>,
        mut stops: mpsc::Receiver<Command>,
        lock: &Mutex<()>,
        capabilities: &SyncMutex<ptz::Capabilities>,
    ) {
        let mut recent: VecDeque<(String, Control, Value)> = VecDeque::new();
        let mut renew = interval(Duration::from_secs(crate::spotlight::RENEW_SECONDS));
        renew.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut renewal_failed = false;
        let mut preset_return = None;
        loop {
            let Some(request) = (tokio::select! {
                biased;
                _ = self.stop.cancelled() => None,
                Some(command) = stops.recv() => {
                    preset_return = None;
                    Some(command)
                }
                Some(due) = PresetReturn::due(&mut preset_return) => {
                    let action = ptz::Action::GotoPreset {
                        preset_id: due.preset_id,
                        return_after: None,
                        return_to: None,
                    };
                    if let Err((key, error)) = self.apply_ptz(capabilities, &action, &due.cancel_move).await {
                        self.hub.diagnostics.error("camera::ptz_return", key, Some(due.correlation_id),
                            json!({"cameraId":self.config.id,"presetId":due.preset_id}), Some(error));
                    }
                    continue;
                }
                _ = renew.tick() => {
                    let hardware = self.hub.identity(&self.config.id);
                    if let (Some(device), Some(hardware)) = (&self.baichuan, hardware)
                        && self.hub.spotlights.is_held(&hardware.value) {
                        let _guard = lock.lock().await;
                        let result = reolink::control::apply(device, &Control::SpotlightHold {}, Some(&hardware.value), &self.hub.spotlights).await;
                        match result {
                            Ok((section, state, _)) => {
                                self.hub.section(&self.config.id, "state/settings", section, state);
                                renewal_failed = false;
                            }
                            Err(error) if !renewal_failed => {
                                self.hub.diagnostics.error("camera::spotlight", "CONTROL_WRITE_OR_READBACK_FAILED", None,
                                    json!({"cameraId":self.config.id,"operation":"renew held spotlight"}), Some(error));
                                renewal_failed = true;
                            }
                            Err(_) => (),
                        }
                    } else { renewal_failed = false; }
                    continue;
                }
                command = rx.recv() => command,
            }) else {
                break;
            };
            if !request.control.ptz_action().is_some_and(ptz::Action::stop)
                && let Some(id) = &request.replay_id
                && let Some((_, command, reply)) =
                    recent.iter().find(|(previous, _, _)| previous == id)
            {
                let reply = if command == &request.control {
                    reply.clone()
                } else {
                    self.hub.diagnostics.error(
                        "camera::controls",
                        "CONTROL_ID_CONFLICT",
                        Some(request.correlation_id.clone()),
                        json!({"cameraId":self.config.id}),
                        None,
                    )
                };
                let _ = request.reply.send(reply);
                continue;
            }
            if let Some(action) = request.control.ptz_action() {
                let reply = self
                    .ptz_control(&request, capabilities, action, &mut preset_return)
                    .await;
                if action.moves_camera()
                    && let Some(id) = request.replay_id
                {
                    remember(&mut recent, id, request.control, reply.clone());
                }
                let _ = request.reply.send(reply);
                continue;
            }
            let result = async {
                let device = self.baichuan.as_ref().ok_or_else(|| {
                    (
                        "CONTROL_TRANSPORT_DISABLED",
                        anyhow!("Baichuan is disabled for this camera"),
                    )
                })?;
                let _guard = lock.lock().await;
                if self.stop.is_cancelled() || Instant::now() > request.expires {
                    return Err((
                        "CONTROL_EXPIRED",
                        anyhow!("command expired before execution"),
                    ));
                }
                let hardware = self.hub.identity(&self.config.id);
                let uid = hardware
                    .as_ref()
                    .map(|h| h.value.as_str())
                    .or(self.last_identity.as_deref());
                reolink::control::apply(device, &request.control, uid, &self.hub.spotlights)
                    .await
                    .map_err(|error| ("CONTROL_WRITE_OR_READBACK_FAILED", error))
            }
            .await;
            let reply = match result {
                Ok((setting, state, verified)) => {
                    self.hub
                        .section(&self.config.id, "state/settings", setting, state);
                    let snapshot = self
                        .hub
                        .snapshot(&self.config.id, "state/settings")
                        .unwrap();
                    let mut reply = json!({"ok": true, "verified": verified, "state": snapshot.payload[setting]});
                    if !verified {
                        let details = self.hub.diagnostics.error(
                            "camera::controls",
                            "CONTROL_READBACK_UNVERIFIED",
                            Some(request.correlation_id.clone()),
                            json!({"cameraId":self.config.id}),
                            None,
                        );
                        reply["warning"] = details["error"].clone();
                        reply["errorKey"] = details["errorKey"].clone();
                        reply["errorCode"] = details["errorCode"].clone();
                        reply["correlation_id"] = details["correlation_id"].clone();
                    }
                    reply
                }
                Err((key, error)) => {
                    let status = error
                        .downcast_ref::<reolink::wire::Rejected>()
                        .filter(|e| {
                            e.command() == 320
                                && matches!(e.status(), 400 | 401 | 403 | 404 | 405 | 409 | 422)
                        })
                        .map(|e| e.status());
                    let mut context = json!({"cameraId":self.config.id});
                    if let Some(status) = status {
                        context["cameraStatus"] = json!(status);
                    }
                    let mut reply = self.hub.diagnostics.error(
                        "camera::controls",
                        if status.is_some() {
                            "CONTROL_TIME_LAPSE_REJECTED"
                        } else {
                            key
                        },
                        Some(request.correlation_id),
                        context,
                        Some(error),
                    );
                    if let Some(status) = status {
                        reply["cameraStatus"] = json!(status);
                    }
                    reply
                }
            };
            if let Some(id) = request.replay_id {
                remember(&mut recent, id, request.control, reply.clone());
            }
            let _ = request.reply.send(reply);
        }
    }

    async fn ptz_control(
        &self,
        request: &Command,
        capabilities: &SyncMutex<ptz::Capabilities>,
        action: &ptz::Action,
        preset_return: &mut Option<PresetReturn>,
    ) -> Value {
        let outcome = if self.stop.is_cancelled() || Instant::now() > request.expires {
            Err((
                "PTZ_REQUEST_EXPIRED",
                anyhow!("PTZ command expired before execution"),
            ))
        } else {
            self.apply_ptz(capabilities, action, &request.cancel_move)
                .await
        };
        match outcome {
            Ok(outcome) => {
                if action.moves_camera() {
                    *preset_return =
                        outcome
                            .preset_return
                            .map(|(deadline, preset_id)| PresetReturn {
                                deadline,
                                preset_id,
                                cancel_move: request.cancel_move.clone(),
                                correlation_id: request.correlation_id.clone(),
                            });
                }
                if let Some(status) = outcome.status {
                    self.hub
                        .section(&self.config.id, "state/ptz", "position", status);
                }
                let result = self.hub.redacted(outcome.result);
                json!({"ok": true, "verified": outcome.verified, "result": result})
            }
            Err((key, error)) => self.hub.diagnostics.error(
                "camera::ptz_control",
                key,
                Some(request.correlation_id.clone()),
                json!({"cameraId":self.config.id}),
                Some(error),
            ),
        }
    }

    async fn apply_ptz(
        &self,
        capabilities: &SyncMutex<ptz::Capabilities>,
        action: &ptz::Action,
        cancel_move: &CancellationToken,
    ) -> std::result::Result<ptz::Outcome, ptz::Failure> {
        let device = self.baichuan.as_ref().ok_or_else(|| {
            (
                "PTZ_TRANSPORT_DISABLED",
                anyhow!("Baichuan is disabled for this camera"),
            )
        })?;
        if action.moves_camera() && cancel_move.is_cancelled() {
            return Err((
                "PTZ_QUEUED_MOVE_CANCELLED",
                anyhow!("PTZ command was cancelled before execution"),
            ));
        }
        // Read-only discovery uses an independent session so it cannot delay Stop.
        let selected = capabilities.lock().unwrap().clone();
        ptz::apply(device, &selected, action, &self.stop, cancel_move).await
    }

    async fn metadata(&self) {
        let id = &self.config.id;
        let config = &self.config.coordinates;
        if !config.allow_video_stream {
            self.hub.section(
                id,
                "capabilities",
                "coordinate_stream",
                json!({"enabled": false}),
            );
            return;
        }
        while !self.stop.is_cancelled() {
            if config.rtsp_url.is_none()
                && let Some(device) = &self.baichuan
            {
                let result = reolink::metadata::run(device, id, &self.hub, &self.stop).await;
                if let Err(error) = result {
                    self.hub.diagnostics.error(
                        "camera::metadata",
                        "BAICHUAN_METADATA_ENDED",
                        None,
                        json!({"cameraId": id}),
                        Some(error),
                    );
                }
            }
            if !self.stop.is_cancelled()
                && let Some(onvif) = &self.onvif
            {
                let result = async {
                    let stream = onvif.metadata_stream(config.rtsp_url.clone()).await?;
                    onvif
                        .stream_metadata(stream, id, &self.hub, &self.stop)
                        .await
                }
                .await;
                if let Err(error) = result {
                    self.hub.diagnostics.error(
                        "camera::metadata",
                        "ONVIF_METADATA_ENDED",
                        None,
                        json!({"cameraId": id}),
                        Some(error),
                    );
                }
            }
            self.hub.section(
                id,
                "capabilities",
                "coordinate_stream",
                json!({"enabled": true, "connected": false}),
            );
            tokio::select! {
                _ = self.stop.cancelled() => break,
                _ = sleep(Duration::from_secs(30)) => {}
            }
        }
    }
}

fn remember(
    recent: &mut VecDeque<(String, Control, Value)>,
    id: String,
    command: Control,
    reply: Value,
) {
    if recent.len() >= 128 {
        recent.pop_front();
    }
    recent.push_back((id, command, reply));
}
