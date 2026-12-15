use super::{now_ms, store_boot_tests, CatalogStore, Fusiform};
use fusiform_protocol::CatalogGetResponse;
use serde_json::{json, Value};
use std::sync::Arc;
use subc_client_rs::test_support::ModuleHarness;
use subc_client_rs::{RouteBindRequest, RouteHandle};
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
    management: bool,
    flow: bool,
) -> RouteHandle {
    let module_id = fusiform_module::MODULE_ID.into();
    let target = if management {
        RouteTarget::ManagementSurface { module_id }
    } else {
        RouteTarget::ToolProvider { module_id }
    };
    let mut request = RouteBindRequest::new(
        RouteHandle::detached(channel, 1),
        target,
        BindIdentity::new("test", "fusiform"),
    );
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
    timeout(Duration::from_secs(5), harness.bind_route(request))
        .await
        .expect("bind a catalog route")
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
    let tool = bind(&mut harness, 1, false, true).await;
    let management = bind(&mut harness, 2, true, true).await;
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
        for (surface, route, body) in [
            ("tool", tool, json!({"name": name, "arguments": args})),
            (
                "management",
                management,
                json!({"method": name, "params": args}),
            ),
        ] {
            let reply = request(&mut harness, route, body).await;
            let description = format!("{surface} {name} with dry_run={mode:?}");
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
refuses!(
    refuses_unknown_operation,
    "catalog.unknown",
    json!({}),
    false
);

#[tokio::test]
async fn flow_management_get_serves_the_same_catalog_as_the_tool() {
    let (mut harness, _dir) = harness().await;
    let tool = bind(&mut harness, 1, false, false).await;
    let flow_tool = bind(&mut harness, 2, false, true).await;
    let flow_management = bind(&mut harness, 3, true, true).await;
    let management = bind(&mut harness, 4, true, false).await;
    let args = json!({"provider_id": "opencode", "model_id": "signed-fixture", "at_ms": now_ms()});
    let tool_body = json!({"name": "catalog.get", "arguments": args});
    let expected = request(&mut harness, tool, tool_body.clone()).await;
    assert_eq!(expected.header.ty, FrameType::Response, "{expected:?}");
    let catalog: CatalogGetResponse = serde_json::from_slice(&expected.body).unwrap();
    assert!(catalog.models.contains_key(MODEL));

    let reply = request(&mut harness, flow_tool, tool_body).await;
    assert_eq!(reply.header.ty, FrameType::Response, "{reply:?}");
    assert_eq!(reply.body, expected.body);

    for route in [flow_management, management] {
        let reply = request(
            &mut harness,
            route,
            json!({"method": "catalog.get", "params": args}),
        )
        .await;
        assert_eq!(reply.header.ty, FrameType::Response, "{reply:?}");
        assert_eq!(
            reply.body,
            [b"{\"result\":".as_slice(), &expected.body, b"}"].concat()
        );
    }

    // The concurrent flow bindings must not restrict the ordinary tool route.
    let status = request(&mut harness, tool, json!({"name": "catalog.status"})).await;
    assert_eq!(status.header.ty, FrameType::Response, "{status:?}");
    harness.shutdown().await;
}

#[tokio::test]
async fn flow_management_get_validates_catalog_params_like_the_tool() {
    let (mut harness, _dir) = harness().await;
    let tool = bind(&mut harness, 1, false, false).await;
    let flow_management = bind(&mut harness, 2, true, true).await;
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
            flow_management,
            json!({"method": "catalog.get", "params": args}),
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
