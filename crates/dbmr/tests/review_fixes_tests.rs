//! Regressions for the write-safety review: delete guard, update/patch targeting,
//! envelope-shaped input, DISCOVER method override, nested path parameters, bulk hooks,
//! builder and schema validation.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use dbmr::adapters::SqliteAdapter;
use dbmr::core::filter::{FilterExpr, Operator};
use dbmr::core::hooks::{Context, ModelHooks};
use dbmr::core::types::row;
use dbmr::core::{AppError, EncryptionConfig, Model, Query};
use dbmr::http::create_model_router;
use dbmr::schema::{parse_schema, print_schema};
use dbmr::DatabaseAdapter;
use serde_json::{json, Value};
use sqlx::sqlite::SqlitePoolOptions;
use std::sync::Arc;
use tower::ServiceExt;

async fn db() -> Arc<SqliteAdapter> {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    for sql in [
        "CREATE TABLE users (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL,
            email TEXT NOT NULL UNIQUE, note TEXT, tenant_id TEXT, secret TEXT)",
        "CREATE TABLE books (id INTEGER PRIMARY KEY AUTOINCREMENT, author_id INTEGER NOT NULL,
            title TEXT NOT NULL)",
    ] {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    Arc::new(SqliteAdapter::new(pool))
}

fn users(db: Arc<SqliteAdapter>) -> dbmr::core::model::ModelBuilder {
    Model::builder(db, "users")
        .column("id", "integer")
        .column("name", "required|string")
        .column("email", "required|email")
        .column("note", "string")
        .column("tenant_id", "string")
        .unique(["email"])
}

async fn send(
    app: &Router,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    body: Value,
) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let body = if body.is_null() {
        Body::empty()
    } else {
        Body::from(body.to_string())
    };
    let res = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn seed(m: &Model) {
    let ctx = Context::new();
    for (name, email, tenant) in [("Ann", "ann@x.io", "a"), ("Bob", "bob@x.io", "b")] {
        m.insert(
            row([
                ("name", name.into()),
                ("email", email.into()),
                ("tenant_id", tenant.into()),
            ]),
            &ctx,
        )
        .await
        .unwrap();
    }
}

async fn count(m: &Model) -> u64 {
    m.count(&Query::new(), &Context::new()).await.unwrap()
}

#[test]
fn unbounded_filters_are_recognised() {
    let pk = "id";
    let f = |v: Value| FilterExpr::from_json(&v, pk).unwrap();
    assert!(f(json!({})).is_unbounded());
    assert!(f(json!({"filter": [[["name", "=", "x"]], []]})).is_unbounded());
    assert!(f(json!([{"name": "x"}, {}])).is_unbounded());
    assert!(f(json!({"name": "%"})).is_unbounded());
    assert!(FilterExpr::default()
        .and("id", Operator::NotIn, json!([]))
        .is_unbounded());
    assert!(!f(json!({"name": "x"})).is_unbounded());
    assert!(!f(json!({"name": "%x%"})).is_unbounded());
    // A pattern operand is always text, so no adapter can read it as "match all".
    let like = FilterExpr::default().and("age", Operator::Like, 5i64);
    assert_eq!(
        like.groups[0][0].value,
        dbmr::core::types::DbValue::Text("5".into())
    );
    assert!(f(json!({"filter": [[["name", "like", null]]]})).is_unbounded());
    // Reads keep the bounded branch only.
    assert_eq!(
        f(json!([{"name": "x"}, {}])).normalized(),
        f(json!({"name": "x"}))
    );
}

