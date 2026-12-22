use super::{
    fake_daemon::{offline_source, pinned_source, serve_catalog, stop, FakeDaemon, TEST_SOURCE},
    Fusiform, Source,
};
use serde_json::json;
use subc_client_rs::config::{
    parse_layer, ConfigAppliedReply, ConfigAppliedRequest, ConfigChanged, ConfigDeclareReply,
    ConfigDeclareRequest, ConfigGetReply, ConfigLayer, ConfigLayerSnapshot, ConfigReviewReply,
    ConfigReviewRequest, ConfigStatus, ConfigView, Layer, Schema, ValidationContext,
    CONFIG_GATE_CAPABILITY,
};
use subc_client_rs::ModuleHandler;
use subc_protocol::{
    session::{HealthStatus, ModuleControlRequest, ModuleControlResponse},
    ErrorBody, FrameType,
};
use tokio::time::Instant;

const LEGACY_FILE: &[u8] = br#"{
    // Written by an early setup.
    "source": {"mode": "store", "url": "https://example.test/catalog/", "keys": []}
}"#;

#[test]
fn config_schema_accepts_only_the_unused_legacy_key() {
    let module = Fusiform::new(Source::default(), Instant::now());
    let declaration = module
        .config_declaration()
        .expect("declare the settings schema");
    assert!(std::path::Path::new(&declaration.user_file).ends_with("cortexkit/fusiform.jsonc"));
    assert!(declaration.project_dirs.is_empty());
    assert_eq!(declaration.schema["unevaluatedProperties"], false);
    let properties = declaration.schema["properties"].as_object().unwrap();
    assert_eq!(properties.len(), 1);
    assert_eq!(
        properties["source"]["description"],
        "Written by an early setup. No longer used."
    );
    assert_eq!(properties["source"]["x-ck-hidden"], true);
    assert_eq!(properties["source"]["x-ck-kind"], "json");
    assert_eq!(properties["source"]["x-ck-apply"], "live");
    assert_eq!(properties["source"]["x-ck-layers"], json!(["user"]));
    let schema = Schema::new(declaration.schema).expect("daemon accepts the declaration");
    assert_eq!(schema.defaults(), json!({}));
    let context = ValidationContext::new(fusiform_module::MODULE_ID, None);
    let legacy = parse_layer(LEGACY_FILE).expect("parse the legacy JSONC document");
    for document in [
        legacy,
        json!({}),
        json!({"source": ["legacy", 1, false]}),
        json!({"source": "legacy"}),
        json!({"source": 42}),
        json!({"source": false}),
    ] {
        schema
            .validate_layer(Layer::User, &document, &context)
            .unwrap();
    }
    assert!(schema
        .validate_layer(Layer::User, &json!({"other": true}), &context)
        .is_err());
}

#[tokio::test]
async fn late_config_view_is_acknowledged_without_changing_the_store() {
    let mut daemon = FakeDaemon::start(&[], &[CONFIG_GATE_CAPABILITY], offline_source()).await;
    let request = daemon.request("config.declare").await;
    let declaration: ConfigDeclareRequest = serde_json::from_slice(&request.body).unwrap();
    daemon.expect_open().await;
    daemon
        .send(
            FrameType::Response,
            request.header.corr,
            &ConfigDeclareReply::new(),
        )
        .await;
    let get = daemon.request("config.get").await;

    let layer = ConfigLayerSnapshot::file(
        fusiform_module::MODULE_ID,
        ConfigLayer::User,
        declaration.user_file,
        Some(LEGACY_FILE.to_vec()),
    );
    let review = ConfigReviewRequest::new(0, vec![layer.clone()], None);
    daemon.send(FrameType::Request, 100, &review).await;
    let reply = daemon.recv(FrameType::Response).await;
    assert_eq!(reply.header.corr, 100);
    let reply: ConfigReviewReply = serde_json::from_slice(&reply.body).unwrap();
    assert!(reply.fields.is_empty());
    assert!(reply.refusals.is_empty());

    let mut view = ConfigView::new(
        1,
        parse_layer(LEGACY_FILE).unwrap(),
        Default::default(),
        vec![layer],
        ConfigStatus::Pending,
    );
    view.attempt = Some(2);
    daemon
        .send(
            FrameType::Response,
            get.header.corr,
            &ConfigGetReply::new(None, Some(view)),
        )
        .await;
    let applied = daemon.request("config.applied").await;
    let outcome: ConfigAppliedRequest = serde_json::from_slice(&applied.body).unwrap();
    assert_eq!((outcome.generation, outcome.attempt), (1, 2));
    assert!(outcome.result.is_ack());
    assert!(outcome.reasons.is_empty());
    assert!(daemon.signals.store_is_open());
    assert_eq!(daemon.signals.store_url(), Some(TEST_SOURCE));
    daemon
        .send(
            FrameType::Response,
            applied.header.corr,
            &ConfigAppliedReply::new(),
        )
        .await;
    daemon.finish().await;
}

#[tokio::test]
async fn store_starts_with_a_daemon_without_config_gate() {
    let mut daemon = FakeDaemon::start(&[], &[], offline_source()).await;
    daemon.expect_open().await;
    daemon.send(FrameType::Ping, 100, &()).await;
    assert_eq!(daemon.recv(FrameType::Pong).await.header.corr, 100);
    daemon.finish().await;
}

#[tokio::test]
async fn refused_config_declaration_does_not_impair_health() {
    let (url, catalog) = serve_catalog(None).await;
    let source = pinned_source(url);
    let mut daemon = FakeDaemon::start(&[], &[CONFIG_GATE_CAPABILITY], source).await;
    let request = daemon.request("config.declare").await;
    // An older daemon refuses the schema because it does not know hidden settings.
    let refusal = ErrorBody::new("schema_invalid", "unsupported schema annotation");
    daemon
        .send(FrameType::Error, request.header.corr, &refusal)
        .await;

    // A refresh runs only once the SDK has handled the declaration reply.
    daemon
        .send(FrameType::Push, 0, &ConfigChanged::new(1, vec![]))
        .await;
    daemon.request("config.get").await;
    daemon.expect_open().await;
    daemon.expect_healthy().await;
    daemon
        .send(
            FrameType::Request,
            100,
            &ModuleControlRequest::HealthCheck {},
        )
        .await;
    let reply = daemon.recv(FrameType::Response).await;
    assert_eq!(reply.header.corr, 100);
    let reply: ModuleControlResponse = serde_json::from_slice(&reply.body).unwrap();
    assert!(matches!(
        reply,
        ModuleControlResponse::HealthCheck {
            status: HealthStatus::Ok,
            ..
        }
    ));
    daemon.finish().await;
    stop(catalog).await;
}
