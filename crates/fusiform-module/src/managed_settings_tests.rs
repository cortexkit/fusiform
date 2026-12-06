use super::*;
use serde_json::{json, Value};
use subc_client_rs::config::{
    ConfigLayer, ConfigLayerSnapshot, ConfigReviewRequest, ConfigStatus, ConfigView,
};

fn module() -> Fusiform {
    Fusiform::new("fusiform.jsonc".into(), Instant::now())
}

fn production() -> Value {
    json!({"source": {
        "mode": "store",
        "url": "https://models.cortexkit.io/",
        "keys": [{"kid": "models-1", "public_key": "YMEG61WYx6n19Xs44Q6FlEmsbEee_gvDnpl7GOjwz2U"}]
    }})
}

fn proposal(value: Value) -> ConfigReviewRequest {
    ConfigReviewRequest::new(
        0,
        vec![ConfigLayerSnapshot::file(
            fusiform_module::MODULE_ID,
            ConfigLayer::User,
            "fusiform.jsonc",
            Some(serde_json::to_vec(&value).unwrap()),
        )],
        None,
    )
}

#[test]
fn managed_settings_declaration_accepts_the_existing_file() {
    let module = module();
    let declaration = module
        .config_declaration()
        .expect("module opts in to managed settings");
    assert_eq!(declaration.user_file, module.user_file);
    assert!(declaration.project_dirs.is_empty());
    let schema = subc_config::Schema::new(declaration.schema).unwrap();
    assert_eq!(schema.defaults(), production());
    let layers = [subc_config::LayerValue::new(
        subc_config::Layer::User,
        production(),
    )];
    let tuple = schema
        .review_tuple(
            &layers,
            &subc_config::ValidationContext::new(fusiform_module::MODULE_ID, None),
        )
        .unwrap();
    assert_eq!(tuple.effective, production());
    for path in [
        "mode",
        "url",
        "keys",
        "keys/items/properties/kid",
        "keys/items/properties/public_key",
    ] {
        let leaf = schema
            .normalized()
            .pointer(&format!("/properties/source/properties/{path}"))
            .unwrap();
        assert_eq!(leaf["x-ck-apply"], "module_restart", "{path}");
        assert_eq!(leaf["x-ck-layers"], json!(["user"]), "{path}");
    }
    // Only someone running their own catalog store changes the source, so
    // the desktop's Simple and Advanced views hide it. The level sits on the
    // group, and its fields inherit it.
    assert_eq!(
        schema.normalized().pointer("/properties/source/x-ck-level"),
        Some(&json!("expert"))
    );
}

#[tokio::test]
async fn managed_settings_review_refuses_unusable_sources() {
    let module = module();
    let mut duplicates = production();
    let key = duplicates["source"]["keys"][0].clone();
    duplicates["source"]["keys"]
        .as_array_mut()
        .unwrap()
        .push(key);
    for (value, reason) in [
        (
            json!({"source": {"mode": "models_dev"}}),
            "delete this file",
        ),
        (json!({"source": {"keys": []}}), "at least one pinned key"),
        (duplicates, "nonempty and unique"),
        (
            json!({"source": {"url": "https://user:pass@example.test/"}}),
            "without credentials",
        ),
        (
            json!({"source": {"unknown": true}}),
            "do not match the catalog schema",
        ),
    ] {
        let reply = module.config_review(proposal(value)).await;
        assert!(reply.fields.is_empty(), "{reply:?}");
        assert!(
            reply
                .refusals
                .iter()
                .flat_map(|r| &r.reasons)
                .any(|r| r.contains(reason)),
            "expected {reason:?}: {reply:?}"
        );
    }
}

#[tokio::test]
async fn managed_settings_review_reports_ordered_replacement_and_source_changes() {
    let mut key = production()["source"]["keys"][0].clone();
    key["kid"] = json!("second");
    let keys = json!([key, production()["source"]["keys"][0].clone()]);
    let mut request = proposal(json!({"source": {"mode": "store", "keys": keys}}));
    request.base = Some(view(production()));
    let reply = module().config_review(request).await;
    assert!(reply.refusals.is_empty(), "{reply:?}");
    let [keys_change, mode_change] = reply.fields.as_slice() else {
        panic!("{reply:?}")
    };
    assert_eq!(keys_change.path, "/source/keys");
    assert_eq!(keys_change.new, subc_config::RecordedValue::new(keys));
    assert_eq!(mode_change.path, "/source/mode");
    assert_eq!(mode_change.old, mode_change.new);
    for field in reply.fields {
        assert_eq!(field.old_source, subc_config::Layer::Default);
        assert_eq!(field.new_source, subc_config::Layer::User);
        assert_eq!(field.apply, subc_config::ApplyKind::ModuleRestart);
    }
}