#[tokio::test]
async fn delete_with_an_always_true_branch_is_refused() {
    let m = users(db().await).build().unwrap();
    seed(&m).await;
    let app = create_model_router(m.clone());
    for body in [
        json!({"filter": [[["name", "=", "nobody"]], []]}),
        json!({"data": [{"name": "nobody"}, {}]}),
        json!({"name": "%"}),
    ] {
        let (st, v) = send(&app, "DELETE", "/", &[], body.clone()).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{body} -> {v}");
    }
    // Same through the model with a scope: the scope alone must not become the filter.
    let scoped = Context::new().with_scope([("tenant_id", json!("a"))]);
    let err = m
        .remove(json!({"filter": [[["name", "=", "nobody"]], []]}), &scoped)
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 400);
    assert_eq!(count(&m).await, 2);
}

#[tokio::test]
async fn update_changes_only_the_row_its_primary_key_names() {
    let m = users(db().await).build().unwrap();
    seed(&m).await;
    let app = create_model_router(m.clone());
    let ctx = Context::new();

    // PUT /1 carrying Bob's unique email must not be routed to Bob's row.
    let (st, _) = send(
        &app,
        "PUT",
        "/1",
        &[],
        json!({"name": "Hijack", "email": "bob@x.io"}),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);
    // Its own unique value is not a conflict.
    let (st, v) = send(
        &app,
        "PUT",
        "/1",
        &[],
        json!({"name": "Ann", "email": "ann@x.io"}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let bob = m.by_id(2, &ctx).await.unwrap().unwrap();
    assert_eq!(bob["name"].as_str(), Some("Bob"));
    let ann = m.by_id(1, &ctx).await.unwrap().unwrap();
    assert_eq!(ann["name"].as_str(), Some("Ann"));

    // Update never inserts: an unknown id is no row, from the model and from bulk PUT.
    let ghost = row([
        ("id", 99i64.into()),
        ("name", "Ghost".into()),
        ("email", "ghost@x.io".into()),
    ]);
    assert!(m.update(ghost, &ctx).await.unwrap().is_none());
    let (st, v) = send(
        &app,
        "PUT",
        "/",
        &[],
        json!({"data": [{"id": 98, "name": "Ghost", "email": "g2@x.io"}]}),
    )
    .await;
    assert_eq!((st, &v["rows"]), (StatusCode::OK, &json!(0)), "{v}");
    assert_eq!(count(&m).await, 2);
}

#[tokio::test]
async fn patch_touches_only_supplied_columns_and_never_creates() {
    let m = users(db().await).build().unwrap();
    seed(&m).await;
    let ctx = Context::new();
    // A change made by someone else after the client read the row.
    m.adapter()
        .query("UPDATE users SET note = 'kept' WHERE id = 1", &[])
        .await
        .unwrap();
    let out = m
        .patch(row([("id", 1i64.into()), ("name", "Ann2".into())]), &ctx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(out["name"].as_str(), Some("Ann2"));
    assert_eq!(out["note"].as_str(), Some("kept"));
    assert_eq!(out["email"].as_str(), Some("ann@x.io"));

    let none = m
        .patch(row([("id", 77i64.into()), ("name", "x".into())]), &ctx)
        .await
        .unwrap();
    assert!(none.is_none());
    assert_eq!(count(&m).await, 2);
}

#[tokio::test]
async fn envelope_shaped_input_is_stored_as_plaintext_and_reads_keep_working() {
    let cfg =
        EncryptionConfig::new("raw:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=", 1, None).unwrap();
    let m = users(db().await)
        .column("secret", "encrypted|string")
        .encryption(cfg)
        .build()
        .unwrap();
    let app = create_model_router(m.clone());
    let forged = "enc:v1:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    let (st, v) = send(
        &app,
        "POST",
        "/",
        &[],
        json!({"name": "Eve", "email": "eve@x.io", "secret": forged}),
    )
    .await;
    assert_eq!(
        (st, v["secret"].as_str()),
        (StatusCode::CREATED, Some(forged))
    );
    // The stored value is a real envelope around the forged text, so the list still reads.
    let (st, v) = send(&app, "GET", "/", &[], Value::Null).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["data"][0]["secret"].as_str(), Some(forged));
    let raw = m
        .adapter()
        .query("SELECT secret FROM users", &[])
        .await
        .unwrap();
    assert_ne!(raw[0]["secret"].as_str(), Some(forged));
}

#[tokio::test]
async fn discover_method_override_works_on_collections_only() {
    let m = users(db().await).build().unwrap();
    seed(&m).await;
    let app = create_model_router(m.clone());
    let over = [("x-http-method-override", "discover")];

    let (st, v) = send(&app, "POST", "/", &over, Value::Null).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["table"], "users");
    let (st, v) = send(&app, "POST", "/?column=name", &over, Value::Null).await;
    assert_eq!((st, &v["mode"]), (StatusCode::OK, &json!("fixed")), "{v}");
    let (st, v) = send(
        &app,
        "POST",
        "/",
        &over,
        json!({"column": "name", "q": "an"}),
    )
    .await;
    assert_eq!((st, &v["values"]), (StatusCode::OK, &json!(["Ann"])), "{v}");

    // On an item path it is 405, and it must not fall through to an insert.
    let body = json!({"name": "Zed", "email": "zed@x.io"});
    let (st, _) = send(&app, "POST", "/1", &over, body).await;
    assert_eq!(st, StatusCode::METHOD_NOT_ALLOWED);
    // Only DISCOVER can be overridden; anything else is a plain POST.
    let (st, _) = send(
        &app,
        "POST",
        "/",
        &[("x-http-method-override", "DELETE")],
        json!({"name": "Cy", "email": "cy@x.io"}),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(count(&m).await, 3);
}

#[tokio::test]
async fn nested_path_parameters_are_literal_filters_on_get_and_query() {
    let books = Model::builder(db().await, "books")
        .column("id", "integer")
        .column("author_id", "required|integer")
        .column("title", "required|string")
        .build()
        .unwrap();
    let ctx = Context::new();
    for (author, title) in [(1i64, "a1"), (1, "a2"), (2, "b1")] {
        books
            .insert(
                row([("author_id", author.into()), ("title", title.into())]),
                &ctx,
            )
            .await
            .unwrap();
    }
    let app = Router::new().nest("/authors/{author_id}/books", create_model_router(books));
    for method in ["GET", "QUERY"] {
        let (st, v) = send(&app, method, "/authors/1/books", &[], Value::Null).await;
        assert_eq!((st, &v["count"]), (StatusCode::OK, &json!(2)), "{method}");
        // `%`, `!1` and `>=0` are values, not operators.
        for id in ["%25", "!1", "%3E%3D0"] {
            let uri = format!("/authors/{id}/books");
            let (st, v) = send(&app, method, &uri, &[], Value::Null).await;
            assert_eq!(
                (st, &v["count"]),
                (StatusCode::OK, &json!(0)),
                "{method} {id}"
            );
        }
        // The path wins over a client filter on the same column, in every OR group.
        let (_, v) = send(
            &app,
            "QUERY",
            "/authors/1/books",
            &[],
            json!({"filter": [[["author_id", "=", 2]], [["title", "=", "b1"]]]}),
        )
        .await;
        assert_eq!(v["count"], 0);
        let (st, _) = send(&app, method, "/authors/2/books/1", &[], Value::Null).await;
        assert_eq!(st, StatusCode::NOT_FOUND, "{method}");
        let (st, v) = send(&app, method, "/authors/1/books/1", &[], Value::Null).await;
        assert_eq!(
            (st, &v["title"]),
            (StatusCode::OK, &json!("a1")),
            "{method}"
        );
    }
    let (st, v) = send(
        &app,
        "DISCOVER",
        "/authors/2/books?column=title",
        &[],
        Value::Null,
    )
    .await;
    assert_eq!((st, &v["values"]), (StatusCode::OK, &json!(["b1"])), "{v}");
}

#[tokio::test]
async fn nested_path_parameters_confine_writes_and_survive_read_hooks() {
    // A hook that replaces the whole filter must not lift the parent constraint.
    let books = Model::builder(db().await, "books")
        .column("id", "integer")
        .column("author_id", "required|integer")
        .column("title", "required|string")
        .hooks(ModelHooks::new().before_find(|_, _| async { Ok(FilterExpr::empty()) }))
        .build()
        .unwrap();
    let ctx = Context::new();
    for (author, title) in [(1i64, "a1"), (2, "b1")] {
        books
            .insert(
                row([("author_id", author.into()), ("title", title.into())]),
                &ctx,
            )
            .await
            .unwrap();
    }
    let app = Router::new()
        .nest(
            "/authors/{author_id}/books",
            create_model_router(books.clone()),
        )
        .nest("/by/{nope}/books", create_model_router(books.clone()));
    let (_, v) = send(&app, "GET", "/authors/1/books", &[], Value::Null).await;
    assert_eq!(v["count"], 1);

    // Another author's book is out of reach for every write.
    let body = json!({"author_id": 1, "title": "stolen"});
    for method in ["PUT", "PATCH", "DELETE"] {
        let (st, _) = send(&app, method, "/authors/1/books/2", &[], body.clone()).await;
        assert_eq!(st, StatusCode::NOT_FOUND, "{method}");
    }
    let (st, v) = send(
        &app,
        "DELETE",
        "/authors/1/books",
        &[],
        json!({"title": "b1"}),
    )
    .await;
    assert_eq!((st, &v["rows"]), (StatusCode::OK, &json!(0)), "{v}");
    // An insert gets the parent from the path, whatever the body says.
    let (st, v) = send(
        &app,
        "POST",
        "/authors/1/books",
        &[],
        json!({"author_id": 2, "title": "new"}),
    )
    .await;
    assert_eq!(
        (st, &v["author_id"]),
        (StatusCode::CREATED, &json!(1)),
        "{v}"
    );
    let stored = books
        .adapter()
        .query("SELECT title FROM books WHERE id = 2", &[])
        .await
        .unwrap();
    assert_eq!(stored[0]["title"].as_str(), Some("b1"));

    // A parameter that names no column is refused instead of ignored.
    for method in ["GET", "POST", "DISCOVER"] {
        let (st, _) = send(&app, method, "/by/1/books", &[], Value::Null).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{method}");
    }
}

#[tokio::test]
async fn update_keeps_the_requested_identity() {
    let d = db().await;
    // The primary key is not declared in the structure.
    let m = Model::builder(d.clone(), "users")
        .column("name", "required|string")
        .column("email", "required|email")
        .build()
        .unwrap();
    seed(&users(d.clone()).build().unwrap()).await;
    let ctx = Context::new();
    let out = m
        .update(
            row([
                ("id", 1i64.into()),
                ("name", "Ann2".into()),
                ("email", "ann@x.io".into()),
            ]),
            &ctx,
        )
        .await
        .unwrap()
        .expect("row 1 is updated");
    assert_eq!(out["name"].as_str(), Some("Ann2"));

    // A scope on the primary key is a predicate: it never redirects the write to the
    // scoped row.
    let m = users(d).build().unwrap();
    let own = Context::new().with_scope([("id", json!(1))]);
    let other = row([
        ("id", 2i64.into()),
        ("name", "Hijack".into()),
        ("email", "h@x.io".into()),
    ]);
    assert_eq!(m.update(other, &own).await.unwrap_err().status_code(), 404);
    let none = m
        .patch(row([("id", 2i64.into()), ("name", "Hijack".into())]), &own)
        .await
        .unwrap();
    assert!(none.is_none());
    for (id, name) in [(1, "Ann2"), (2, "Bob")] {
        let r = m.by_id(id, &ctx).await.unwrap().unwrap();
        assert_eq!(r["name"].as_str(), Some(name));
    }
    let err = m
        .patch(
            row([
                ("id", dbmr::core::types::DbValue::Null),
                ("name", "x".into()),
            ]),
            &ctx,
        )
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 422);
}

