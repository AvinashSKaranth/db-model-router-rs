//! Targeted regression tests for the 2026-12-21 security & adapter audit fixes.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use axum::{
    body::Body,
    extract::Request,
    http::{Method, StatusCode},
    middleware::{self, Next},
    response::Response,
    Router,
};
use dbmr::adapters::compiler::{placeholder_hint, SqlDialect};
use dbmr::adapters::SqliteAdapter;
use dbmr::core::adapter::DatabaseAdapter;
use dbmr::core::encryption::EncryptionConfig;
use dbmr::core::events::EventSink;
use dbmr::core::filter::FilterExpr;
use dbmr::core::hooks::{Context, Scope};
use dbmr::core::json::json_safe_parse;
use dbmr::core::query::{Query, MAX_PAGE_SIZE};
use dbmr::core::types::{row, DbValue, GetOptions, RowMap, SortDirection, SortKey};
use dbmr::http::{create_model_router, format_csv, format_xml, ModelRouterState, RouterOptions};
use dbmr::schema::compile_columns;
use dbmr::Model;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

#[derive(Default, Clone)]
struct RecordingSink(Arc<Mutex<Vec<(String, String, Value)>>>);

#[async_trait::async_trait]
impl EventSink for RecordingSink {
    async fn emit(&self, table: &str, operation: &str, data: Value) {
        self.0
            .lock()
            .unwrap()
            .push((table.to_string(), operation.to_string(), data));
    }
}

async fn send(app: &Router, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let mut b = Request::builder()
        .method(Method::from_bytes(method.as_bytes()).unwrap())
        .uri(uri);
    let bytes = match body {
        Some(v) => {
            b = b.header("content-type", "application/json");
            serde_json::to_vec(&v).unwrap()
        }
        None => Vec::new(),
    };
    let resp = app
        .clone()
        .oneshot(b.body(Body::from(bytes)).unwrap())
        .await
        .unwrap();
    let st = resp.status();
    let raw = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let val = serde_json::from_slice(&raw).unwrap_or(Value::Null);
    (st, val)
}

async fn inject_scope(mut req: Request, next: Next) -> Response {
    req.extensions_mut()
        .insert(Scope::new([("tenant_id", json!(["A", "B"]))]));
    next.run(req).await
}

#[tokio::test]
async fn patch_null_cannot_bypass_array_scope() {
    let db = SqliteAdapter::connect("sqlite::memory:").await.unwrap();
    db.query(
        "CREATE TABLE docs (id INTEGER PRIMARY KEY AUTOINCREMENT, tenant_id TEXT, title TEXT NOT NULL)",
        &[],
    )
    .await
    .unwrap();
    db.query(
        "INSERT INTO docs (tenant_id, title) VALUES ('A', 'hello')",
        &[],
    )
    .await
    .unwrap();
    let model = Model::builder(db, "docs")
        .column("id", "integer")
        .column("tenant_id", "string|nullable")
        .column("title", "required|string")
        .build()
        .unwrap();

    let app = Router::new()
        .nest("/docs", create_model_router(model))
        .layer(middleware::from_fn(inject_scope));

    // Omitting the array-scoped column on PATCH is allowed.
    let (st, v) = send(&app, "PATCH", "/docs/1", Some(json!({"title": "updated"}))).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["tenant_id"], json!("A"));

    // Explicit null on the array-scoped column must be rejected with 422.
    let (st, v) = send(&app, "PATCH", "/docs/1", Some(json!({"tenant_id": null}))).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
}

#[tokio::test]
async fn events_redact_top_level_and_nested_encrypted_fields() {
    let db = SqliteAdapter::connect("sqlite::memory:").await.unwrap();
    db.query(
        "CREATE TABLE secrets (id INTEGER PRIMARY KEY AUTOINCREMENT, label TEXT, ssn TEXT, profile TEXT)",
        &[],
    )
    .await
    .unwrap();
    let cfg =
        EncryptionConfig::new("raw:YWFhYWFhYWFhYWFhYWFhYWFhYWFhYWFhYWFhYWFhYWE=", 1, None).unwrap();
    let sink = RecordingSink::default();
    let model = Model::builder(db, "secrets")
        .column("id", "integer")
        .column("label", "string")
        .column("ssn", "encrypted|string")
        .column("profile", "object")
        .column("profile.pin", "encrypted|string")
        .encryption(cfg)
        .events(Arc::new(sink.clone()))
        .build()
        .unwrap();

    model
        .insert(
            row([
                ("label", "one".into()),
                ("ssn", "123-45-6789".into()),
                ("profile", json!({"city": "NYC", "pin": "9999"}).into()),
            ]),
            &Context::new(),
        )
        .await
        .unwrap();
    model
        .insert_many(
            vec![row([
                ("label", "two".into()),
                ("ssn", "987-65-4321".into()),
                ("profile", json!({"city": "LA", "pin": "0000"}).into()),
            ])],
            &Context::new(),
        )
        .await
        .unwrap();

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let events = sink.0.lock().unwrap();
    assert_eq!(events.len(), 2);
    // Single insert event
    let single = &events[0].2;
    assert!(single.get("ssn").is_none(), "{single}");
    assert!(single["profile"].get("pin").is_none(), "{single}");
    assert_eq!(single["profile"]["city"], json!("NYC"));
    // Bulk insert event
    let bulk_row = &events[1].2[0];
    assert!(bulk_row.get("ssn").is_none(), "{bulk_row}");
    assert!(bulk_row["profile"].get("pin").is_none(), "{bulk_row}");
    assert_eq!(bulk_row["profile"]["city"], json!("LA"));
}

