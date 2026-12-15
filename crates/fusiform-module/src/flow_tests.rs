use super::{now_ms, store_boot_tests, CatalogStore, Fusiform};
use cortexkit_role_tool_provider as tool_provider;
use fusiform_protocol::CatalogGetResponse;
use serde_json::{json, Value};
use std::sync::Arc;
use subc_client_rs::test_support::ModuleHarness;
use subc_client_rs::{HandlerOutcome, ModuleHandler, RouteBindRequest, RouteHandle};
use subc_protocol::{BindIdentity, ErrorBody, Frame, FrameType, RouteTarget};
use tokio::time::{timeout, Duration, Instant};

async fn harness() -> (ModuleHarness, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let store = CatalogStore::open_for_store(&store_boot_tests::store_descriptor(dir.path()))
        .expect("open fixture store");
    store_boot_tests::apply_first_release(&store);
    let mut module = Fusiform::new("fusiform.jsonc".into(), Instant::now());
    module.signals.record_store_applied_release(1);
    *module.store.get_mut().unwrap() = Some(Arc::new(store));
    (ModuleHarness::start(|_| module, []).await, dir)
}

async fn bind(
    harness: &mut ModuleHarness,
    channel: u16,
    declares_role: bool,
    flow: bool,
) -> RouteHandle {
    timeout(
        Duration::from_secs(5),
        harness.bind_route(tool_bind(channel, declares_role, flow)),
    )
    .await
    .expect("bind a catalog route")
}

fn tool_bind(channel: u16, declares_role: bool, flow: bool) -> RouteBindRequest {
    let module_id = fusiform_module::MODULE_ID.into();
    let mut request = RouteBindRequest::new(
        RouteHandle::detached(channel, 1),
        RouteTarget::ToolProvider { module_id },
        BindIdentity::new("test", "fusiform"),
    );
    if declares_role {
        request = request.with_role_versions(
            [(tool_provider::ROLE.into(), tool_provider::VERSION.into())].into(),
        );
    }
    if flow {
        request = request.with_scope(
            serde_json::from_value(json!({
                "owner": {"kind": "reserved", "module_id": "basal"},
                "ref": "hourly-check",
                "scope_epoch": 1,
                "kind": "ephemeral",
                "attributes": {"flow_id": "hourly-check"},
                "owner_authorized": true
            }))
            .unwrap(),
        );
    }
    request
}

async fn request(harness: &mut ModuleHarness, route: RouteHandle, body: Value) -> Frame {
    let corr = harness
        .send_request(route, serde_json::to_vec(&body).unwrap())
        .await;
    timeout(Duration::from_secs(5), harness.read_reply(route, corr))
        .await
        .expect("receive a catalog reply")
}