#[tokio::test]
async fn hidden_keys_inside_json_columns_and_hidden_ids_stay_hidden() {
    let m = Model::builder(db().await, "users")
        .column("id", "integer")
        .column("name", "required|string")
        .column("email", "required|email")
        .column("note", "object")
        .hidden(["note.ssn", "id"])
        .build()
        .unwrap();
    let app = create_model_router(m.clone());
    let (st, v) = send(
        &app,
        "POST",
        "/",
        &[],
        json!({"name": "Ann", "email": "ann@x.io", "note": {"ssn": "123", "city": "X"}}),
    )
    .await;
    assert_eq!(
        (st, &v["note"]),
        (StatusCode::CREATED, &json!({"city": "X"})),
        "{v}"
    );
    assert!(v.get("id").is_none());
    let (_, v) = send(&app, "GET", "/", &[], Value::Null).await;
    assert_eq!(v["data"][0]["note"], json!({"city": "X"}));
    // HTTP writes strip dotted hidden keys (`note.ssn`).
    let full = m
        .with_hidden()
        .by_id(1, &Context::new())
        .await
        .unwrap()
        .unwrap();
    assert!(dbmr::core::types::row_to_json(&full)["note"]
        .get("ssn")
        .is_none());
    // Server-side model writes still store it; only `with_hidden()` shows it.
    let saved = m
        .insert(
            row([
                ("name", "Carl".into()),
                ("email", "carl@x.io".into()),
                ("note", json!({"ssn": "123", "city": "Y"}).into()),
            ]),
            &Context::new(),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(dbmr::core::types::row_to_json(&saved)["note"]
        .get("ssn")
        .is_none());
    let full_carl = m
        .with_hidden()
        .by_id(2, &Context::new())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        dbmr::core::types::row_to_json(&full_carl)["note"]["ssn"],
        "123"
    );
    // A one-row bulk summary does not carry the hidden key either.
    let (st, v) = send(
        &app,
        "POST",
        "/",
        &[],
        json!({"data": [{"name": "Bob", "email": "bob@x.io"}]}),
    )
    .await;
    assert_eq!((st, &v["rows"]), (StatusCode::CREATED, &json!(1)), "{v}");
    assert!(v.get("id").is_none(), "{v}");
}

