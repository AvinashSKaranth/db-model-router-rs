//! Regression tests for security audit fixes from FINAL-REPORT.md.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use axum::body::Body;
use axum::http::{Request, StatusCode};
use dbmr::adapters::SqliteAdapter;
use dbmr::core::encryption::{decrypt, encrypt, is_encrypted, EncryptionConfig, EncryptionMeta};
use dbmr::core::events::EventSink;
use dbmr::core::filter::{data_to_filter, normalize_sort, MAX_FILTER_GROUPS, MAX_SORT_KEYS};
use dbmr::core::hooks::Context;
use dbmr::core::rules::{compile, validate_value};
use dbmr::core::types::{json_to_row, row_to_json, DbValue};
use dbmr::core::{Model, Query};
use dbmr::http::create_model_router;
use dbmr::http::formatter::format_csv;
use dbmr::schema::types::EncryptionOptions;
use dbmr::schema::validator::validate_schema;
use dbmr::DatabaseAdapter;
use indexmap::IndexMap;
use serde_json::{json, Value};
use sqlx::sqlite::SqlitePoolOptions;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

#[derive(Default)]
struct RecordingSink(Mutex<Vec<(String, String, Value)>>);

#[async_trait::async_trait]
impl EventSink for RecordingSink {
    async fn emit(&self, table: &str, operation: &str, data: Value) {
        self.0
            .lock()
            .unwrap()
            .push((table.to_string(), operation.to_string(), data));
    }
}

async fn setup_db() -> Arc<SqliteAdapter> {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::query(
        "CREATE TABLE items (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            tenant_id TEXT NOT NULL,
            code TEXT,
            email TEXT,
            profile TEXT
        )",
    )
    .execute(&pool)
    .await
    .unwrap();
    Arc::new(SqliteAdapter::new(pool))
}

#[test]
fn encryption_aad_rejects_cross_column_and_cross_table_transplant() {
    let key = [7u8; 32];
    let mut ring = HashMap::new();
    ring.insert(1, key);

    let env = encrypt("secret", &key, 1, "users.ssn").unwrap();
    assert_eq!(decrypt(&env, &ring, "users.ssn").unwrap(), "secret");
    assert!(decrypt(&env, &ring, "users.email").is_err());
    assert!(decrypt(&env, &ring, "admins.ssn").is_err());
}

#[test]
fn duplicate_case_variant_json_keys_are_all_encrypted_and_decrypted() {
    let rules = [compile("profile.dob", "encrypted|string").unwrap()];
    let meta = EncryptionMeta::from_rules(&rules);
    let cfg =
        EncryptionConfig::new("raw:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=", 1, None).unwrap();
    let mut r = json_to_row(&json!({"profile": {"dob": "1990-01-01", "DOB": "1991-02-02"}}));
    meta.encrypt_row(&cfg, &mut r, "users").unwrap();
    let enc = row_to_json(&r);
    assert!(is_encrypted(enc["profile"]["dob"].as_str().unwrap()));
    assert!(is_encrypted(enc["profile"]["DOB"].as_str().unwrap()));

    meta.decrypt_row(&cfg, &mut r, "users").unwrap();
    let dec = row_to_json(&r);
    assert_eq!(dec["profile"]["dob"], "1990-01-01");
    assert_eq!(dec["profile"]["DOB"], "1991-02-02");
}

#[tokio::test]
async fn hidden_parent_and_dotted_child_are_both_blocked() {
    let db = setup_db().await;
    let m1 = Model::builder(db.clone(), "items")
        .column("id", "integer")
        .column("tenant_id", "required|string")
        .column("profile", "object")
        .hidden(["profile.ssn"])
        .build()
        .unwrap();
    assert!(m1.is_hidden_column("profile"));
    assert!(m1.is_hidden_column("profile.ssn"));

    let m2 = Model::builder(db, "items")
        .column("id", "integer")
        .column("tenant_id", "required|string")
        .column("profile", "object")
        .column("profile.ssn", "string")
        .hidden(["profile"])
        .build()
        .unwrap();
    assert!(m2.is_hidden_column("profile"));
    assert!(m2.is_hidden_column("profile.ssn"));
}

