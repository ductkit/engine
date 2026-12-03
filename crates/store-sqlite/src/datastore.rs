//! `Datastore` over the `kv` and `meta` tables.

use async_trait::async_trait;
use ductkit_core::error::{PortError, PortErrorKind};
use ductkit_core::ids::FencingToken;
use ductkit_core::ports::datastore::{Datastore, StoreKey, StoreOp};
use rusqlite::{OptionalExtension, TransactionBehavior, params, params_from_iter};

use crate::SqliteStore;
use crate::codec::{u64_from_db, u64_to_db};
use crate::error::port_error;

const FENCE: &str = "fence_datastore";

/// The smallest byte string greater than every string starting with `prefix`;
/// `None` when there is none (empty or all `0xFF`).
fn prefix_upper_bound(prefix: &[u8]) -> Option<Vec<u8>> {
    let end = prefix.iter().rposition(|&b| b != 0xFF)?;
    let mut upper = prefix[..=end].to_vec();
    upper[end] += 1;
    Some(upper)
}

#[async_trait]
impl Datastore for SqliteStore {
    async fn get(&self, keys: &[StoreKey]) -> Result<Vec<Option<Vec<u8>>>, PortError> {
        let keys: Vec<Vec<u8>> = keys.iter().map(|k| k.0.as_bytes().to_vec()).collect();
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare_cached("SELECT value FROM kv WHERE key = ?1")
                .map_err(port_error)?;
            keys.iter()
                .map(|k| {
                    stmt.query_row(params![k], |r| r.get::<_, Vec<u8>>(0))
                        .optional()
                        .map_err(port_error)
                })
                .collect()
        })
        .await
    }

    async fn scan(
        &self,
        prefix: &StoreKey,
        after: Option<&StoreKey>,
        limit: u32,
    ) -> Result<Vec<(StoreKey, Vec<u8>)>, PortError> {
        let prefix = prefix.0.as_bytes().to_vec();
        let after = after.map(|a| a.0.as_bytes().to_vec());
        self.with_conn(move |conn| {
            let upper = prefix_upper_bound(&prefix);
            let (lower, strict) = match after {
                Some(a) if a >= prefix => (a, true),
                _ => (prefix, false),
            };
            let mut sql = format!(
                "SELECT key, value FROM kv WHERE key {} ?1",
                if strict { ">" } else { ">=" }
            );
            let mut args: Vec<rusqlite::types::Value> = vec![lower.into()];
            if let Some(u) = upper {
                sql.push_str(" AND key < ?2");
                args.push(u.into());
            }
            sql.push_str(&format!(" ORDER BY key LIMIT ?{}", args.len() + 1));
            args.push(i64::from(limit).into());
            let mut stmt = conn.prepare(&sql).map_err(port_error)?;
            let rows = stmt
                .query_map(params_from_iter(args), |r| {
                    Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, Vec<u8>>(1)?))
                })
                .map_err(port_error)?;
            let mut out = Vec::new();
            for row in rows {
                let (k, v) = row.map_err(port_error)?;
                let k = String::from_utf8(k).map_err(|_| {
                    PortError::new(PortErrorKind::Other, "stored key is not valid UTF-8")
                })?;
                out.push((StoreKey(k), v));
            }
            Ok(out)
        })
        .await
    }

    async fn write(&self, token: FencingToken, ops: &[StoreOp]) -> Result<(), PortError> {
        let token = u64_to_db(token.0, "fencing token")?;
        let ops = ops.to_vec();
        let fail_after = self.fail_writes_after_value();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(port_error)?;
            let bar: Option<i64> = tx
                .query_row("SELECT value FROM meta WHERE name = ?1", [FENCE], |r| {
                    r.get(0)
                })
                .optional()
                .map_err(port_error)?;
            if let Some(bar) = bar {
                let bar = u64_from_db(bar, "fence")?;
                if (token as u64) < bar {
                    return Err(PortError::new(
                        PortErrorKind::Fenced,
                        format!("token {token} is below the highest accepted {bar}"),
                    ));
                }
            }
            tx.execute(
                "INSERT INTO meta (name, value) VALUES (?1, ?2) \
                 ON CONFLICT(name) DO UPDATE SET value = excluded.value",
                params![FENCE, token],
            )
            .map_err(port_error)?;
            for (applied, op) in ops.iter().enumerate() {
                if fail_after == Some(applied) {
                    return Err(PortError::new(
                        PortErrorKind::Other,
                        "injected write failure",
                    ));
                }
                match op {
                    StoreOp::Put { key, value } => tx.execute(
                        "INSERT INTO kv (key, value) VALUES (?1, ?2) \
                         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                        params![key.0.as_bytes(), value],
                    ),
                    StoreOp::Delete { key } => {
                        tx.execute("DELETE FROM kv WHERE key = ?1", params![key.0.as_bytes()])
                    }
                }
                .map_err(port_error)?;
            }
            if fail_after.is_some_and(|n| n >= ops.len()) {
                // The hook also fires when it allows at least every op: the batch
                // still fails at commit time.
                return Err(PortError::new(
                    PortErrorKind::Other,
                    "injected write failure",
                ));
            }
            tx.commit().map_err(port_error)
        })
        .await
    }
}
