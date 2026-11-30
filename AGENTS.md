# AGENTS.md: building and maintaining dbmr (internal codebase contract)

> **Audience:** This document is the strict contract for AI agents **building, modifying, or fixing the `dbmr` library itself**.
> If you are an AI agent developing an application that **uses** `dbmr`, read [`skills/dbmr/SKILL.md`](skills/dbmr/SKILL.md) instead.
> The human-facing overview and quickstart is in [`README.md`](README.md).

---

## Codebase Architecture & Invariants

Following crate consolidation, all library modules live in `crates/dbmr/src/`:
- `core/`: Model definitions, validation rules engine, query/filter AST, encryption, row-level scopes, lifecycle hooks, and transactions.
- `schema/`: Declarative schema DSL parser, compiler, and validator.
- `adapters/`: Database adapters (SQLite, PostgreSQL, MySQL/MariaDB, MSSQL, Oracle, MongoDB, Redis, DynamoDB).
- `http/`: Axum router generation, REST CRUD handlers, OpenAPI 3.1 specification generator, and formatters.
- `kafka/`: Optional change data capture (CDC) event publisher (feature-gated behind `kafka`).

---

## Security & Correctness Invariants (MUST ALWAYS ENFORCE)

1. **Undeclared Scope Columns Rejected at Build Time**:
   - `ModelBuilder::build()` validates that every column named in `options.require_scope` is explicitly declared in `self.structure`.
   - This check runs before managed columns (version, soft-delete, timestamps) are added, so a column the model adds by itself does not count. `hidden` and `search_columns` must name declared columns (or the PK), and an empty unique key is rejected.
   - If an undeclared column is supplied, `build()` fails with `AppError::Validation`.
   - The schema compiler and loader (`model_from_meta`) must carry `require_scope` from schema definitions.

2. **Item Route Path IDs Are Strict Literals**:
   - In `http/router.rs`, `req.id` from `/:resource/{id}` MUST be parsed once as a literal `DbValue` matching the declared PK type (integer or string).
   - Path IDs MUST NEVER be routed through `parse_filter_value` or general query filter parsing (which could misinterpret prefix characters like `>=` or `%` as operators).
   - In item `GET`, client query params must not override the PK filter; `q.limit` is set to `1` and `q.count` to `false` for efficiency.
   - In item `DELETE`, mutations MUST affect at most one row and use `FilterExpr::eq(pk, literal)`.

3. **Atomic Scoped Writes & Re-reads**:
   - In `core/model.rs`, every update, patch and guarded upsert (`guarded_write`, `patch`, `patch_locked`) MUST include `self.scope(ctx)?` directly in the SQL `UPDATE ... WHERE ...` statement.
   - Any re-fetch (`resolve_record`) MUST also append `self.scope(ctx)?` to the primary key filter.

4. **Hidden Columns Are Case-Insensitive & Trimmed**:
   - Column checks (`touches_hidden`) and stripping (`strip_hidden`) in `http/router.rs` MUST compare column identifiers in a trimmed, case-insensitive manner (`.trim().to_lowercase()`), preventing database collation or SQL compiler alias bypasses.

5. **Diagnostic Redaction for Sensitive Keys**:
   - `EncryptionConfig` in `core/encryption.rs` MUST NOT derive standard `Debug`.
   - It implements manual `std::fmt::Debug` redacting `active_key` to `"[REDACTED]"`.

6. **Individual and Bulk Route Parity**:
   - `create_model_router` MUST support both individual (`POST /resources` with `{...}`) and bulk (`POST /resources` with `{"data":[...]}`) writes.
   - The OpenAPI generator (`http/openapi.rs`) MUST document both the single-record and bulk-array request/response shapes via `oneOf`.

7. **DISCOVER Route Convention & Scaffolding Safety**:
   - Column filter discovery and autocomplete search use the custom HTTP method `DISCOVER` exclusively on the collection endpoint (`DISCOVER /:resource`).
   - It MUST NEVER be mounted or accepted on item routes (`/:resource/{id}`) or column-specific paths (`/:resource/{column}`); `DISCOVER` requests on item paths must return `405 Method Not Allowed`. This prevents scaffolding clashes when child tables or nested resources share names with columns.
   - Cardinality discovery probes up to 51 values: $\le 50$ distinct values return `mode: "fixed"` with the full enum list; $> 50$ returns `mode: "searchable"` requiring $\ge 3$ query characters.
   - For models with $\le 100$ columns, discovery is pre-warmed on application start and served from an in-memory cache, eliminating repetitive database queries for fixed column lookups.
   - Targeting hidden or encrypted columns returns `422 Unprocessable Entity`.
   - `OPTIONS` requests on collection and item routes return `200 OK` with RFC 9110 `Allow` headers dynamically reflecting enabled `RouterOptions`.
   - `POST /:resource` with `X-HTTP-Method-Override: DISCOVER` is served as `DISCOVER` (proxies that reject custom methods). No other method can be overridden, and the header on an item route MUST return `405` before any insert can happen.

