//! Native bundled SQLite reactive SQL engine (`mo.sql(...)`).

use std::time::Instant;

use rusqlite::types::ValueRef;
use rusqlite::{Connection, params_from_iter};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::session::{RuntimeError, TableOutput};

/// In-memory SQLite engine backing reactive `mo.sql(...)` queries.
#[derive(Debug)]
pub struct SqlEngine {
    conn: Connection,
}

impl SqlEngine {
    /// Open a fresh in-memory SQLite database.
    pub fn open_in_memory() -> Result<Self, RuntimeError> {
        let conn = Connection::open_in_memory()
            .map_err(|e| RuntimeError::Sql(format!("failed to open sqlite: {e}")))?;
        Ok(Self { conn })
    }

    /// Register a JSON array of objects as a queryable SQL table.
    pub fn register_json_table(
        &self,
        table_name: &str,
        rows: &[serde_json::Map<String, Value>],
    ) -> Result<usize, RuntimeError> {
        if !is_safe_sql_ident(table_name) {
            return Err(RuntimeError::Sql(format!(
                "invalid SQL table identifier `{table_name}`"
            )));
        }
        let Some(first) = rows.first() else {
            return Ok(0);
        };
        let cols: Vec<String> = first
            .keys()
            .filter(|k| is_safe_sql_ident(k))
            .cloned()
            .collect();
        if cols.is_empty() {
            return Err(RuntimeError::Sql(
                "table has no valid column names".to_owned(),
            ));
        }

        let col_defs = cols
            .iter()
            .map(|c| format!("\"{c}\" TEXT"))
            .collect::<Vec<_>>()
            .join(", ");
        self.conn
            .execute_batch(&format!(
                "DROP TABLE IF EXISTS \"{table_name}\"; CREATE TABLE \"{table_name}\" ({col_defs});"
            ))
            .map_err(|e| RuntimeError::Sql(format!("create table `{table_name}`: {e}")))?;

        let placeholders = vec!["?"; cols.len()].join(", ");
        let col_list = cols
            .iter()
            .map(|c| format!("\"{c}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let insert_sql =
            format!("INSERT INTO \"{table_name}\" ({col_list}) VALUES ({placeholders})");

        let mut stmt = self
            .conn
            .prepare(&insert_sql)
            .map_err(|e| RuntimeError::Sql(format!("prepare insert: {e}")))?;
        for row in rows {
            let vals: Vec<rusqlite::types::Value> =
                cols.iter().map(|c| json_to_sql_value(row.get(c))).collect();
            stmt.execute(params_from_iter(vals))
                .map_err(|e| RuntimeError::Sql(format!("insert row: {e}")))?;
        }
        Ok(rows.len())
    }

    /// Execute a SQL query and return a structured [`TableOutput`].
    pub fn query(&self, sql: &str) -> Result<TableOutput, RuntimeError> {
        self.query_params(sql, &[])
    }

    /// Execute a parameterized SQL query (`?` positional placeholders) safely without string interpolation.
    pub fn query_params(&self, sql: &str, params: &[Value]) -> Result<TableOutput, RuntimeError> {
        let started = Instant::now();
        let trimmed = sql.trim();
        let is_read = trimmed.split_whitespace().next().is_some_and(|kw| {
            kw.eq_ignore_ascii_case("SELECT")
                || kw.eq_ignore_ascii_case("WITH")
                || kw.eq_ignore_ascii_case("PRAGMA")
                || kw.eq_ignore_ascii_case("EXPLAIN")
        });

        let sql_vals: Vec<rusqlite::types::Value> =
            params.iter().map(|v| json_to_sql_value(Some(v))).collect();

        if !is_read {
            if sql_vals.is_empty() {
                self.conn
                    .execute_batch(trimmed)
                    .map_err(|e| RuntimeError::Sql(format!("sql exec failed: {e}")))?;
            } else {
                self.conn
                    .execute(trimmed, params_from_iter(sql_vals))
                    .map_err(|e| RuntimeError::Sql(format!("sql exec failed: {e}")))?;
            }
            return Ok(TableOutput {
                columns: vec!["status".to_owned()],
                rows: vec![vec![Value::String("ok".to_owned())]],
                row_count: 1,
                elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            });
        }

        let mut stmt = self
            .conn
            .prepare(trimmed)
            .map_err(|e| RuntimeError::Sql(format!("sql prepare failed: {e}")))?;
        let columns: Vec<String> = stmt
            .column_names()
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        let col_count = columns.len();
        let mut rows = Vec::new();
        let mut raw_rows = stmt
            .query(params_from_iter(sql_vals))
            .map_err(|e| RuntimeError::Sql(format!("sql query failed: {e}")))?;

        while let Some(row) = raw_rows
            .next()
            .map_err(|e| RuntimeError::Sql(format!("sql row step failed: {e}")))?
        {
            let mut out_row = Vec::with_capacity(col_count);
            for idx in 0..col_count {
                let val = match row.get_ref(idx) {
                    Ok(ValueRef::Integer(i)) => Value::from(i),
                    Ok(ValueRef::Real(f)) => {
                        serde_json::Number::from_f64(f).map_or(Value::Null, Value::Number)
                    }
                    Ok(ValueRef::Text(bytes)) => {
                        Value::String(String::from_utf8_lossy(bytes).into_owned())
                    }
                    Ok(ValueRef::Blob(bytes)) => {
                        Value::String(format!("<blob {} bytes>", bytes.len()))
                    }
                    Ok(ValueRef::Null) | Err(_) => Value::Null,
                };
                out_row.push(val);
            }
            rows.push(out_row);
        }

        let row_count = rows.len();
        Ok(TableOutput {
            columns,
            rows,
            row_count,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
        })
    }
}

/// Summary descriptor for an executed SQL query.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SqlQuerySummary {
    /// Original SQL string.
    pub sql: String,
    /// Number of returned rows.
    pub row_count: usize,
}

fn is_safe_sql_ident(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {
            chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        }
        _ => false,
    }
}

fn json_to_sql_value(val: Option<&Value>) -> rusqlite::types::Value {
    match val {
        None | Some(Value::Null) => rusqlite::types::Value::Null,
        Some(Value::Bool(b)) => rusqlite::types::Value::Integer(i64::from(*b)),
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                rusqlite::types::Value::Integer(i)
            } else if let Some(f) = n.as_f64() {
                rusqlite::types::Value::Real(f)
            } else {
                rusqlite::types::Value::Text(n.to_string())
            }
        }
        Some(Value::String(s)) => rusqlite::types::Value::Text(s.clone()),
        Some(other) => rusqlite::types::Value::Text(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn executes_reactive_sql_queries_in_memory() {
        let engine = SqlEngine::open_in_memory().expect("sqlite init");
        let rows: Vec<serde_json::Map<String, Value>> = serde_json::from_str(
            r#"[
                {"topic": "Optics", "hours": 14.5},
                {"topic": "EEG", "hours": 32.0}
            ]"#,
        )
        .expect("json");
        assert_eq!(engine.register_json_table("topics", &rows).expect("reg"), 2);
        let out = engine
            .query("SELECT topic, CAST(hours AS REAL) AS hrs FROM topics ORDER BY hrs DESC")
            .expect("query");
        assert_eq!(out.row_count, 2);
        assert_eq!(out.rows[0][0], Value::String("EEG".to_owned()));
    }
}