#[tokio::test]
async fn after_bulk_runs_after_the_write_and_may_use_the_database() {
    let d = db().await;
    let adapter: Arc<dyn DatabaseAdapter> = d.clone();
    let m = users(d)
        .hooks(ModelHooks::new().after_bulk(move |_, summary, _| {
            let adapter = adapter.clone();
            async move {
                // One pooled connection: this would wait forever inside the write's
                // transaction. It also sees the rows that were just written.
                let rows = adapter.query("SELECT id FROM users", &[]).await?;
                assert!(rows.len() as u64 >= summary.rows);
                Err(AppError::BadRequest("refused".into()))
            }
        }))
        .build()
        .unwrap();
    let rows = vec![
        row([("name", "a".into()), ("email", "a@x.io".into())]),
        row([("name", "b".into()), ("email", "b@x.io".into())]),
    ];
    // The hook's error reaches the caller; the write itself is already stored.
    let err = m.insert_many(rows, &Context::new()).await.unwrap_err();
    assert_eq!(err.message(), "refused");
    assert_eq!(count(&m).await, 2);
    let updates = vec![
        row([
            ("id", 1i64.into()),
            ("name", "a2".into()),
            ("email", "a@x.io".into()),
        ]),
        row([
            ("id", 9i64.into()),
            ("name", "zz".into()),
            ("email", "z@x.io".into()),
        ]),
    ];
    let err = m.update_many(updates, &Context::new()).await.unwrap_err();
    assert_eq!(err.message(), "refused");
    let a = m.by_id(1, &Context::new()).await.unwrap().unwrap();
    assert_eq!(a["name"].as_str(), Some("a2"));
}

