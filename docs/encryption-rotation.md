# Field Encryption Breaking Change & Key Rotation Guide

> **Breaking change:** AES-256-GCM envelopes now bind the envelope version and `table.column` (or `table.parent.path` for dotted JSON paths) as authenticated associated data (AAD): `enc:v{version}:{table}.{column}`.
>
> Ciphertexts created by earlier versions of `dbmr` (without AAD) **will fail decryption** with `GCM authentication tag mismatch (tampering detected)`. Because this release does not include a legacy fallback, any pre-existing encrypted data must be re-encrypted with this guide.

---

## Why This Changed

Previously, AES-256-GCM encrypted only the plaintext without associated data. A principal with direct database write access could copy a valid `enc:vN:...` ciphertext from one encrypted column, row, or table into another encrypted column using the same key version, and decryption would succeed.

Binding `enc:v{version}:{table}.{column}` as AAD ensures:
- Ciphertext cannot be transplanted across tables or columns (or nested JSON paths).
- The `vN` envelope version prefix is cryptographically authenticated.

---

## Rotating Encryption Keys

`dbmr` supports zero-downtime key rotation via a versioned keyring (`EncryptionConfig`):

1. **Generate a new 32-byte key** (base64-encoded):
   ```sh
   openssl rand -base64 32
   ```
   Prefix it with `raw:` when passing it to `EncryptionConfig::new`.

2. **Deploy with both the new active key and the previous key in the keyring:**
   ```rust
   use dbmr::core::encryption::EncryptionConfig;
   use std::collections::HashMap;

   let mut old_keys = HashMap::new();
   old_keys.insert(1, "raw:<OLD_BASE64_KEY>".to_string());

   let cfg = EncryptionConfig::new(
       "raw:<NEW_BASE64_KEY>",
       2, // new active_version
       Some(old_keys),
   )?;
   ```
   - All **new writes** are encrypted with version `2` (`enc:v2:...`).
   - All **reads** decrypt both `enc:v1:...` and `enc:v2:...` using the matching key version in `keyring`.

3. **Backfill existing rows** in batches:
   - Read each row through `Model::list` / `Model::by_id` (decrypts using the version in the stored envelope).
   - Write the encrypted columns back through `Model::patch` or `Model::update` (re-encrypts using `active_version`, e.g., `v2`).
   - Repeat until no stored rows contain `enc:v1:` in any encrypted column (or nested JSON field).

4. **Verify and retire the old key:**
   - Query the database directly to confirm zero rows match `LIKE 'enc:v1:%'` across encrypted columns.
   - Remove version `1` from `old_keys` and redeploy.
   - Securely destroy the old key material in your secrets manager.

---

## Migrating From Pre-AAD Ciphertexts

If you do have development or staging rows encrypted with an earlier `dbmr` release (without AAD):

1. Export affected rows using the **previous** `dbmr` version (plaintext values in memory or a temporary encrypted dump).
2. Upgrade to this release and re-insert/update the rows so every encrypted field is written with AAD binding.
3. Delete the temporary export immediately after verification.