fn view(effective: Value) -> ConfigView {
    ConfigView::new(
        0,
        effective,
        Default::default(),
        vec![],
        ConfigStatus::Unstamped,
    )
}

#[tokio::test]
async fn managed_settings_apply_accepts_the_same_source() {
    let module = module();
    module.config_apply(view(production())).await.unwrap();
    let before = module.settings_health(HealthReport::ok());
    module.config_apply(view(production())).await.unwrap();
    assert_eq!(before.status, HealthStatus::Ok);
    assert_eq!(module.settings_health(HealthReport::ok()), before);
}

#[tokio::test]
async fn managed_settings_changed_source_degrades_health_until_restart() {
    let original = module();
    original.config_apply(view(production())).await.unwrap();
    let mut changed = production();
    changed["source"]["url"] = json!("https://example.test/catalog/");
    original.config_apply(view(changed.clone())).await.unwrap();
    assert_eq!(
        original.signals.store_url(),
        Some("https://models.cortexkit.io/")
    );
    let health = original.settings_health(HealthReport::ok());
    assert_eq!(health.status, HealthStatus::Degraded);
    let detail = "settings changed; restart Model Catalog to use the new catalog source";
    assert_eq!(health.detail.as_deref(), Some(detail));
    let error = original
        .config_apply(view(json!({"source":{"mode":"models_dev"}})))
        .await
        .unwrap_err();
    assert!(error[0].contains("delete this file"));
    assert_eq!(original.settings_health(HealthReport::ok()), health);

    let restarted = module();
    restarted.config_apply(view(changed)).await.unwrap();
    assert_eq!(
        restarted.signals.store_url(),
        Some("https://example.test/catalog/")
    );
    assert_eq!(
        restarted.settings_health(HealthReport::ok()).status,
        HealthStatus::Ok
    );
}

#[tokio::test]
async fn managed_settings_legacy_hook_loads_the_file_but_managed_apply_does_not() {
    let dir = tempfile::tempdir().unwrap();
    let user_file = dir.path().join("fusiform.jsonc");
    let mut file = production();
    file["source"]["url"] = json!("https://example.test/local/");
    std::fs::write(&user_file, serde_json::to_vec(&file).unwrap()).unwrap();
    let module = || Fusiform::new(user_file.to_str().unwrap().into(), Instant::now());

    let managed = module();
    managed.config_apply(view(production())).await.unwrap();
    assert_eq!(
        managed.signals.store_url(),
        Some("https://models.cortexkit.io/")
    );
    let legacy = module();
    legacy.config_files().await;
    assert_eq!(
        legacy.signals.store_url(),
        Some("https://example.test/local/")
    );
}

#[tokio::test]
async fn managed_settings_hello_defers_store_open_until_a_valid_view() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.db");
    let descriptor = cortexkit_store_types::StorageDescriptor {
        module_id: fusiform_module::MODULE_ID.into(),
        storage_namespace: "default".into(),
        isolation: cortexkit_store_types::Isolation::Module,
        backend: cortexkit_store_types::StorageBackend::Sqlite {
            path: path.to_str().unwrap().into(),
        },
    };
    let module = module();
    module
        .on_hello_ack(&ModuleHelloAckBody {
            negotiated_ver: 2,
            subc_ops: vec![],
            subc_capabilities: vec!["config.gate".into()],
            storage: Some(serde_json::to_value(descriptor).unwrap()),
            machine_id: None,
            resume_token: None,
        })
        .await;
    assert!(!path.exists());
    assert!(module.config_apply(view(json!({}))).await.is_err());
    assert!(!path.exists());
    let mut valid = production();
    valid["source"]["url"] = json!("http://127.0.0.1:1/");
    module.config_apply(view(valid)).await.unwrap();
    assert!(path.exists());
    assert!(module.signals.store_is_open());
    assert_eq!(module.signals.store_url(), Some("http://127.0.0.1:1/"));
}