#[tokio::test]
async fn builder_rejects_undeclared_option_columns_and_empty_unique_keys() {
    let d = db().await;
    let msg = |b: dbmr::core::model::ModelBuilder| b.build().err().expect("must fail").to_string();
    assert!(msg(users(d.clone()).hidden(["pasword"])).contains("hidden column \"pasword\""));
    assert!(msg(users(d.clone()).search_columns(["nme"])).contains("search column \"nme\""));
    assert!(msg(users(d.clone()).unique(Vec::<String>::new())).contains("empty unique key"));
    // A column the model would add by itself does not count as declared.
    assert!(msg(users(d.clone())
        .safe_delete("is_deleted")
        .require_scope(["is_deleted"]))
    .contains("require_scope column \"is_deleted\""));
    // Columns the model manages can be hidden (schemas do this for soft-delete flags).
    assert!(users(d.clone())
        .safe_delete("is_deleted")
        .version_column("version")
        .hidden(["is_deleted", "version"])
        .build()
        .is_ok());
    // Case and whitespace follow the hidden-column matching rules.
    assert!(users(d).hidden([" NOTE "]).build().is_ok());
}

#[test]
fn schema_rejects_unknown_keys_and_empty_unique_groups_and_keeps_options_on_print() {
    let schema = |table: Value| {
        json!({"adapter": "sqlite3", "framework": "axum", "tables": {"t": table}}).to_string()
    };
    let cols =
        json!({"id": "auto_increment", "name": "string", "v": "integer", "tenant": "string"});
    for (key, value) in [
        ("requireScope", json!(["tenant"])),
        ("soft_delete", json!("name")),
    ] {
        let mut t = json!({"columns": cols});
        t[key] = value;
        let err = parse_schema(&schema(t)).unwrap_err().to_string();
        assert!(err.contains(&format!("Unknown key \"{key}\"")), "{err}");
    }
    let err = parse_schema(&schema(json!({"columns": cols, "unique": [[]]})))
        .unwrap_err()
        .to_string();
    assert!(err.contains("at least one column"), "{err}");
    for ts in [json!("created"), json!({"createdAt": "name"})] {
        let err = parse_schema(&schema(json!({"columns": cols, "timestamps": ts})))
            .unwrap_err()
            .to_string();
        assert!(err.contains("timestamps"), "{err}");
    }
    // Hiding a managed column is a valid schema and must load.
    let hidden_flag = schema(json!({
        "columns": {"id": "auto_increment", "name": "string", "gone": "boolean"},
        "softDelete": "gone", "hidden": ["gone"], "search_columns": []
    }));
    let s = parse_schema(&hidden_flag).unwrap();
    assert_eq!(parse_schema(&print_schema(&s)).unwrap(), s);
    let meta = dbmr::schema::schema_to_model_meta(&s);
    assert_eq!(meta[0].option.hidden, ["gone"]);
    // `"unique": []` means no unique keys, not one empty key.
    let s = parse_schema(&schema(json!({"columns": cols, "unique": []}))).unwrap();
    assert_eq!(s.tables["t"].unique, Some(Vec::new()));

    let s = parse_schema(&schema(json!({
        "columns": cols, "hidden": ["name"], "version": "v", "require_scope": ["tenant"]
    })))
    .unwrap();
    let again = parse_schema(&print_schema(&s)).unwrap();
    assert_eq!(again.tables["t"].hidden, Some(vec!["name".to_string()]));
    assert_eq!(again.tables["t"].version.as_deref(), Some("v"));
    assert_eq!(again, s);
}