async fn assert_flow_refusal(name: &str, args: Value, write: bool) {
    let (mut harness, _dir) = harness().await;
    let legacy = bind(&mut harness, 1, false, true).await;
    let declared = bind(&mut harness, 2, true, true).await;
    let mut failures = Vec::new();
    let modes: &[Option<bool>] = if write {
        &[None, Some(true), Some(false)]
    } else {
        &[None]
    };
    for &mode in modes {
        let mut args = args.clone();
        if let Some(dry_run) = mode {
            args["dry_run"] = json!(dry_run);
        }
        for (declares_role, route) in [(false, legacy), (true, declared)] {
            let reply = request(
                &mut harness,
                route,
                json!({"name": name, "arguments": args}),
            )
            .await;
            let description =
                format!("{name} with declares_role={declares_role} and dry_run={mode:?}");
            if reply.header.ty != FrameType::Error {
                failures.push(format!("{description}: got {:?}", reply.header.ty));
                continue;
            }
            let error: ErrorBody = serde_json::from_slice(&reply.body).unwrap();
            if error.code != "refused"
                || !error.message.contains("flow-scoped")
                || !error.message.contains("catalog.get")
            {
                failures.push(format!(
                    "{description}: got {} {}",
                    error.code, error.message
                ));
            }
        }
    }
    harness.shutdown().await;
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

macro_rules! refuses {
    ($test:ident, $name:literal, $args:expr, $write:literal) => {
        #[tokio::test]
        async fn $test() {
            assert_flow_refusal($name, $args, $write).await;
        }
    };
}

const MODEL: &str = "opencode/signed-fixture";

refuses!(
    refuses_catalog_correct,
    "catalog.correct",
    json!({
        "provider_id": "opencode", "model_id": "signed-fixture",
        "fields": [{"field": "rate", "class": "input"}],
        "affected_from_ms": 1, "affected_until_ms": 2, "reason": "test correction"
    }),
    true
);
refuses!(
    refuses_catalog_mark_artifact,
    "catalog.mark_artifact",
    json!({
        "observation_id": 1, "reason": "test mark"
    }),
    true
);
refuses!(
    refuses_catalog_retract_artifact,
    "catalog.retract_artifact",
    json!({
        "observation_id": 1, "reason": "test retraction"
    }),
    true
);
refuses!(
    refuses_quality_grade,
    "quality.grade",
    json!({
        "model": MODEL, "elo": 1200, "eq": 1300, "reason": "test grade"
    }),
    true
);
refuses!(
    refuses_quality_withdraw,
    "quality.withdraw",
    json!({
        "model": MODEL, "reason": "test withdrawal"
    }),
    true
);
refuses!(
    refuses_quality_decommission,
    "quality.decommission",
    json!({
        "model": MODEL, "reason": "test decommission"
    }),
    true
);
refuses!(
    refuses_quality_restore,
    "quality.restore",
    json!({
        "model": MODEL, "reason": "test restoration"
    }),
    true
);
refuses!(
    refuses_quality_workload,
    "quality.workload",
    json!({
        "model": MODEL, "workload": "code", "effort_default": "high", "reason": "test workload"
    }),
    true
);
refuses!(
    refuses_catalog_history,
    "catalog.history",
    json!({
        "provider_id": "opencode", "model_id": "signed-fixture", "fact_key": "existence"
    }),
    false
);
refuses!(refuses_catalog_status, "catalog.status", json!({}), false);
refuses!(refuses_plan_prices, "plan.prices", json!({}), false);
refuses!(refuses_quality_grades, "quality.grades", json!({}), false);
refuses!(refuses_quality_marks, "quality.marks", json!({}), false);
refuses!(refuses_role_describe, "role.describe", json!({}), false);
refuses!(refuses_tool_catalog, "tool.catalog", json!({}), false);
refuses!(
    refuses_unknown_operation,
    "catalog.unknown",
    json!({}),
    false
);

#[tokio::test]
async fn flow_get_serves_the_same_catalog_as_unscoped_classic() {
    let (mut harness, _dir) = harness().await;
    let tool = bind(&mut harness, 1, false, false).await;
    let flow_tool = bind(&mut harness, 2, true, true).await;
    let args = json!({"provider_id": "opencode", "model_id": "signed-fixture", "at_ms": now_ms()});
    let tool_body = json!({"name": "catalog.get", "arguments": args});
    let expected = request(&mut harness, tool, tool_body.clone()).await;
    assert_eq!(expected.header.ty, FrameType::Response, "{expected:?}");
    let catalog: CatalogGetResponse = serde_json::from_slice(&expected.body).unwrap();
    assert!(catalog.models.contains_key(MODEL));

    let reply = request(&mut harness, flow_tool, tool_body).await;
    assert_eq!(reply.header.ty, FrameType::Response, "{reply:?}");
    assert_eq!(reply.body, expected.body);

    // A concurrent flow binding must not restrict classic writes.
    let grade = response(
        request(
            &mut harness,
            tool,
            json!({"name": "quality.grade", "arguments": {
                "model": MODEL, "elo": 1200, "eq": 1300, "reason": "test grade", "dry_run": false
            }}),
        )
        .await,
    );
    assert_eq!(grade["dry_run"], false);
    let grades = response(request(&mut harness, tool, json!({"name": "quality.grades"})).await);
    assert_eq!(grades["grades"][0], grade["new"]);
    assert_eq!(grades["grades"][0]["reason"], "test grade");
    harness.shutdown().await;
}

#[tokio::test]
async fn flow_get_validates_catalog_arguments_like_classic() {
    let (mut harness, _dir) = harness().await;
    let tool = bind(&mut harness, 1, false, false).await;
    let flow_tool = bind(&mut harness, 2, true, true).await;
    for args in [
        json!({"provider_id": 42}),
        json!({"provder_id": "opencode"}),
    ] {
        let expected = request(
            &mut harness,
            tool,
            json!({"name": "catalog.get", "arguments": args}),
        )
        .await;
        let actual = request(
            &mut harness,
            flow_tool,
            json!({"name": "catalog.get", "arguments": args}),
        )
        .await;
        for reply in [&expected, &actual] {
            assert_eq!(reply.header.ty, FrameType::Error, "{reply:?}");
            assert_eq!(
                serde_json::from_slice::<ErrorBody>(&reply.body)
                    .unwrap()
                    .code,
                "bad_request"
            );
        }
        assert_eq!(actual.body, expected.body);
    }
    harness.shutdown().await;
}

#[tokio::test]
async fn missing_rejected_and_torn_down_bindings_fail_closed() {
    let module = Fusiform::new("fusiform.jsonc".into(), Instant::now());
    let bind = tool_bind(1, true, true);
    let handle = bind.handle;
    let body = br#"{"name":"catalog.get","arguments":{}}"#.to_vec();
    let no_binding = HandlerOutcome::Error {
        code: "refused".into(),
        message: "catalog request has no active route binding".into(),
    };
    assert_eq!(
        module.handle_on_route(handle, body.clone()).await,
        no_binding
    );

    let mut management = bind.clone();
    management.target = RouteTarget::ManagementSurface {
        module_id: fusiform_module::MODULE_ID.into(),
    };
    module.on_bind(&management).await;
    assert_eq!(
        module.handle_on_route(handle, body.clone()).await,
        no_binding
    );

    module.on_bind(&bind).await;
    assert!(matches!(module.handle_on_route(handle, body.clone()).await,
        HandlerOutcome::Error { code, .. } if code == "unavailable"));
    module.on_route_gone(&handle).await;
    assert_eq!(module.handle_on_route(handle, body).await, no_binding);
}

fn response(reply: Frame) -> Value {
    assert_eq!(reply.header.ty, FrameType::Response, "{reply:?}");
    serde_json::from_slice(&reply.body).unwrap()
}

fn error(reply: Frame) -> ErrorBody {
    assert_eq!(reply.header.ty, FrameType::Error, "{reply:?}");
    serde_json::from_slice(&reply.body).unwrap()
}

#[tokio::test]
async fn role_describe_conforms_before_the_store_opens() {
    let mut harness = ModuleHarness::start(
        |_| Fusiform::new("fusiform.jsonc".into(), Instant::now()),
        [],
    )
    .await;
    let route = bind(&mut harness, 1, false, false).await;
    let request_body = json!({"name": "role.describe", "arguments": {}});
    let first = request(&mut harness, route, request_body.clone()).await;
    let second = request(&mut harness, route, request_body).await;
    assert_eq!(first.body, second.body);
    let describe = tool_provider::describe::check_describe(&response(first)).unwrap();
    assert_eq!(describe.majors.len(), 1);
    assert_eq!(describe.majors[0].version, "tool-provider/v1");
    assert_eq!(describe.majors[0].ops, ["role.describe", "tool.catalog"]);
    assert_eq!(describe.tool_capabilities, ["fusiform:catalog.read/v1"]);
    harness.shutdown().await;
}

async fn catalog(harness: &mut ModuleHarness, route: RouteHandle, arguments: Value) -> Frame {
    request(
        harness,
        route,
        json!({"name": "tool.catalog", "arguments": arguments}),
    )
    .await
}

#[tokio::test]
async fn tool_catalog_without_preset_advertises_only_the_flow_read() {
    let mut harness = ModuleHarness::start(
        |_| Fusiform::new("fusiform.jsonc".into(), Instant::now()),
        [],
    )
    .await;
    let route = bind(&mut harness, 1, false, false).await;
    let full = response(catalog(&mut harness, route, json!({"params": {}})).await);
    let answer: tool_provider::catalog::CatalogAnswer =
        serde_json::from_value(full.clone()).unwrap();
    tool_provider::catalog::check_presets(&answer, None).unwrap();
    assert_eq!(answer.presets, ["head", "worker", "reader"]);
    let [get] = answer.tools.as_slice() else {
        panic!("expected one tool: {full}")
    };
    assert_eq!(get.name, "catalog.get");
    assert_eq!(full["tools"][0]["modes"], json!(["classic", "flow"]));
    assert_eq!(get.capabilities, ["fusiform:catalog.read/v1"]);
    tool_provider::catalog::check_modes(get).unwrap();
    tool_provider::catalog::check_flat_schema(&get.input_schema).unwrap();
    assert_eq!(
        get.schema_digest,
        tool_provider::catalog::schema_digest(&get.input_schema).unwrap()
    );
    let manifest = fusiform_module::manifest_json();
    let declared = manifest["provides"][0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "catalog.get")
        .unwrap();
    assert_eq!(get.input_schema, declared["schema"]);

    let digest_only = response(
        catalog(
            &mut harness,
            route,
            json!({"params": {}, "digest_only": true}),
        )
        .await,
    );
    assert_eq!(
        digest_only,
        json!({"generation": answer.generation, "catalog_digest": answer.catalog_digest})
    );
    harness.shutdown().await;
}

#[tokio::test]
async fn tool_catalog_named_presets_have_no_tools_and_unknown_presets_are_refused() {
    let (mut harness, _dir) = harness().await;
    let route = bind(&mut harness, 1, true, false).await;
    let default = response(catalog(&mut harness, route, json!({"params": {}})).await);
    for preset in ["head", "worker", "reader"] {
        let full =
            response(catalog(&mut harness, route, json!({"params": {}, "preset": preset})).await);
        assert_eq!(full["tools"], json!([]), "{preset}");
        assert!(full.get("presets").is_none(), "{preset}");
        assert_ne!(
            full["catalog_digest"], default["catalog_digest"],
            "{preset}"
        );
        let disabled = error(
            request(
                &mut harness,
                route,
                json!({"name": "catalog.get", "preset": preset}),
            )
            .await,
        );
        assert_eq!(disabled.code, "tool_disabled", "{preset}");
        assert_eq!(
            disabled.detail,
            Some(json!({"tool": "catalog.get"})),
            "{preset}"
        );
    }
    let refused = error(
        catalog(
            &mut harness,
            route,
            json!({"params": {}, "preset": "unknown"}),
        )
        .await,
    );
    assert_eq!(refused.code, "invalid_request");
    assert_eq!(refused.detail, Some(json!({"field": "preset"})));
    harness.shutdown().await;
}

#[tokio::test]
async fn declared_tool_call_errors_follow_the_role_without_changing_legacy_errors() {
    let (mut harness, _dir) = harness().await;
    let legacy = bind(&mut harness, 1, false, false).await;
    let declared = bind(&mut harness, 2, true, false).await;
    for (body, detail, code) in [
        (
            json!({"name": "catalog.unknown"}),
            json!({"tool": "catalog.unknown"}),
            "unknown_tool",
        ),
        (
            json!({"name": "catalog.get", "preset": "unknown"}),
            json!({"field": "preset"}),
            "invalid_request",
        ),
    ] {
        assert_eq!(
            error(request(&mut harness, legacy, body.clone()).await).code,
            "bad_request"
        );
        let refusal = error(request(&mut harness, declared, body).await);
        assert_eq!(refusal.code, code);
        assert_eq!(refusal.detail, Some(detail));
    }
    for (field, invalid) in [
        ("call_key", "not a key"),
        ("schema_pin", "not a pin"),
        ("fork_id", "not a fork"),
    ] {
        let mut body = json!({"name": "catalog.get", "arguments": {"provider_id": "opencode", "model_id": "signed-fixture"}});
        body[field] = json!(invalid);
        response(request(&mut harness, legacy, body.clone()).await);
        let refusal = error(request(&mut harness, declared, body).await);
        assert_eq!(refusal.code, "invalid_request", "{field}");
        assert_eq!(refusal.detail, Some(json!({"field": field})));
    }
    harness.shutdown().await;
}

#[tokio::test]
async fn flow_get_accepts_the_advertised_pin_but_not_a_stale_one() {
    let (mut harness, _dir) = harness().await;
    let discovery = bind(&mut harness, 1, true, false).await;
    let flow = bind(&mut harness, 2, true, true).await;
    let catalog = response(catalog(&mut harness, discovery, json!({"params": {}})).await);
    let tool: tool_provider::catalog::CatalogTool =
        serde_json::from_value(catalog["tools"][0].clone()).unwrap();
    let current = tool.schema_pin().encode().unwrap();
    let mut body = json!({"name": "catalog.get", "schema_pin": current,
        "arguments": {"provider_id": "opencode", "model_id": "signed-fixture"}});
    let catalog = response(request(&mut harness, flow, body.clone()).await);
    assert!(catalog["models"].get(MODEL).is_some());

    let stale = format!("tp1:catalog.get:{}:{}", "0".repeat(64), tool.semantics);
    body["schema_pin"] = json!(stale);
    let refusal = error(request(&mut harness, flow, body).await);
    assert_eq!(refusal.code, "tool_schema_changed");
    assert_eq!(
        refusal.detail,
        Some(json!({"tool": "catalog.get", "expected": stale, "current": current}))
    );
    harness.shutdown().await;
}