#[tokio::test]
async fn dotted_hidden_blocked_in_discover_and_text_json() {
    let db = SqliteAdapter::connect("sqlite::memory:").await.unwrap();
    db.query(
        "CREATE TABLE profiles (id INTEGER PRIMARY KEY AUTOINCREMENT, profile TEXT)",
        &[],
    )
    .await
    .unwrap();
    db.query(
        r#"INSERT INTO profiles (profile) VALUES ('{"ssn":"111","city":"Austin"}')"#,
        &[],
    )
    .await
    .unwrap();
    // `profile` declared as `string` (DbValue::Text) rather than `object`.
    let model = Model::builder(db, "profiles")
        .column("id", "integer")
        .column("profile", "string")
        .hidden(["profile.ssn"])
        .build()
        .unwrap();
    let app = Router::new().nest("/profiles", create_model_router(model.clone()));

    let (st, _) = send(&app, "DISCOVER", "/profiles?column=profile", None).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);

    let got = model.by_id(1, &Context::new()).await.unwrap().unwrap();
    let text = got["profile"].as_str().unwrap();
    assert!(!text.contains("111"), "{text}");
    assert!(text.contains("Austin"), "{text}");
}

#[tokio::test]
async fn distinct_values_excludes_nulls_before_limit() {
    let db = SqliteAdapter::connect("sqlite::memory:").await.unwrap();
    db.query(
        "CREATE TABLE tags (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT)",
        &[],
    )
    .await
    .unwrap();
    db.query("INSERT INTO tags (name) VALUES (NULL)", &[])
        .await
        .unwrap();
    for i in 1..=51 {
        db.query(
            "INSERT INTO tags (name) VALUES (?)",
            &[DbValue::Text(format!("tag-{i:02}"))],
        )
        .await
        .unwrap();
    }
    let vals = db
        .distinct_values("tags", "name", None, None, None, 51)
        .await
        .unwrap();
    assert_eq!(vals.len(), 51, "NULL must not consume a probe slot");
}

#[tokio::test]
async fn warm_discovery_cache_ignores_scoped_context() {
    let db = SqliteAdapter::connect("sqlite::memory:").await.unwrap();
    db.query(
        "CREATE TABLE items (id INTEGER PRIMARY KEY AUTOINCREMENT, tenant_id TEXT, cat TEXT)",
        &[],
    )
    .await
    .unwrap();
    db.query(
        "INSERT INTO items (tenant_id, cat) VALUES ('A', 'alpha'), ('B', 'beta')",
        &[],
    )
    .await
    .unwrap();
    let model = Model::builder(db, "items")
        .column("id", "integer")
        .column("tenant_id", "string")
        .column("cat", "string")
        .build()
        .unwrap();
    let state = ModelRouterState::new(Arc::new(model), RouterOptions::default());
    let scoped = Context::new().with_scope([("tenant_id", json!("A"))]);
    state.warm_discovery_cache(&scoped).await.unwrap();
    assert!(state.discovery_cache.read().await.is_none());
}

#[test]
fn json_safe_parse_is_depth_bounded() {
    let mut nested = json!({"leaf": 1});
    for _ in 0..18 {
        nested = Value::String(nested.to_string());
    }
    let out = json_safe_parse(&nested);
    // Stops recursing at MAX_SAFE_PARSE_DEPTH = 16; remaining layers stay a JSON string.
    assert!(out.is_string(), "{out}");
    assert!(out.as_str().unwrap().contains("leaf"), "{out}");
}

#[test]
fn placeholder_hint_covers_all_sql_dialects() {
    let p = [DbValue::Int(1)];
    assert!(placeholder_hint(
        SqlDialect::Postgres,
        "SELECT * FROM t WHERE id = ?",
        &p,
        "syntax error"
    )
    .contains("$1"));
    assert!(placeholder_hint(
        SqlDialect::Mysql,
        "SELECT * FROM t WHERE id = $1",
        &p,
        "syntax error"
    )
    .contains('?'));
    assert!(placeholder_hint(
        SqlDialect::Sqlite,
        "SELECT * FROM t WHERE id = @P1",
        &p,
        "syntax error"
    )
    .contains('?'));
    assert!(placeholder_hint(
        SqlDialect::Mssql,
        "SELECT * FROM t WHERE id = ?",
        &p,
        "incorrect syntax"
    )
    .contains("@P1"));
    assert!(placeholder_hint(
        SqlDialect::Oracle,
        "SELECT * FROM t WHERE id = ?",
        &p,
        "invalid parameter"
    )
    .contains(":1"));
    assert_eq!(
        placeholder_hint(
            SqlDialect::Postgres,
            "SELECT * FROM t WHERE id = ?",
            &[],
            "syntax error"
        ),
        ""
    );
    assert_eq!(
        placeholder_hint(
            SqlDialect::Postgres,
            "SELECT * FROM t WHERE id = ?",
            &p,
            "connection refused"
        ),
        ""
    );
}