#[tokio::test]
async fn schema_models_keep_the_primary_key_type() {
    let d: Arc<dyn DatabaseAdapter> = db().await;
    let schema = json!({"adapter": "sqlite3", "framework": "axum", "tables": {"books": {
        "columns": {"id": "auto_increment", "author_id": "required|integer", "title": "required|string"},
        "unique": []
    }}})
    .to_string();
    let models = dbmr::load_models_from_schema(&d, &schema, None).unwrap();
    assert_eq!(
        models["books"].structure().get("id").map(String::as_str),
        Some("auto_increment")
    );
    // An integer pk makes a non-numeric path id a 404 instead of a text comparison.
    let app = create_model_router(models["books"].clone());
    let (st, _) = send(&app, "GET", "/abc", &[], Value::Null).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

#[test]
fn ctx_user_id_handles_number_and_string() {
    assert_eq!(Context::with_user(json!({"id": 42})).user_id(), Some(42));
    assert_eq!(Context::with_user(json!({"id": "42"})).user_id(), Some(42));
    assert_eq!(Context::with_user(json!({"id": "abc"})).user_id(), None);
    assert_eq!(Context::with_user(json!({})).user_id(), None);
    assert_eq!(Context::new().user_id(), None);
}

#[tokio::test]
async fn before_include_guard_blocks_unauthorized_relation() {
    let d = db().await;
    let books = Model::builder(d.clone(), "books")
        .column("id", "integer")
        .column("author_id", "required|integer")
        .column("title", "required|string")
        .build()
        .unwrap();
    let authors = users(d)
        .hooks(ModelHooks::new().before_include(|rel, ctx| async move {
            if rel == "books"
                && ctx.user.get("can_read_books").and_then(Value::as_bool) != Some(true)
            {
                return Err(AppError::Unauthorized("Forbidden include".into()));
            }
            Ok(())
        }))
        .build()
        .unwrap()
        .has_many("books", &books, "author_id");
    seed(&authors).await;
    books
        .insert(
            row([("author_id", 1i64.into()), ("title", "Rust".into())]),
            &Context::new(),
        )
        .await
        .unwrap();

    let denied = authors
        .list(Query::new().include(["books"]), &Context::new())
        .await
        .unwrap_err();
    assert_eq!(denied.status_code(), 401);

    let allowed = authors
        .list(
            Query::new().include(["books"]),
            &Context::with_user(json!({"can_read_books": true})),
        )
        .await
        .unwrap();
    assert_eq!(allowed.data.len(), 2);
}

#[tokio::test]
async fn hooks_receive_active_db_handle() {
    let d = db().await;
    let seen = Arc::new(tokio::sync::Mutex::new(false));
    let seen_h = seen.clone();
    let m = users(d)
        .hooks(ModelHooks::new().before_create(move |row, ctx| {
            let seen_h = seen_h.clone();
            async move {
                let db = ctx.db.expect("ctx.db must be populated in before_create");
                let rows = db.query("SELECT COUNT(*) AS c FROM users", &[]).await?;
                assert_eq!(rows.len(), 1);
                *seen_h.lock().await = true;
                Ok(row)
            }
        }))
        .build()
        .unwrap();
    seed(&m).await;
    assert!(*seen.lock().await);
}

#[tokio::test]
async fn unique_check_ignores_soft_deleted_rows() {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::query(
        "CREATE TABLE orgs (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL, is_deleted INTEGER NOT NULL DEFAULT 0)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("CREATE UNIQUE INDEX orgs_name_active ON orgs(name) WHERE is_deleted = 0")
        .execute(&pool)
        .await
        .unwrap();
    let orgs = Model::builder(Arc::new(SqliteAdapter::new(pool)), "orgs")
        .column("id", "integer")
        .column("name", "required|string")
        .unique(["name"])
        .safe_delete("is_deleted")
        .build()
        .unwrap();
    let ctx = Context::new();
    let first = orgs
        .insert(row([("name", "Acme".into())]), &ctx)
        .await
        .unwrap()
        .unwrap();
    // Active row blocks duplicate.
    let err = orgs
        .insert(row([("name", "Acme".into())]), &ctx)
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 409);
    // Soft-delete frees the unique name.
    orgs.remove(first["id"].to_json(), &ctx).await.unwrap();
    let second = orgs
        .insert(row([("name", "Acme".into())]), &ctx)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(second["id"], first["id"]);
}

#[tokio::test]
async fn delete_ids_hooks_receive_resolved_pks_and_can_abort() {
    let d = db().await;
    let deleted_ids = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let deleted_ids_h = deleted_ids.clone();
    let m = users(d)
        .hooks(
            ModelHooks::new()
                .before_delete_ids(|ids, _| async move {
                    if ids
                        .iter()
                        .any(|id| *id == dbmr::core::types::DbValue::Int(1))
                    {
                        return Err(AppError::Conflict("Cannot delete protected user 1".into()));
                    }
                    Ok(ids)
                })
                .after_delete_ids(move |ids, _| {
                    let deleted_ids_h = deleted_ids_h.clone();
                    async move {
                        *deleted_ids_h.lock().await = ids;
                        Ok(Vec::new())
                    }
                }),
        )
        .build()
        .unwrap();
    seed(&m).await;

    // Filter delete matching id=1 is aborted by before_delete_ids.
    let err = m
        .remove(json!({"tenant_id": "a"}), &Context::new())
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 409);
    assert_eq!(count(&m).await, 2);

    // Filter delete matching id=2 succeeds and passes resolved PK to after_delete_ids.
    let summary = m
        .remove(json!({"tenant_id": "b"}), &Context::new())
        .await
        .unwrap();
    assert_eq!(summary.rows, 1);
    assert_eq!(
        *deleted_ids.lock().await,
        vec![dbmr::core::types::DbValue::Int(2)]
    );
    assert_eq!(count(&m).await, 1);
}