8. **Update and Patch Target the Primary Key Only**:
   - `Model::update` / `update_many` / `patch` MUST go through `update_where` with a primary-key filter (plus `self.scope(ctx)?`). They never insert and never follow another unique key; alternate conflict keys belong to `upsert` only.
   - `patch` writes only the supplied columns; it MUST NOT read, merge and re-write the whole row.

9. **Mass-Delete Guard Rejects Criteria That Match Everything**:
   - `remove` MUST reject (`400`) any criteria for which `FilterExpr::is_unbounded()` is true (no conditions, an empty OR-group next to others, `NOT IN ()`, a `LIKE` pattern of only `%`) unless `allow_destructive` is set, and MUST evaluate this before the scope is ANDed in. It is a guard against accidents, not a proof: `{"id": ">0"}` or `IS NOT NULL` still pass.
   - The guard only decides whether the call is allowed. The predicate that runs is always the caller's (`normalized()`), never a wider one.
   - Reads call `FilterExpr::normalized()` before search expansion and again after `before_find`, before the scope, so every adapter treats `[[a], []]` as `a`.
   - `filter::condition` turns every `LIKE` / `NOT LIKE` operand into text, so no adapter can build an empty (match-all) pattern from a number or null.

10. **Write Input Is Plaintext**:
   - `encryption::serialize_value` MUST encrypt a value that looks like an `enc:vN:` envelope like any other string. An envelope is never stored as received.

11. **Nested Path Parameters Are Scope**:
   - `scope_path` in `http/router.rs` adds the parameters of an enclosing route (`/authors/{author_id}/books`) to `ctx.scope` for every method. The model therefore applies them after `before_find`, as literals, to reads, DISCOVER, update/patch/delete targets and inserted values. They MUST NOT be merged into the query payload that `parse_filter_value` reads.
   - A parameter that names no declared column, or a hidden or encrypted one, MUST return `422`; a parameter named like the primary key is ignored; an application `Scope` for the same column wins.

12. **Scope Never Rewrites the Row Identity**:
   - `apply_scope` MUST skip the primary key: a scope on it is a predicate ANDed to the key filter, not a value written into the row before the key filter is built.
   - `strip_unknown` MUST keep the primary key even when it is not declared in `structure`.

13. **Bulk Events and `after_bulk`**:
   - A bulk event carries only the rows that were written (`guarded_batch` reports them). `after_bulk` runs after the write is stored and outside its transaction; its error is returned but does not undo the write.

14. **Hidden Means Hidden Everywhere**:
   - `conceal` removes dotted hidden names (`profile.ssn`) from inside the JSON column, and `summary_json` leaves the id out when the primary key is hidden.

---

## Minimal Reference Implementations

- **Full Feature Tour**: [`crates/dbmr/examples/tour.rs`](file:///C:/Workspace/eForge/db-model-router-rs/crates/dbmr/examples/tour.rs) (`cargo run -p dbmr --example tour`)
- **Quickstart**: [`crates/dbmr/examples/quickstart.rs`](file:///C:/Workspace/eForge/db-model-router-rs/crates/dbmr/examples/quickstart.rs)
- **Blog Application Modular Project**: [`crates/dbmr/examples/blog_app/`](file:///C:/Workspace/eForge/db-model-router-rs/crates/dbmr/examples/blog_app/) (`cargo run -p dbmr --example blog_app`)

---

## Verifying the Codebase

Always run the full verification battery across the workspace before submitting changes:

```powershell
# 1. Code formatting
cargo fmt --all -- --check

# 2. Strict lints
cargo clippy --workspace --all-targets -- -D warnings

# 3. Security lints (SQL & log injection)
python scripts/ci_lints.py

# 4. Test suite
cargo test --workspace

# 5. Packaging dry run
cargo publish -p dbmr --dry-run
```

Key integration tests for reference patterns:
- [`crates/dbmr/tests/route_tests.rs`](file:///C:/Workspace/eForge/db-model-router-rs/crates/dbmr/tests/route_tests.rs): HTTP route request/response patterns.
- [`crates/dbmr/tests/router_features_tests.rs`](file:///C:/Workspace/eForge/db-model-router-rs/crates/dbmr/tests/router_features_tests.rs): Router options, OpenAPI, ETag/If-Match, hidden columns.
- [`crates/dbmr/tests/scope_tests.rs`](file:///C:/Workspace/eForge/db-model-router-rs/crates/dbmr/tests/scope_tests.rs): Row-level multi-tenant scope isolation.
- [`crates/dbmr/tests/model_contract.rs`](file:///C:/Workspace/eForge/db-model-router-rs/crates/dbmr/tests/model_contract.rs): Core model contracts and lifecycle hooks.
