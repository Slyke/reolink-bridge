#![cfg(unix)]

#[path = "support/baichuan.rs"]
mod baichuan;

use std::{
    net::{SocketAddr, TcpListener as StdListener},
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Router,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{SinkExt, StreamExt};
use image::{ImageFormat, Rgb, RgbImage, codecs::jpeg::JpegEncoder};
use rumqttc::v5::{
    AsyncClient, Event, MqttOptions,
    mqttbytes::{
        QoS,
        v5::{Packet, Publish},
    },
};
use serde_json::{Value, json};
use tokio::{
    net::{TcpListener, TcpStream},
    process::Command,
    sync::{mpsc, oneshot},
    time::{sleep, timeout},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};

const WS_TOKEN: &str = "fixture-websocket-token-for-loopback";
const WEBHOOK_TOKEN: &str = "fixture-native-webhook-token";
const PERSON_TOPIC: &str = "tns1:RuleEngine/MyRuleDetector/PeopleDetect";
const VENDOR_TOPIC: &str = "tns1:RuleEngine/FutureDetector/ParcelMoved";
const BROKER_PACKET_LIMIT: usize = 14_000;

struct Fixture {
    addr: SocketAddr,
    consumer: Mutex<Option<String>>,
    renewals: AtomicUsize,
    unsubscribes: AtomicUsize,
    delivered: mpsc::UnboundedSender<Value>,
    wui_deliveries: Mutex<Vec<Value>>,
}

async fn soap(State(fixture): State<Arc<Fixture>>, body: String) -> Response {
    let doc = roxmltree::Document::parse(&body).unwrap();
    let operation = doc
        .descendants()
        .find(|n| n.has_tag_name("Body"))
        .unwrap()
        .children()
        .find(roxmltree::Node::is_element)
        .unwrap()
        .tag_name()
        .name();
    let response = match operation {
        "GetServices" => return StatusCode::OK.into_response(),
        "GetCapabilities" => format!("<GetCapabilitiesResponse><Capabilities><Events><XAddr>http://{}/onvif/event_service</XAddr></Events></Capabilities></GetCapabilitiesResponse>", fixture.addr),
        "GetDeviceInformation" => "<GetDeviceInformationResponse><Manufacturer>Reolink</Manufacturer><Model>Test Camera</Model></GetDeviceInformationResponse>".into(),
        "GetEventProperties" => "<GetEventPropertiesResponse><TopicSet><Motion/></TopicSet></GetEventPropertiesResponse>".into(),
        "GetServiceCapabilities" => "<GetServiceCapabilitiesResponse><Capabilities MaxPullPoints=\"2\"/></GetServiceCapabilitiesResponse>".into(),
        "GetProfiles" => "<GetProfilesResponse><Profiles token=\"sub\"><VideoAnalyticsConfiguration token=\"fixture-analytics\"/></Profiles></GetProfilesResponse>".into(),
        "GetRules" => r#"<GetRulesResponse><Rule Name="000" Type="CellMotionDetector"><Parameters>
            <SimpleItem Name="Enable" Value="true"/><ElementItem Name="Layout"><Grid Columns="80" Rows="45"/></ElementItem>
            </Parameters></Rule></GetRulesResponse>"#.into(),
        "Subscribe" => {
            let consumer = doc.descendants().find(|n| n.has_tag_name("ConsumerReference")).unwrap()
                .descendants().find(|n| n.has_tag_name("Address")).unwrap().text().unwrap();
            *fixture.consumer.lock().unwrap() = Some(consumer.into());
            format!("<SubscribeResponse><SubscriptionReference><wsa:Address>http://{}/subscription</wsa:Address>\
                <wsa:ReferenceParameters><r:Id>fixture</r:Id></wsa:ReferenceParameters></SubscriptionReference>\
                <TerminationTime>PT3S</TerminationTime></SubscribeResponse>", fixture.addr)
        }
        "Renew" | "Unsubscribe" => {
            let reference = doc.descendants().find(|n| n.has_tag_name(("urn:fixture-ref", "Id"))).unwrap();
            assert_eq!(reference.text(), Some("fixture"));
            assert_eq!(reference.attribute(("http://www.w3.org/2005/08/addressing", "IsReferenceParameter")), Some("true"));
            if operation == "Renew" {
                fixture.renewals.fetch_add(1, Ordering::SeqCst);
                "<RenewResponse><TerminationTime>PT3S</TerminationTime></RenewResponse>".into()
            } else {
                fixture.unsubscribes.fetch_add(1, Ordering::SeqCst);
                "<UnsubscribeResponse/>".into()
            }
        }
        _ => return StatusCode::NOT_IMPLEMENTED.into_response(),
    };
    ([("content-type", "application/soap+xml")], format!(
        r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope" xmlns:wsa="http://www.w3.org/2005/08/addressing" xmlns:r="urn:fixture-ref">
        <s:Body>{response}</s:Body></s:Envelope>"#
    )).into_response()
}

async fn callback(
    State(fixture): State<Arc<Fixture>>,
    axum::Json(event): axum::Json<Value>,
) -> StatusCode {
    fixture.delivered.send(event).unwrap();
    StatusCode::NO_CONTENT
}

async fn slow() -> StatusCode {
    sleep(Duration::from_secs(30)).await;
    StatusCode::NO_CONTENT
}

#[tokio::test]
#[ignore = "requires Mosquitto on PATH"]
async fn local_broker_http_websocket_and_camera_controls() {
    let address = free_address();
    let mqtt = free_address();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("config.json5");
    let (delivered, mut callback_events) = mpsc::unbounded_channel();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fixture = Arc::new(Fixture {
        addr: listener.local_addr().unwrap(),
        consumer: Mutex::new(None),
        renewals: AtomicUsize::new(0),
        unsubscribes: AtomicUsize::new(0),
        delivered,
        wui_deliveries: Mutex::default(),
    });
    let router = Router::new()
        .route("/onvif/{service}", post(soap))
        .route("/subscription", post(soap))
        .route("/callback", post(callback))
        .route(
            "/wui-callback",
            post(
                async |State(f): State<Arc<Fixture>>, axum::Json(event): axum::Json<Value>| {
                    f.wui_deliveries.lock().unwrap().push(event);
                    StatusCode::NO_CONTENT
                },
            )
            .get(async |State(f): State<Arc<Fixture>>| {
                axum::Json(f.wui_deliveries.lock().unwrap().clone())
            }),
        )
        .route("/slow", post(slow))
        .with_state(fixture.clone());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let mut noise: u32 = 1;
    let image = RgbImage::from_fn(2560, 1440, |_, _| {
        noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let [_, red, green, blue] = noise.to_le_bytes();
        Rgb([red, green, blue])
    });
    let mut jpeg = Vec::new();
    JpegEncoder::new(&mut jpeg).encode_image(&image).unwrap();
    let mock = Arc::new(baichuan::Camera {
        jpeg: Some(jpeg),
        ..Default::default()
    });
    // An identity read can lose its connection while other camera services are healthy.
    mock.drop_uid_reply.store(true, Ordering::SeqCst);
    mock.ptz.store(true, Ordering::SeqCst);
    mock.has_spotlight.store(true, Ordering::SeqCst);
    let baichuan_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let baichuan_port = baichuan_listener.local_addr().unwrap().port();
    tokio::spawn(mock.clone().serve(baichuan_listener));

    let broker_path = directory.path().join("mosquitto.conf");
    std::fs::write(
        &broker_path,
        format!(
            "listener {} 127.0.0.1\nallow_anonymous true\nmax_packet_size {BROKER_PACKET_LIMIT}\n",
            mqtt.port()
        ),
    )
    .unwrap();
    let mut broker = Command::new("mosquitto")
        .arg("-c")
        .arg(broker_path)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    until(|| StdListener::bind(mqtt).is_err()).await;
    let (publisher, mut observed) = mqtt_client(mqtt, "early").await;
    let retained_command =
        json!({"id":"preloaded","command":{"setting":"status_led","enabled":true}});
    publisher
        .publish(
            "site/cameras/lab/command/exec",
            QoS::AtLeastOnce,
            true,
            retained_command.to_string(),
        )
        .await
        .unwrap();
    next_mqtt(&mut observed, "site/cameras/lab/command/exec").await;
    let callback_url = format!("http://{}/callback", fixture.addr);
    let wui_callback = format!("http://{}/wui-callback", fixture.addr);
    std::fs::write(&path, json!({
        "mqtt":{"url":format!("mqtt://{mqtt}"),"baseTopic":"site/cameras"},
        "http":{"listen":address.to_string(),"advertiseBaseUrl":format!("http://{address}")},
        "websocket":{"path":"/ws","token":"${FIXTURE_WS}"},
        "cameras":[{"id":"lab","displayName":"Test Camera","host":"127.0.0.1","username":"admin","password":"${FIXTURE_PASSWORD}",
            "onvifPort":fixture.addr.port(),"baichuanPort":baichuan_port,
            "eventTransport":"onvif_push","nativeWebhook":{"token":"${FIXTURE_NATIVE}"}},
            {"id":"fixed","host":"127.0.0.1","username":"admin","password":"${FIXTURE_PASSWORD}",
                "onvifPort":null,"baichuanPort":baichuan_port,"channel":1,"eventTransport":"baichuan"}],
        "api":{"callbackDestinations":[wui_callback]},
        "callbacks":[
            {"id":"slow","url":"${FIXTURE_CALLBACK}","events":["person"]},
            {"id":"good","url":callback_url,"cameras":["lab"],"events":["person"]}
        ]
    }).to_string()).unwrap();
    let mut bridge = Command::new(env!("CARGO_BIN_EXE_reolink-bridge"))
        .arg(&path)
        .env_remove("APP_VERSION")
        .env_remove("APP_BUILD_HASH")
        .env("FIXTURE_WS", WS_TOKEN)
        .env("FIXTURE_PASSWORD", baichuan::PASSWORD)
        .env("FIXTURE_NATIVE", WEBHOOK_TOKEN)
        .env(
            "FIXTURE_CALLBACK",
            format!("http://{}/slow?token=fixture-callback-secret", fixture.addr),
        )
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    until(|| fixture.consumer.lock().unwrap().is_some()).await;

    let url = format!("ws://{address}/ws");
    let error = connect_async(&url).await.unwrap_err();
    assert!(
        matches!(error, tokio_tungstenite::tungstenite::Error::Http(response) if response.status() == 401)
    );
    let mut auth = url.into_client_request().unwrap();
    auth.headers_mut().insert(
        "authorization",
        format!("Bearer {WS_TOKEN}").parse().unwrap(),
    );
    let (mut websocket, _) = connect_async(auth).await.unwrap();
    let reply = request(&mut websocket, json!({"id":"subscribe","op":"subscribe","cameras":["lab"],"events":["person", VENDOR_TOPIC]})).await;
    assert_eq!(reply["ok"], true, "{reply}");
    let consumer = fixture.consumer.lock().unwrap().clone().unwrap();
    let http = reqwest::Client::new();
    let inventory_url = format!("http://{address}/api/inventory");
    assert_eq!(
        http.get(&inventory_url).send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    let until_identity = tokio::time::Instant::now() + Duration::from_secs(8);
    let inventory = loop {
        let raw = http
            .get(&inventory_url)
            .bearer_auth(WS_TOKEN)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .await
            .unwrap();
        let inventory: Value = serde_json::from_str(&raw).unwrap();
        if inventory["cameras"]
            .as_array()
            .is_some_and(|cameras| cameras.iter().all(|c| !c["stableId"].is_null()))
        {
            break inventory;
        }
        assert!(
            tokio::time::Instant::now() < until_identity,
            "identity discovery timed out: {inventory}"
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    };
    assert_eq!(
        inventory["cameras"],
        json!([{"id":"fixed","stableId":"FIXTURE-CHANNEL-1","identitySource":"serial","hardwareSerial":"FIXTURE-CHANNEL-1","previousId":"fixed","active":true},{"id":"lab","displayName":"Test Camera","stableId":"952700FIXTURE0001","identitySource":"uid","hardwareSerial":"FIXTURE-SERIAL","previousId":"lab","active":true}])
    );
    let (status, live) = probe(&http, address, "/livez").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(live["ok"], true);
    assert_eq!(live["service"], "reolink-bridge");
    assert_eq!(live["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(live["buildHash"], "unknown");
    assert!(live.get("checks").is_none());
    wait_for_checks(&http, address, json!({"cameras": false, "mqtt": true})).await;
    let failure = http
        .post(&consumer)
        .body("fixture-invalid")
        .send()
        .await
        .unwrap();
    assert_eq!(failure.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    let returned_id = failure.headers()["x-correlation-id"]
        .to_str()
        .unwrap()
        .to_owned();
    let error: Value = serde_json::from_str(&failure.text().await.unwrap()).unwrap();
    assert_eq!(error["errorKey"], "ONVIF_NOTIFY_TYPE_INVALID");
    assert_eq!(error["correlation_id"], returned_id);
    assert_code(&error);
    notify(
        &http,
        &consumer,
        include_str!("fixtures/notify-initial.xml"),
    )
    .await;
    let (_, initial) = next_mqtt(&mut observed, "site/cameras/lab/state/person").await;
    assert_eq!(initial["active"], false);
    while let Ok(packet) = observed.try_recv() {
        assert_ne!(packet.topic.as_ref(), b"site/cameras/lab/events");
    }
    let (_, mut late) = mqtt_client(mqtt, "late").await;
    let retained = [
        "info",
        "capabilities",
        "availability",
        "rules",
        "state/person",
    ];
    let mut retained_seen = std::collections::BTreeMap::new();
    timeout(Duration::from_secs(8), async {
        while retained_seen.len() < retained.len() {
            let packet = late.recv().await.unwrap();
            let topic = std::str::from_utf8(&packet.topic)
                .unwrap()
                .strip_prefix("site/cameras/lab/")
                .unwrap();
            if retained.contains(&topic) && packet.retain {
                retained_seen.insert(
                    topic.to_owned(),
                    serde_json::from_slice::<Value>(&packet.payload).unwrap(),
                );
            }
            assert_ne!(topic, "events");
        }
    })
    .await
    .unwrap();
    assert_eq!(retained_seen["availability"]["transport"], "onvif_push");
    assert_eq!(retained_seen["rules"]["onvif"][0]["enabled"], true);
    assert_eq!(
        retained_seen["rules"]["onvif"][0]["configuration_id"],
        "fixture-analytics"
    );
    assert_eq!(retained_seen["state/person"]["active"], false);
    wait_for_checks(&http, address, json!({"cameras": true, "mqtt": true})).await;

    for (body, expected) in [
        (include_str!("fixtures/notify-active.xml"), true),
        (include_str!("fixtures/notify-clear.xml"), false),
    ] {
        notify(&http, &consumer, body).await;
        let (retained, event) = next_mqtt(&mut observed, "site/cameras/lab/events").await;
        assert!(!retained);
        assert_eq!(event["active"], expected);
        assert_eq!(event["vendor_topic"], PERSON_TOPIC);
        assert!(event.get("rule_id").is_none());
        assert_eq!(
            next_ws(&mut websocket, |message| message["op"] == "event").await["event"],
            event
        );
        assert_eq!(
            timeout(Duration::from_secs(2), callback_events.recv())
                .await
                .unwrap()
                .unwrap(),
            event
        );
    }

    let edit = json!({"id":"new","url":callback_url,"events":[VENDOR_TOPIC]});
    assert_eq!(
        request(
            &mut websocket,
            json!({"id":"add","op":"callbacks_add","callback":edit})
        )
        .await["ok"],
        true
    );
    assert_eq!(
        request(
            &mut websocket,
            json!({"id":"remove","op":"callbacks_remove","callback_id":"good"})
        )
        .await["ok"],
        true
    );
    let changed = json!({"id":"new","url":callback_url,"cameras":["lab"],"events":[VENDOR_TOPIC]});
    assert_eq!(
        request(
            &mut websocket,
            json!({"id":"edit","op":"callbacks_update","callback":changed})
        )
        .await["ok"],
        true
    );
    let stored: Value = json5::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(stored["callbacks"][1], changed);
    assert_eq!(stored["callbacks"][0]["url"], "${FIXTURE_CALLBACK}");
    assert_eq!(stored["cameras"][0]["password"], "${FIXTURE_PASSWORD}");
    let listed = request(&mut websocket, json!({"id":"list","op":"callbacks_list"})).await;
    assert_eq!(listed["callbacks"].as_array().unwrap().len(), 2);
    assert!(
        listed["callbacks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["id"] == "slow" && item["url"] == "${FIXTURE_CALLBACK}")
    );
    assert!(!listed.to_string().contains("fixture-callback-secret"));
    notify(&http, &consumer, include_str!("fixtures/notify-vendor.xml")).await;
    let (_, vendor) = next_mqtt(&mut observed, "site/cameras/lab/events").await;
    assert_eq!(vendor["vendor_topic"], VENDOR_TOPIC);
    assert_eq!(vendor["objects"][0]["tracking_id"], "42");
    assert!(!vendor.to_string().contains("test-secret"));
    assert_eq!(
        timeout(Duration::from_secs(2), callback_events.recv())
            .await
            .unwrap()
            .unwrap(),
        vendor
    );
    assert_eq!(
        next_ws(&mut websocket, |message| message["op"] == "event").await["event"],
        vendor
    );

    check_ptz(
        &http,
        address,
        &mut websocket,
        &publisher,
        &mut observed,
        &mock,
    )
    .await;

    let before = mock.writes.load(Ordering::SeqCst);
    assert_eq!(before, 0);
    let refused = request(&mut websocket, json!({"id":"forbidden","op":"control","camera_id":"lab","command":{"setting":"wifi","enabled":false}})).await;
    assert_eq!(refused["ok"], false);
    assert_eq!(refused["errorKey"], "WEBSOCKET_REQUEST_INVALID");
    assert_code(&refused);
    let reply = request(&mut websocket, json!({"id":"led","op":"control","camera_id":"lab","command":{"setting":"status_led","enabled":true}})).await;
    assert_eq!(reply["verified"], true, "{reply}");
    assert!(mock.led.load(Ordering::SeqCst));

    let command = json!({"id":"mqtt-led","command":{"setting":"status_led","enabled":false}});
    publisher
        .publish(
            "site/cameras/lab/command/exec",
            QoS::AtLeastOnce,
            true,
            command.to_string(),
        )
        .await
        .unwrap();
    assert!(
        timeout(
            Duration::from_millis(350),
            next_mqtt(&mut observed, "site/cameras/lab/command/result")
        )
        .await
        .is_err()
    );
    assert!(mock.led.load(Ordering::SeqCst));
    publisher
        .publish(
            "site/cameras/lab/command/exec",
            QoS::AtLeastOnce,
            false,
            command.to_string(),
        )
        .await
        .unwrap();
    let (retained, result) = next_mqtt(&mut observed, "site/cameras/lab/command/result").await;
    assert!(!retained);
    assert_eq!(result["id"], "mqtt-led");
    assert_eq!(result["verified"], true, "{result}");
    assert!(!mock.led.load(Ordering::SeqCst));
    assert_eq!(mock.writes.load(Ordering::SeqCst), 2);
    let wrong_topic =
        json!({"id":"root-ignored","command":{"setting":"status_led","enabled":true}});
    publisher
        .publish(
            "site/cameras/lab/command",
            QoS::AtLeastOnce,
            false,
            wrong_topic.to_string(),
        )
        .await
        .unwrap();
    assert!(
        timeout(
            Duration::from_millis(300),
            next_mqtt(&mut observed, "site/cameras/lab/command/result")
        )
        .await
        .is_err()
    );
    assert_eq!(mock.writes.load(Ordering::SeqCst), 2);

    let invalid = json!({"id":"invalid","command":{"setting":"motion_detection","sensitivity":0}});
    publisher
        .publish(
            "site/cameras/lab/command/exec",
            QoS::AtLeastOnce,
            false,
            invalid.to_string(),
        )
        .await
        .unwrap();
    let (_, failure) = next_mqtt(&mut observed, "site/cameras/lab/command/result").await;
    assert_eq!(failure["id"], "invalid");
    assert_eq!(failure["ok"], false);
    assert_eq!(failure["errorKey"], "CONTROL_VALIDATION_FAILED");
    assert_code(&failure);
    assert!(!failure.to_string().contains("cause"));
    // Some indoor cameras acknowledge spotlight writes despite reporting only a status LED.
    mock.has_spotlight.store(false, Ordering::SeqCst);
    let before_light = mock.writes.load(Ordering::SeqCst);
    for command in [
        json!({"setting":"spotlight","enabled":true}),
        json!({"setting":"spotlight_brightness","brightness":20}),
        json!({"setting":"spotlight_hold"}),
        json!({"setting":"spotlight_mode","mode":"off"}),
    ] {
        let denied = request(
            &mut websocket,
            json!({"id":command["setting"],"op":"control","camera_id":"lab","command":command}),
        )
        .await;
        assert_eq!(denied["ok"], false, "{denied}");
    }
    assert_eq!(mock.writes.load(Ordering::SeqCst), before_light);
    mock.has_spotlight.store(true, Ordering::SeqCst);
    for (mode, expected) in [("off", 0), ("motion", 1)] {
        let changed = request(
            &mut websocket,
            json!({"id":mode,"op":"control","camera_id":"lab",
            "command":{"setting":"spotlight_mode","mode":mode}}),
        )
        .await;
        assert_eq!(changed["verified"], true, "{changed}");
        assert_eq!(changed["state"]["mode"], expected);
    }
    assert_eq!(mock.writes.load(Ordering::SeqCst), before_light + 4);
    let hold = request(
        &mut websocket,
        json!({"id":"hold","op":"control","camera_id":"lab",
        "command":{"setting":"spotlight_hold"}}),
    )
    .await;
    assert_eq!(hold["verified"], true, "{hold}");
    assert_eq!(hold["state"]["held"], true);
    let before_renewal = mock.manual_lights.lock().unwrap().len();
    timeout(Duration::from_secs(70), async {
        while mock.manual_lights.lock().unwrap().len() == before_renewal {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("held spotlight was not renewed");
    let timed = request(
        &mut websocket,
        json!({"id":"timed","op":"control","camera_id":"lab",
        "command":{"setting":"spotlight","enabled":true,"duration_seconds":1}}),
    )
    .await;
    assert_eq!(timed["verified"], true, "{timed}");
    assert_eq!(timed["state"]["held"], false);
    assert!(timed["state"]["temporary_until"].is_string());
    let (on, duration, started) = *mock.manual_lights.lock().unwrap().last().unwrap();
    assert!(on);
    assert_eq!(duration, 1);
    tokio::time::sleep_until((started + Duration::from_secs(u64::from(duration))).into()).await;
    let released = request(
        &mut websocket,
        json!({"id":"always-off","op":"control","camera_id":"lab",
        "command":{"setting":"spotlight_mode","mode":"off"}}),
    )
    .await;
    assert_eq!(released["verified"], true, "{released}");
    assert_eq!(released["state"]["enabled"], false);
    assert_eq!(released["state"]["held"], false);
    assert!(released["state"]["temporary_until"].is_null());

    let scheduled = request(&mut websocket, json!({"id":"schedule", "op":"control", "camera_id":"lab",
        "command":{"setting":"recording_schedule","schedule":{"kind":"continuous","enable_hours":[32,167],"disable_hours":[]}}})).await;
    assert_eq!(scheduled["ok"], true, "{scheduled}");
    assert_eq!(scheduled["verified"], true);
    let saved = mock.schedule_xml.lock().unwrap().clone().unwrap();
    assert!(saved.contains("<vendor>keep</vendor>"));
    let doc = roxmltree::Document::parse(&saved).unwrap();
    let hours = doc
        .descendants()
        .find(|node| node.has_tag_name("valueTable"))
        .unwrap()
        .text()
        .unwrap()
        .as_bytes();
    assert_eq!(hours.iter().filter(|b| **b == b'1').count(), 2);
    assert_eq!((hours[32], hours[167]), (b'1', b'1'));
    let lapse = request(
        &mut websocket,
        json!({"id":"time-lapse", "op":"control", "camera_id":"lab",
        "command":{"setting":"time_lapse","enabled":true,"interval_seconds":30,"stream":"sub"}}),
    )
    .await;
    assert_eq!(lapse["ok"], true, "{lapse}");
    assert_eq!(lapse["verified"], true);
    assert_eq!(
        lapse["state"],
        json!({"configured":true,"enabled":true,"interval_seconds":30,"format":"jpeg","stream":"sub","overwrite":true})
    );
    let saved_lapse = mock.time_lapse_xml.lock().unwrap().clone().unwrap();
    let doc = roxmltree::Document::parse(&saved_lapse).unwrap();
    let item = doc.descendants().find(|n| n.has_tag_name("item")).unwrap();
    let date = |tag| {
        item.children()
            .find(|n| n.has_tag_name(tag))
            .unwrap()
            .children()
            .filter(|n| n.is_element())
            .map(|n| n.text().unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(date("startTime"), date("endTime"));
    assert!(saved_lapse.contains("<neverEnd>1</neverEnd>"));
    assert!(saved_lapse.contains("<buseThumbnail>0</buseThumbnail>"));
    assert_eq!(saved_lapse.matches("<valid>1</valid>").count(), 1);
    assert_eq!(saved_lapse.matches("<duration>").count(), 4);
    mock.reject_read_command.store(320, Ordering::SeqCst);
    let rejection = request(
        &mut websocket,
        json!({"id":"lapse-rejected","op":"control","camera_id":"lab",
        "command":{"setting":"time_lapse","overwrite":false}}),
    )
    .await;
    assert_eq!(rejection["errorKey"], "CONTROL_TIME_LAPSE_REJECTED");
    assert_eq!(rejection["cameraStatus"], 405);
    mock.reject_read_command.store(0, Ordering::SeqCst);

    publisher
        .publish(
            "site/cameras/lab/command/exec",
            QoS::AtLeastOnce,
            false,
            r#"{"id":"snapshot-check","command":{"setting":"snapshot"}}"#,
        )
        .await
        .unwrap();
    let (retained, reply) = next_mqtt(&mut observed, "site/cameras/lab/command/result").await;
    assert!(!retained);
    assert_eq!(reply["id"], "snapshot-check");
    assert_eq!(reply["ok"], true, "{reply}");
    assert!(reply.to_string().len() < BROKER_PACKET_LIMIT);
    assert!(uuid::Uuid::parse_str(reply["correlation_id"].as_str().unwrap()).is_ok());
    let result = &reply["result"];
    assert_eq!(result["encoding"], "base64");
    assert_eq!(result["content_type"], "image/png");
    assert_eq!(result["original_width"], 2560);
    assert_eq!(result["original_height"], 1440);
    assert_eq!(result["resized"], true);
    let png = STANDARD
        .decode(result["data_base64"].as_str().unwrap())
        .unwrap();
    let image = image::load_from_memory_with_format(&png, ImageFormat::Png).unwrap();
    assert_eq!(result["width"], image.width());
    assert_eq!(result["height"], image.height());
    assert!(image.width() < 1920 && image.height() < 1080);
    assert!((image.width() * 9).abs_diff(image.height() * 16) < 16);

    until(|| mock.webhook.lock().unwrap().is_some()).await;
    let native = mock.webhook.lock().unwrap().clone().unwrap();
    assert!(native.ends_with(&format!("/ingest/reolink/lab/{WEBHOOK_TOKEN}")));
    let response = http
        .post(&native)
        .header("content-type", "application/json")
        .body(r#"{"data":{"event":"wake","reason":"doorbell"}}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let (_, awake) = next_mqtt(&mut observed, "site/cameras/lab/events").await;
    let (_, doorbell) = next_mqtt(&mut observed, "site/cameras/lab/events").await;
    assert_eq!(awake["type"], "awake");
    assert_eq!(doorbell["type"], "doorbell");

    if let Some(project) = std::env::var_os("WUI_TEST_PROJECT") {
        let node = std::env::var_os("WUI_TEST_NODE").expect("set WUI_TEST_NODE to Node 24");
        let status = Command::new(node)
            .current_dir(project)
            .args(["--test", "tests/integration/bridge-events.mjs"])
            .env("FIXTURE_BRIDGE", format!("http://{address}"))
            .env("FIXTURE_TOKEN", WS_TOKEN)
            .env("FIXTURE_BROKER", format!("mqtt://{mqtt}"))
            .env("FIXTURE_INGRESS", native)
            .env("FIXTURE_RECEIVER", wui_callback)
            .kill_on_drop(true)
            .status()
            .await
            .expect("start the sibling WUI event test");
        assert!(status.success(), "WUI event integration failed: {status}");
    }

    until(|| fixture.renewals.load(Ordering::SeqCst) > 0).await;
    broker.kill().await.unwrap();
    wait_for_checks(&http, address, json!({"cameras": true, "mqtt": false})).await;
    assert_eq!(probe(&http, address, "/livez").await.0, StatusCode::OK);
    let mut broker = Command::new("mosquitto")
        .arg("-p")
        .arg(mqtt.port().to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    wait_for_checks(&http, address, json!({"cameras": true, "mqtt": true})).await;

    assert!(
        Command::new("kill")
            .arg("-TERM")
            .arg(bridge.id().unwrap().to_string())
            .status()
            .await
            .unwrap()
            .success()
    );
    assert!(
        timeout(Duration::from_secs(10), bridge.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    assert_eq!(fixture.unsubscribes.load(Ordering::SeqCst), 1);
    let (_, offline) = mqtt_client(mqtt, "offline").await;
    let (_, state) = next_mqtt(&mut { offline }, "site/cameras/lab/availability").await;
    assert_eq!(state["online"], false);
    assert_eq!(state["displayName"], "Test Camera");
    broker.kill().await.unwrap();
}

async fn check_ptz(
    http: &reqwest::Client,
    address: SocketAddr,
    ws: &mut Ws,
    publisher: &AsyncClient,
    observed: &mut mpsc::UnboundedReceiver<Publish>,
    camera: &baichuan::Camera,
) {
    let response = http
        .post(format!("http://{address}/api/cameras/lab/command/exec"))
        .body(r#"{"id":"no-auth","command":{"setting":"ptz","action":{"op":"status"}}}"#)
        .header("content-type", "application/json")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let mut snapshot_id = 0;
    timeout(Duration::from_secs(6), async {
        loop {
            snapshot_id += 1;
            let snapshot = request(
                ws,
                json!({"id":format!("ptz-snapshot-{snapshot_id}"),"op":"snapshot"}),
            )
            .await;
            let capabilities = snapshot["snapshots"]
                .as_array()
                .unwrap()
                .iter()
                .find(|snapshot| {
                    snapshot["camera_id"] == "lab" && snapshot["topic"] == "capabilities"
                });
            if let Some(capabilities) = capabilities
                && capabilities["payload"]["ptz"]["supported"] == true
            {
                assert_eq!(
                    capabilities["payload"]["ptz"]["zoom_range"],
                    json!({"min":0,"max":27})
                );
                break;
            }
            sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap();

    let (status, fixed) = http_ptz(
        http,
        address,
        "fixed",
        "fixed-move",
        json!({"op":"move","direction":"left","duration_ms":150}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{fixed}");
    assert_eq!(fixed["errorKey"], "PTZ_UNSUPPORTED");
    assert_code(&fixed);
    assert!(camera.motions.lock().unwrap().is_empty());

    camera.fail_next_stop.store(true, Ordering::SeqCst);
    let (status, moved) = http_ptz(
        http,
        address,
        "lab",
        "http-move",
        json!({"op":"move","direction":"left","duration_ms":150,"speed":16}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{moved}");
    assert_eq!(moved["result"]["stopped"], true);
    assert_eq!(moved["verified"], false);
    assert_eq!(
        *camera.motions.lock().unwrap(),
        [
            ("Left".into(), Some(16)),
            ("Stop".into(), None),
            ("Stop".into(), None),
        ]
    );

    let duplicate = request(ws, json!({"op":"control","id":"http-move","camera_id":"lab",
        "command":{"setting":"ptz","action":{"op":"move","direction":"left","duration_ms":150,"speed":16}}})).await;
    assert_eq!(duplicate["ok"], true, "{duplicate}");
    assert_eq!(camera.motions.lock().unwrap().len(), 3);

    let presets = request(
        ws,
        json!({"op":"control","id":"presets","camera_id":"lab",
        "command":{"setting":"ptz","action":{"op":"list_presets"}}}),
    )
    .await;
    assert_eq!(
        presets["result"]["presets"],
        json!([{"id":1,"name":"Fixture entrance"}])
    );
    let (status, unknown) = http_ptz(
        http,
        address,
        "lab",
        "unknown-preset",
        json!({"op":"goto_preset","preset_id":2}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(unknown["errorKey"], "PTZ_PRESET_UNKNOWN");
    let (_, saved) = http_ptz(
        http,
        address,
        "lab",
        "save-preset",
        json!({"op":"save_preset","preset_id":3,"name":"Door & hall"}),
    )
    .await;
    assert_eq!(saved["verified"], true, "{saved}");
    assert_eq!(
        saved["result"]["presets"][1],
        json!({"id":3,"name":"Door & hall"})
    );
    let (_, occupied) = http_ptz(
        http,
        address,
        "lab",
        "occupied-preset",
        json!({"op":"save_preset","preset_id":3,"name":"Replacement"}),
    )
    .await;
    assert_eq!(occupied["errorKey"], "PTZ_PRESET_OCCUPIED");
    let (_, replaced) = http_ptz(
        http,
        address,
        "lab",
        "replace-preset",
        json!({"op":"save_preset","preset_id":3,"name":"Replacement","replace":true}),
    )
    .await;
    assert_eq!(replaced["verified"], true, "{replaced}");
    assert_eq!(replaced["result"]["position"]["pan"], 725);
    check_timed_preset_returns(http, address, ws, camera).await;
    let (_, removed) = http_ptz(
        http,
        address,
        "lab",
        "delete-preset",
        json!({"op":"delete_preset","preset_id":3}),
    )
    .await;
    assert_eq!(removed["verified"], true, "{removed}");
    assert_eq!(removed["result"]["presets"].as_array().unwrap().len(), 1);
    let preset = json!({"id":"mqtt-preset","command":{"setting":"ptz","action":{"op":"goto_preset","preset_id":1}}});
    publisher
        .publish(
            "site/cameras/lab/command/exec",
            QoS::AtLeastOnce,
            false,
            preset.to_string(),
        )
        .await
        .unwrap();
    let (retained, recalled) = next_mqtt(observed, "site/cameras/lab/command/result").await;
    assert!(!retained);
    assert_eq!(recalled["result"]["preset_id"], 1);
    assert_eq!(
        camera.motions.lock().unwrap().last().unwrap(),
        &("toPos".into(), Some(1))
    );

    let (status, invalid) = http_ptz(
        http,
        address,
        "lab",
        "zoom-invalid",
        json!({"op":"set_zoom","position":28}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(invalid["errorKey"], "PTZ_ZOOM_OUT_OF_RANGE");
    let (status, zoom) = http_ptz(
        http,
        address,
        "lab",
        "zoom-in-range",
        json!({"op":"set_zoom","position":12}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{zoom}");
    assert_eq!(zoom["result"]["zoom"]["position"], 12);
    assert_eq!(zoom["verified"], true);
    let (_, state) = next_mqtt(observed, "site/cameras/lab/state/ptz").await;
    assert_eq!(state["position"]["zoom"]["position"], 12);
    let (status, location) = http_ptz(
        http,
        address,
        "lab",
        "status-update",
        json!({"op":"status"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(location["result"]["pan"], 725);

    let moved = json!({"op":"control","id":"ws-active-move","camera_id":"lab",
        "command":{"setting":"ptz","action":{"op":"move","direction":"right","duration_ms":3000}}});
    ws.send(Message::Text(moved.to_string().into()))
        .await
        .unwrap();
    until(|| {
        camera
            .motions
            .lock()
            .unwrap()
            .last()
            .is_some_and(|motion| motion.0 == "Right")
    })
    .await;
    let stopped_at = tokio::time::Instant::now();
    let stop = json!({"op":"control","id":"ws-stop","camera_id":"lab","command":{"setting":"ptz","action":{"op":"stop"}}});
    ws.send(Message::Text(stop.to_string().into()))
        .await
        .unwrap();
    let mut replies = std::collections::BTreeMap::new();
    for _ in 0..2 {
        let reply = next_ws(ws, |message| {
            matches!(message["id"].as_str(), Some("ws-active-move" | "ws-stop"))
        })
        .await;
        replies.insert(reply["id"].as_str().unwrap().to_owned(), reply);
    }
    assert!(stopped_at.elapsed() < Duration::from_secs(2));
    let movement = &replies["ws-active-move"];
    assert!(
        movement["result"]["interrupted"] == true
            || movement["errorKey"] == "PTZ_START_INTERRUPTED",
        "{movement}"
    );
    assert_eq!(replies["ws-stop"]["result"]["stopped"], true);
    let before = camera.motions.lock().unwrap().len();
    camera.drop_move_reply.store(true, Ordering::SeqCst);
    let (_, lost) = http_ptz(
        http,
        address,
        "lab",
        "lost-left-ack",
        json!({"op":"move","direction":"left","duration_ms":150}),
    )
    .await;
    assert_eq!(lost["errorKey"], "PTZ_MOVE_START_FAILED", "{lost}");
    let motions = camera.motions.lock().unwrap();
    assert_eq!(
        motions[before..]
            .iter()
            .map(|m| m.0.as_str())
            .collect::<Vec<_>>(),
        ["Left", "Stop"]
    );
}

async fn check_timed_preset_returns(
    http: &reqwest::Client,
    address: SocketAddr,
    ws: &mut Ws,
    camera: &baichuan::Camera,
) {
    let start = camera.motions.lock().unwrap().len();
    let recalls = || {
        camera.motions.lock().unwrap()[start..]
            .iter()
            .filter(|(op, _)| op == "toPos")
            .map(|(_, id)| id.unwrap())
            .collect::<Vec<_>>()
    };
    let send = |id, action| http_ptz(http, address, "lab", id, action);

    let (status, invalid) = send(
        "target-only",
        json!({"op":"goto_preset","preset_id":3,"returnTo":1}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{invalid}");
    let (status, unknown) = send(
        "unknown-return",
        json!({"op":"goto_preset","preset_id":3,"returnAfter":1,"returnTo":2}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{unknown}");
    assert!(recalls().is_empty());

    let action = json!({"op":"goto_preset","preset_id":3,"returnAfter":1});
    let started = tokio::time::Instant::now();
    let (status, first) = send("return-first", action.clone()).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(
        first["result"],
        json!({"action":"goto_preset","preset_id":3,"returnAfter":1,"returnTo":1})
    );
    assert_eq!(recalls(), [3]);
    let (status, _) = send("status-during-return", json!({"op":"status"})).await;
    assert_eq!(status, StatusCode::OK);
    until(|| recalls().len() >= 2).await;
    assert!(started.elapsed() >= Duration::from_secs(1));
    assert_eq!(recalls(), [3, 1]);

    // A named default can be later in the camera list. An explicit ID takes priority.
    camera
        .saved_presets
        .lock()
        .unwrap()
        .insert(3, "dEfAuLt".into());
    let (status, named) = send(
        "return-default",
        json!({"op":"goto_preset","preset_id":1,"returnAfter":0}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{named}");
    assert_eq!(named["result"]["returnTo"], 3);
    until(|| recalls().len() >= 4).await;
    let (status, explicit) = send(
        "return-explicit",
        json!({"op":"goto_preset","preset_id":3,"returnAfter":0,"returnTo":1}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{explicit}");
    assert_eq!(explicit["result"]["returnTo"], 1);
    until(|| recalls().len() >= 6).await;
    assert_eq!(recalls(), [3, 1, 1, 3, 3, 1]);

    let timed = json!({"op":"goto_preset","preset_id":3,"returnAfter":2,"returnTo":1});
    for (id, command) in [
        ("older-timer", timed.clone()),
        ("newer-timer", timed.clone()),
        ("plain-recall", json!({"op":"goto_preset","preset_id":1})),
        ("timer-before-stop", timed),
        ("cancel-return", json!({"op":"stop"})),
    ] {
        let (status, reply) = send(id, command).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
    }
    let replay = request(
        ws,
        json!({"op":"control","id":"return-first","camera_id":"lab",
        "command":{"setting":"ptz","action":action}}),
    )
    .await;
    assert_eq!(replay["result"], first["result"]);
    sleep(Duration::from_millis(2200)).await;
    assert_eq!(recalls(), [3, 1, 1, 3, 3, 1, 3, 3, 1, 3]);
}

async fn http_ptz(
    client: &reqwest::Client,
    address: SocketAddr,
    camera: &str,
    id: &str,
    action: Value,
) -> (StatusCode, Value) {
    let response = client
        .post(format!(
            "http://{address}/api/cameras/{camera}/command/exec"
        ))
        .bearer_auth(WS_TOKEN)
        .header("content-type", "application/json")
        .body(json!({"id":id,"command":{"setting":"ptz","action":action}}).to_string())
        .send()
        .await
        .unwrap();
    let status = response.status();
    let correlation = response.headers()["x-correlation-id"]
        .to_str()
        .unwrap()
        .to_owned();
    let reply: Value = serde_json::from_str(&response.text().await.unwrap()).unwrap();
    assert_eq!(reply["correlation_id"], correlation);
    (status, reply)
}

async fn probe(client: &reqwest::Client, address: SocketAddr, path: &str) -> (StatusCode, Value) {
    let id = "1dbde7cd-7d1f-40d8-a530-45c2bcc98d1a";
    let response = client
        .get(format!("http://{address}{path}"))
        .header("x-correlation-id", id)
        .send()
        .await
        .unwrap();
    assert_eq!(response.headers()["x-correlation-id"], id);
    let status = response.status();
    let body: Value = serde_json::from_str(&response.text().await.unwrap()).unwrap();
    assert_eq!(body["correlation_id"], id);
    (status, body)
}

async fn wait_for_checks(client: &reqwest::Client, address: SocketAddr, expected: Value) {
    timeout(Duration::from_secs(8), async {
        loop {
            let (status, body) = probe(client, address, "/readyz").await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["ok"], true);
            if body["checks"] == expected {
                assert_eq!(
                    body["degraded"],
                    expected["cameras"] == false || expected["mqtt"] == false
                );
                return;
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("bridge did not report dependency checks {expected}"));
}

fn assert_code(failure: &Value) {
    let code = failure["errorCode"].as_str().unwrap();
    assert_eq!(code.len(), 16);
    assert_ne!(code, "0000000000000000");
    assert!(code.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert!(uuid::Uuid::parse_str(failure["correlation_id"].as_str().unwrap()).is_ok());
}

async fn notify(client: &reqwest::Client, consumer: &str, body: &str) {
    let response = client
        .post(consumer)
        .header("content-type", "application/soap+xml")
        .body(body.to_owned())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn request(ws: &mut Ws, command: Value) -> Value {
    let id = command["id"].clone();
    ws.send(Message::Text(command.to_string().into()))
        .await
        .unwrap();
    next_ws(ws, |value| {
        value["id"] == id || value.get("id").is_some_and(Value::is_null)
    })
    .await
}

async fn next_ws(ws: &mut Ws, matches: impl Fn(&Value) -> bool) -> Value {
    timeout(Duration::from_secs(8), async {
        loop {
            let message = ws.next().await.unwrap().unwrap();
            let value: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
            if matches(&value) {
                return value;
            }
        }
    })
    .await
    .expect("timed out waiting for WebSocket response")
}

async fn mqtt_client(
    addr: SocketAddr,
    id: &str,
) -> (AsyncClient, mpsc::UnboundedReceiver<Publish>) {
    let (client, mut connection) =
        AsyncClient::new(MqttOptions::new(id, "127.0.0.1", addr.port()), 16);
    client
        .subscribe("site/cameras/lab/#", QoS::AtLeastOnce)
        .await
        .unwrap();
    let (ready, connected) = oneshot::channel();
    let (sender, receiver) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut ready = Some(ready);
        while let Ok(event) = connection.poll().await {
            match event {
                Event::Incoming(Packet::SubAck(_)) => {
                    if let Some(ready) = ready.take() {
                        let _ = ready.send(());
                    }
                }
                Event::Incoming(Packet::Publish(packet)) => {
                    let _ = sender.send(packet);
                }
                _ => {}
            }
        }
    });
    timeout(Duration::from_secs(5), connected)
        .await
        .unwrap()
        .unwrap();
    (client, receiver)
}

async fn next_mqtt(observer: &mut mpsc::UnboundedReceiver<Publish>, topic: &str) -> (bool, Value) {
    timeout(Duration::from_secs(8), async {
        loop {
            let packet = observer.recv().await.unwrap();
            if packet.topic.as_ref() == topic.as_bytes() {
                return (
                    packet.retain,
                    serde_json::from_slice(&packet.payload).unwrap(),
                );
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for MQTT topic {topic}"))
}

fn free_address() -> SocketAddr {
    StdListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}

async fn until(condition: impl Fn() -> bool) {
    timeout(Duration::from_secs(8), async {
        while !condition() {
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("fixture did not become ready");
}