#[tokio::test]
async fn encrypted_column_cannot_be_filtered_sorted_or_deleted_via_http() {
    let cfg =
        EncryptionConfig::new("raw:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=", 1, None).unwrap();
    let m = users(db().await)
        .column("secret", "encrypted|string")
        .encryption(cfg)
        .build()
        .unwrap();
    let app = create_model_router(m);
    for (method, uri, body) in [
        ("GET", "/?secret=abc", Value::Null),
        ("GET", "/?sort=secret", Value::Null),
        ("DELETE", "/", json!({"secret": "abc"})),
    ] {
        let (st, _) = send(&app, method, uri, &[], body).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{method} {uri}");
    }
}

#[tokio::test]
async fn patch_out_of_scope_returns_none_before_unique_check() {
    let m = users(db().await).build().unwrap();
    seed(&m).await;
    // Caller scoped to tenant "a" tries to patch tenant "b"'s row (id=2) with Ann's email.
    let scoped_a = Context::new().with_scope([("tenant_id", json!("a"))]);
    let res = m
        .patch(
            row([("id", 2i64.into()), ("email", "ann@x.io".into())]),
            &scoped_a,
        )
        .await
        .unwrap();
    assert!(res.is_none(), "must not leak 409 for out-of-scope row");
}

#[tokio::test]
async fn delete_ids_hook_returning_empty_skips_delete() {
    let m = users(db().await)
        .hooks(ModelHooks::new().before_delete_ids(|_, _| async move { Ok(Vec::new()) }))
        .build()
        .unwrap();
    seed(&m).await;
    let s = m
        .remove(json!({"tenant_id": "a"}), &Context::new())
        .await
        .unwrap();
    assert_eq!(s.rows, 0);
    assert_eq!(count(&m).await, 2);
}

#[test]
fn schema_accepts_nullable_prefix_rule() {
    let schema = json!({
        "adapter": "sqlite3",
        "framework": "axum",
        "tables": {
            "t": {
                "columns": {
                    "id": "auto_increment",
                    "note": "nullable|string"
                }
            }
        }
    })
    .to_string();
    assert!(parse_schema(&schema).is_ok());
}
