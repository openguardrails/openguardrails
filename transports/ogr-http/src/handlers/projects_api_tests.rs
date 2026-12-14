//! Projects through the router: CRUD, rosters, member caps, data access and
//! the inference answer.

use super::*;

async fn new_project(app: &Router, body: Value) -> Value {
    let (s, v) = as_admin(app, "POST", "/api/governance/projects", body).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    v["project"].clone()
}

fn eval_body() -> Value {
    json!({
        "name": "claude-eval",
        "description": "Q3 evaluation of Anthropic models",
        "access_rule": "union",
        "accounting_mode": "project_only",
        "split_policy": "equal",
        "calendar_aligned": true,
        "budgets": [{"max_limit": 5000, "reset_duration": "1Q"}],
        "rate_limit": {"request_max_limit": 2, "request_reset_duration": "1h"},
        "provider_configs": [{"provider_name": "anthropic", "all_models_allowed": true}],
    })
}

#[tokio::test]
async fn projects_crud_members_and_caps() {
    let app = auth_app().await;
    let alice = create_user(&app, json!({"email": "alice@example.com", "role_id": "2"})).await;
    let bob = create_user(&app, json!({"email": "bob@example.com", "role_id": "2"})).await;
    let carol = create_user(&app, json!({"email": "carol@example.com", "role_id": "2"})).await;

    // access_rule is required; members, mixed wildcards and unknown keys are refused.
    let (s, v) = as_admin(
        &app,
        "POST",
        "/api/governance/projects",
        json!({"name": "x"}),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    for bad in [
        json!({"name": "x", "access_rule": "union", "members": [{"user_id": alice}]}),
        json!({"name": "x", "access_rule": "union", "provider_configs": [{"provider_name": "openai", "allowed_models": ["*", "gpt-4o"]}]}),
        json!({"name": "x", "access_rule": "union", "provider_configs": [{"provider_name": "openai", "key_ids": ["nope"]}]}),
        json!({"name": "x", "access_rule": "sideways"}),
    ] {
        let (s, v) = as_admin(&app, "POST", "/api/governance/projects", bad.clone()).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{bad}: {v}");
    }

    let p = new_project(&app, eval_body()).await;
    let pid = p["id"].as_str().unwrap().to_string();
    assert_eq!(p["status"], "active");
    assert_eq!(p["membership_mode"], "explicit");
    assert_eq!(p["empty_roster"], true);
    assert_eq!(p["permits_nothing"], false);
    assert_eq!(p["use_headers"]["x-ogr-project-name"], "claude-eval");
    assert_eq!(p["budgets"][0]["max_limit"], 5000.0);
    assert_eq!(p["budgets"][0]["current_usage"], 0.0);
    let budget_id = p["budgets"][0]["id"].as_str().unwrap().to_string();
    let (s, _) = as_admin(&app, "POST", "/api/governance/projects", eval_body()).await;
    assert_eq!(s, StatusCode::CONFLICT, "names are unique");

    // Equal split: each member gets half of every cap.
    let uri = format!("/api/governance/projects/{pid}/members");
    let (s, v) = as_admin(
        &app,
        "POST",
        &uri,
        json!({"members": [{"user_id": alice}, {"user_id": bob}]}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["redivided"], true);
    let members = v["members"].as_array().unwrap();
    assert_eq!(members.len(), 2);
    let a = members
        .iter()
        .find(|m| m["user_id"] == alice.as_str())
        .unwrap();
    assert_eq!(a["user_email"], "alice@example.com");
    assert_eq!(a["budget_shares"][0]["max_limit"], 2500.0);
    assert_eq!(a["rate_limit_shares"][0]["request_max_limit"], 1);
    let a_id = a["id"].as_str().unwrap().to_string();
    // A third member would leave a slice of zero requests: refused.
    let (s, v) = as_admin(&app, "POST", &uri, json!({"user_id": carol})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(v.to_string().contains("too small"), "{v}");
    // Hand caps belong to no-split projects.
    let (s, _) = as_admin(
        &app,
        "PUT",
        &format!("{uri}/{a_id}"),
        json!({"budget_shares": []}),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);

    // Switch to no split: the equal slices go, hand caps can be set.
    let (s, v) = as_admin(
        &app,
        "PUT",
        &format!("/api/governance/projects/{pid}"),
        json!({"split_policy": "none"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (_, v) = as_admin(&app, "GET", &uri, Value::Null).await;
    assert!(
        v["members"][0]["budget_shares"]
            .as_array()
            .unwrap()
            .is_empty(),
        "{v}"
    );
    let (s, v) = as_admin(
        &app,
        "PUT",
        &format!("{uri}/{a_id}"),
        json!({"budget_shares": [{"source_budget_id": budget_id, "share_value": 30, "share_type": "percent"}]}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["member"]["budget_shares"][0]["max_limit"], 1500.0);
    let (s, _) = as_admin(
        &app,
        "PUT",
        &format!("{uri}/{a_id}"),
        json!({"budget_shares": [{"source_budget_id": "other", "share_value": 1}]}),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    // The member path takes a user id too.
    let (s, _) = as_admin(&app, "PUT", &format!("{uri}/{alice}"), json!({})).await;
    assert_eq!(s, StatusCode::OK);

    // Read-then-patch: omitted fields stay, null clears.
    let put = |body: Value| {
        let app = app.clone();
        let uri = format!("/api/governance/projects/{pid}");
        async move { as_admin(&app, "PUT", &uri, body).await }
    };
    let (_, v) = put(json!({"disable_content_logging": true, "is_active": false})).await;
    assert_eq!(v["project"]["disable_content_logging"], true);
    assert_eq!(v["project"]["status"], "disabled");
    assert_eq!(v["project"]["accounting_mode"], "project_only");
    let (_, v) = put(json!({"disable_content_logging": null, "is_active": true})).await;
    assert!(v["project"].get("disable_content_logging").is_none(), "{v}");
    // Restating a budget by id keeps it.
    let (_, v) = put(json!({"budgets": [{"id": budget_id, "max_limit": 6000, "reset_duration": "1Q"}], "reset_budget_usage": true})).await;
    assert_eq!(v["project"]["budgets"][0]["id"], budget_id.as_str());
    assert_eq!(v["project"]["budgets"][0]["max_limit"], 6000.0);

    // Lists, search, a user's projects.
    let (_, v) = as_admin(
        &app,
        "GET",
        "/api/governance/projects?search=EVAL&is_active=true&limit=200",
        Value::Null,
    )
    .await;
    assert_eq!(v["total_count"], 1);
    assert_eq!(v["limit"], 100, "page size is clamped");
    let (_, v) = as_admin(
        &app,
        "GET",
        "/api/governance/projects?is_active=false",
        Value::Null,
    )
    .await;
    assert_eq!(v["total_count"], 0);
    let (_, v) = as_admin(
        &app,
        "GET",
        "/api/governance/projects/claude-eval",
        Value::Null,
    )
    .await;
    assert_eq!(v["project"]["id"], pid.as_str(), "by name too");
    let (_, v) = as_admin(
        &app,
        "GET",
        &format!("/api/governance/users/{alice}/projects"),
        Value::Null,
    )
    .await;
    assert_eq!(v["count"], 1);
    assert_eq!(v["projects"][0]["membership"]["user_id"], alice.as_str());

    // Open membership needs an empty roster.
    let (s, _) = put(json!({"membership_mode": "open"})).await;
    assert_eq!(s, StatusCode::CONFLICT);
    let (s, _) = as_admin(&app, "DELETE", &format!("{uri}/{a_id}"), Value::Null).await;
    assert_eq!(s, StatusCode::OK);
    let (_, v) = as_admin(&app, "GET", &uri, Value::Null).await;
    assert_eq!(v["count"], 1);

    let (s, _) = as_admin(
        &app,
        "DELETE",
        &format!("/api/governance/projects/{pid}"),
        Value::Null,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = as_admin(
        &app,
        "GET",
        &format!("/api/governance/projects/{pid}"),
        Value::Null,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (_, v) = as_admin(
        &app,
        "GET",
        &format!("/api/governance/users/{alice}/projects"),
        Value::Null,
    )
    .await;
    assert_eq!(v["count"], 0);
}

/// Membership is a visibility path: an own-data user sees projects they
/// belong to, with only their own row of the roster.
#[tokio::test]
async fn project_visibility_follows_membership_and_scope() {
    let app = auth_app().await;
    let (s, v) = as_admin(
        &app,
        "POST",
        "/api/governance/rbac/roles",
        json!({"name": "member", "dac": "own-data", "permissions": [{"resource": "Projects", "operation": "View"}]}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let role = v["role"]["id"].as_str().unwrap().to_string();
    let alice = create_user(
        &app,
        json!({"email": "alice@example.com", "role_id": role, "password": "alice-pw-123"}),
    )
    .await;
    let bob = create_user(&app, json!({"email": "bob@example.com", "role_id": "2"})).await;
    create_user(
        &app,
        json!({"email": "dave@example.com", "role_id": role, "password": "dave-pw-123"}),
    )
    .await;
    let p = new_project(&app, json!({"name": "eval", "access_rule": "union"})).await;
    let pid = p["id"].as_str().unwrap();
    new_project(&app, json!({"name": "other", "access_rule": "union"})).await;
    let (s, _) = as_admin(
        &app,
        "POST",
        &format!("/api/governance/projects/{pid}/members"),
        json!({"user_ids": [alice, bob]}),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    let tok = login(&app, "alice@example.com", "alice-pw-123").await;
    let (_, v) = with_token(
        &app,
        &tok,
        "GET",
        "/api/governance/projects",
        Value::Null,
        &[],
    )
    .await;
    assert_eq!(v["total_count"], 1, "{v}");
    assert_eq!(v["projects"][0]["visible_member_count"], 1);
    let (_, v) = with_token(
        &app,
        &tok,
        "GET",
        &format!("/api/governance/projects/{pid}/members"),
        Value::Null,
        &[],
    )
    .await;
    assert_eq!(v["count"], 1);
    assert_eq!(v["members"][0]["user_id"], alice.as_str());
    // View only: no changes.
    let (s, _) = with_token(
        &app,
        &tok,
        "PUT",
        &format!("/api/governance/projects/{pid}"),
        json!({"is_active": false}),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    let tok = login(&app, "dave@example.com", "dave-pw-123").await;
    let (_, v) = with_token(
        &app,
        &tok,
        "GET",
        "/api/governance/projects",
        Value::Null,
        &[],
    )
    .await;
    assert_eq!(v["total_count"], 0, "{v}");
    let (s, _) = with_token(
        &app,
        &tok,
        "GET",
        &format!("/api/governance/projects/{pid}"),
        Value::Null,
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

/// Inference: a named project is resolved before serving; unknown → 403
/// (never silently ignored).
#[tokio::test]
async fn inference_answers_for_named_projects() {
    let (app, state) = app_with(None).await;
    state.engine.add_plugin(state.governance.clone());
    let chat = json!({"model": "openai/gpt-4o", "messages": [{"role": "user", "content": "hi"}]});
    let (s, v, _) = call_h(
        &app,
        "POST",
        "/v1/chat/completions",
        chat.clone(),
        &[("x-ogr-project-name", "nope")],
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert_eq!(v["error"]["type"], "access_blocked");
    assert_eq!(
        v["error"]["message"],
        "project \"nope\" not found. It does not exist or does not admit this request."
    );
    let (s, v, _) = call_h(
        &app,
        "POST",
        "/v1/chat/completions",
        chat,
        &[("x-bf-project-id", "nope")],
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
}

#[tokio::test]
async fn config_json_declares_projects() {
    let cfg = json!({"governance": {"projects": [
        {"name": "claude-code", "access_rule": "union", "membership_mode": "open",
         "budgets": [{"max_limit": 5000, "reset_duration": "1M"}]},
        {"name": "bad", "access_rule": "union", "members": [{"user_id": "x"}]},
    ]}});
    let (app, state) = app_with(None).await;
    crate::handlers::projects::apply_config(&state, &cfg).await;
    let (_, v) = call(&app, "GET", "/api/governance/projects", Value::Null).await;
    let names: Vec<&str> = v["projects"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        vec!["claude-code"],
        "a declaration with members is rejected"
    );
    assert_eq!(v["projects"][0]["membership_mode"], "open");
    // Unchanged declarations leave dashboard edits alone.
    let id = v["projects"][0]["id"].as_str().unwrap().to_string();
    call(
        &app,
        "PUT",
        &format!("/api/governance/projects/{id}"),
        json!({"description": "edited"}),
    )
    .await;
    crate::handlers::projects::apply_config(&state, &cfg).await;
    let (_, v) = call(
        &app,
        "GET",
        &format!("/api/governance/projects/{id}"),
        Value::Null,
    )
    .await;
    assert_eq!(v["project"]["description"], "edited");
}