#[test]
fn csv_and_xml_export_hardening() {
    let rows = [json!({"a,b": "-42", "bad tag": "\n=SUM(1)", "ctrl": "ok\x07\x08!"})];
    let csv = format_csv(&rows);
    assert!(csv.starts_with("\"a,b\",bad tag,ctrl\n"), "{csv}");
    assert!(csv.contains("'-42"), "{csv}");
    assert!(csv.contains("'\n=SUM(1)"), "{csv}");

    let xml = format_xml(&rows);
    assert!(xml.contains("<a_b>-42</a_b>"), "{xml}");
    assert!(xml.contains("<bad_tag>\n=SUM(1)</bad_tag>"), "{xml}");
    assert!(xml.contains("<ctrl>ok!</ctrl>"), "{xml}");
}

#[tokio::test]
async fn select_columns_preserves_included_relations() {
    let db = SqliteAdapter::connect("sqlite::memory:").await.unwrap();
    db.query(
        "CREATE TABLE authors (id INTEGER PRIMARY KEY, name TEXT)",
        &[],
    )
    .await
    .unwrap();
    db.query(
        "CREATE TABLE books (id INTEGER PRIMARY KEY, author_id INTEGER, title TEXT)",
        &[],
    )
    .await
    .unwrap();
    db.query("INSERT INTO authors VALUES (1, 'Ada')", &[])
        .await
        .unwrap();
    db.query("INSERT INTO books VALUES (10, 1, 'Notes')", &[])
        .await
        .unwrap();
    let books = Model::builder(db.clone(), "books")
        .column("id", "integer")
        .column("author_id", "integer")
        .column("title", "string")
        .build()
        .unwrap();
    let authors = Model::builder(db, "authors")
        .column("id", "integer")
        .column("name", "string")
        .build()
        .unwrap()
        .has_many("books", &books, "author_id");
    let app = Router::new().nest("/authors", create_model_router(authors));

    let (st, body) = send(
        &app,
        "GET",
        "/authors/1?select_columns=name&include=books",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["name"], json!("Ada"));
    assert!(body.get("id").is_none(), "{body}");
    assert_eq!(body["books"][0]["title"], json!("Notes"), "{body}");
}

#[tokio::test]
async fn sqlite_offset_without_limit_and_patch_unique_check() {
    let db = SqliteAdapter::connect("sqlite::memory:").await.unwrap();
    db.query(
        "CREATE TABLE users (id INTEGER PRIMARY KEY AUTOINCREMENT, email TEXT NOT NULL)",
        &[],
    )
    .await
    .unwrap();
    db.query(
        "INSERT INTO users (email) VALUES ('a@x.io'), ('b@x.io')",
        &[],
    )
    .await
    .unwrap();

    let res = db
        .get(
            "users",
            &FilterExpr::empty(),
            &[SortKey {
                column: "id".into(),
                direction: SortDirection::Asc,
            }],
            None,
            GetOptions {
                count: true,
                limit: None,
                offset: Some(1),
            },
        )
        .await
        .unwrap();
    assert_eq!(res.count, 2);
    assert_eq!(res.data.len(), 1);
    assert_eq!(res.data[0]["email"].as_str(), Some("b@x.io"));

    let users = Model::builder(db, "users")
        .column("id", "integer")
        .column("email", "required|string")
        .unique(["email"])
        .build()
        .unwrap();
    let mut patch_row = RowMap::new();
    patch_row.insert("id".into(), DbValue::Int(2));
    patch_row.insert("email".into(), DbValue::Text("a@x.io".into()));
    let err = users.patch(patch_row, &Context::new()).await.unwrap_err();
    assert_eq!(err.status_code(), 409);
}

#[test]
fn query_clamps_limit_dedupes_include_and_schema_keeps_deep_encrypted_path() {
    let (q, _) = Query::from_json(&json!({"limit": 9999, "include": "a,a,b,b"}), "id").unwrap();
    assert_eq!(q.limit, Some(MAX_PAGE_SIZE));
    assert_eq!(q.include, vec!["a", "b"]);

    let mut cols = indexmap::IndexMap::new();
    cols.insert("id".to_string(), "auto_increment".to_string());
    cols.insert("profile".to_string(), "object".to_string());
    cols.insert(
        "profile.address.ssn".to_string(),
        "encrypted|string".to_string(),
    );
    let compiled = compile_columns(&cols);
    let col = compiled
        .iter()
        .find(|c| c.name == "profile.address.ssn")
        .unwrap();
    let path = col.encrypted_path.as_ref().unwrap();
    assert_eq!(path.parent_col.as_str(), "profile");
    assert_eq!(path.nested_key.as_str(), "address.ssn");
}