#[tokio::test]
async fn http_strips_duplicate_case_variant_and_stringified_dotted_hidden_keys() {
    let db = setup_db().await;
    let model = Arc::new(
        Model::builder(db.clone(), "items")
            .column("id", "integer")
            .column("tenant_id", "required|string")
            .column("profile", "string")
            .hidden(["profile.ssn"])
            .build()
            .unwrap(),
    );
    let app = create_model_router(model);

    let req = Request::builder()
        .method("POST")
        .uri("/")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({
                "tenant_id": "t1",
                "profile": "{\"ssn\":\"leaked\",\"SSN\":\"also-leaked\",\"city\":\"NYC\"}"
            })
            .to_string(),
        ))
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);

    let stored = db
        .get(
            "items",
            &dbmr::core::filter::FilterExpr::empty(),
            &[],
            None,
            dbmr::core::types::GetOptions::default(),
        )
        .await
        .unwrap();
    let profile_text = stored.data[0]["profile"].as_str().unwrap();
    assert!(!profile_text.contains("leaked"));
    assert!(profile_text.contains("NYC"));
}

#[tokio::test]
async fn bulk_update_scoped_does_not_probe_other_tenants_unique_key() {
    let db = setup_db().await;
    let model = Model::builder(db, "items")
        .column("id", "integer")
        .column("tenant_id", "required|string")
        .column("email", "string")
        .unique(["email"])
        .require_scope(["tenant_id"])
        .build()
        .unwrap();

    let ctx_a = Context::default().with_scope([("tenant_id", "a")]);
    let ctx_b = Context::default().with_scope([("tenant_id", "b")]);
    model
        .insert(
            json_to_row(&json!({"tenant_id": "a", "email": "alice@a.com"})),
            &ctx_a,
        )
        .await
        .unwrap();

    // Nonexistent PK with tenant A's unique email must NOT return 409 Conflict.
    let res = model
        .update_many(
            vec![json_to_row(
                &json!({"id": 999_999, "tenant_id": "b", "email": "alice@a.com"}),
            )],
            &ctx_b,
        )
        .await
        .unwrap();
    assert_eq!(res.rows, 0);
}

#[tokio::test]
async fn upsert_rejects_duplicate_on_non_target_unique_key() {
    let db = setup_db().await;
    let model = Model::builder(db, "items")
        .column("id", "integer")
        .column("tenant_id", "required|string")
        .column("code", "string")
        .column("email", "string")
        .unique(["code"])
        .unique(["email"])
        .build()
        .unwrap();

    let ctx = Context::default();
    model
        .insert(
            json_to_row(&json!({"tenant_id": "t1", "code": "c1", "email": "taken@example.com"})),
            &ctx,
        )
        .await
        .unwrap();

    // Different conflict target `code`, colliding non-target `email`.
    let err = model
        .upsert(
            json_to_row(&json!({"tenant_id": "t1", "code": "c2", "email": "taken@example.com"})),
            &ctx,
        )
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 409);
}

#[tokio::test]
async fn delete_events_skip_zero_matches_and_emit_ids_not_raw_criteria() {
    let db = setup_db().await;
    let sink = Arc::new(RecordingSink::default());
    let model = Model::builder(db, "items")
        .column("id", "integer")
        .column("tenant_id", "required|string")
        .column("email", "string")
        .events(sink.clone())
        .build()
        .unwrap();

    let ctx = Context::default();
    let inserted = model
        .insert(
            json_to_row(&json!({"tenant_id": "t1", "email": "u@example.com"})),
            &ctx,
        )
        .await
        .unwrap()
        .unwrap();
    let id = inserted["id"].to_json();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    sink.0.lock().unwrap().clear();

    // Zero-match delete emits no event.
    let zero = model
        .remove(json!({"email": "nope@example.com"}), &ctx)
        .await
        .unwrap();
    assert_eq!(zero.rows, 0);
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    assert!(sink.0.lock().unwrap().is_empty());

    // Matching delete emits `[{"id": <id>}]`, never raw criteria.
    let deleted = model
        .remove(json!({"email": "u@example.com"}), &ctx)
        .await
        .unwrap();
    assert_eq!(deleted.rows, 1);
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let events = sink.0.lock().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].1, "delete");
    assert_eq!(events[0].2, json!([{"id": id}]));
}

#[test]
fn encryption_options_debug_redacts_keys() {
    let mut keys = IndexMap::new();
    keys.insert("1".to_string(), "raw:old-secret".to_string());
    let opts = EncryptionOptions {
        key: "raw:super-secret".to_string(),
        version: 2,
        keys: Some(keys),
    };
    let dbg = format!("{opts:?}");
    assert!(!dbg.contains("super-secret"));
    assert!(!dbg.contains("old-secret"));
    assert!(dbg.contains("[REDACTED]"));
}

#[test]
fn schema_validator_rejects_encrypted_or_undeclared_timestamps() {
    let schema = json!({
        "tables": {
            "users": {
                "pk": "id",
                "timestamps": {
                    "created_at": "secret_ts",
                    "modified_at": "missing_ts"
                },
                "columns": {
                    "id": "auto_increment",
                    "secret_ts": "encrypted|string"
                }
            }
        }
    });
    let errs = validate_schema(&schema).unwrap_err();
    assert!(errs
        .errors
        .iter()
        .any(|e| e.message.contains("cannot be an encrypted")));
    assert!(errs
        .errors
        .iter()
        .any(|e| e.message.contains("is not declared")));
}

#[tokio::test]
async fn model_builder_rejects_undeclared_unique_key() {
    let db = setup_db().await;
    let res = Model::builder(db, "items")
        .column("id", "integer")
        .column("tenant_id", "required|string")
        .unique(["does_not_exist"])
        .build();
    let err = res.err().expect("expected undeclared unique key error");
    assert_eq!(err.status_code(), 422);
}

#[test]
fn decimal_rule_rejects_sign_only_strings() {
    let rule = compile("amount", "decimal").unwrap();
    for bad in ["+", "-"] {
        let val = DbValue::Text(bad.to_string());
        assert!(
            validate_value(&rule, "amount", Some(&val)).is_some(),
            "{bad:?} should fail"
        );
    }
    let ok = DbValue::Text("-12.34".to_string());
    assert!(validate_value(&rule, "amount", Some(&ok)).is_none());
}

#[test]
fn query_filter_sort_and_page_limits_are_enforced() {
    let too_many_groups: Vec<Value> = (0..=MAX_FILTER_GROUPS)
        .map(|i| json!({"tenant_id": format!("t{i}")}))
        .collect();
    assert!(data_to_filter(&Value::Array(too_many_groups), "id").is_err());

    let sort_str = (0..25)
        .map(|i| {
            if i % 2 == 0 {
                "code".to_string()
            } else {
                "email".to_string()
            }
        })
        .chain((0..25).map(|i| format!("c{i}")))
        .collect::<Vec<_>>()
        .join(",");
    let sort_val = Value::String(sort_str);
    let keys = normalize_sort(&sort_val);
    assert_eq!(keys.len(), MAX_SORT_KEYS);

    let (q, _) = Query::from_json(&json!({"page": 999_999_999}), "id").unwrap();
    assert_eq!(q.pagination().0, dbmr::core::query::MAX_PAGE);
}

#[test]
fn csv_neutralizes_leading_whitespace_and_control_char_formulas() {
    let rows = vec![json!({"a": " =1+1", "b": "\u{0001}=HYPERLINK(\"http://x\")", "c": "ok"})];
    let csv = format_csv(&rows);
    assert!(csv.contains("' =1+1"));
    assert!(csv.contains("'\u{0001}=HYPERLINK"));
    assert!(csv.contains(",ok"));
}
