//! SQLite connection regressions, exercised through the public driver API.

use diesel::connection::SimpleConnection;
use diesel::prelude::*;
use diesel::result::Error;
use diesel::sql_types::Integer;

fn execute(db: &mut SqliteConnection, batch: bool, sql: &str) -> QueryResult<()> {
    if batch {
        db.batch_execute(sql)
    } else {
        diesel::sql_query(sql).execute(db).map(|_| ())
    }
}

#[test]
fn caught_rollback_cannot_commit_a_later_write() -> QueryResult<()> {
    for batch in [true, false] {
        let mut db = SqliteConnection::establish(":memory:").unwrap();
        db.batch_execute("CREATE TABLE t(id INTEGER PRIMARY KEY); INSERT INTO t VALUES(1)")?;
        let result = db.transaction::<_, Error, _>(|db| {
            execute(db, batch, "INSERT INTO t VALUES(2)")?;
            let inner = db.transaction::<_, Error, _>(|db| {
                execute(db, batch, "INSERT OR ROLLBACK INTO t VALUES(1)")
            });
            for mode in [!batch, batch] {
                let later = execute(db, mode, "INSERT INTO t VALUES(3)");
                assert!(matches!(later, Err(Error::TransactionRolledBackByDatabase)));
            }
            assert!(matches!(inner, Err(Error::DatabaseError(..))));
            Ok(())
        });
        assert!(matches!(
            result,
            Err(Error::TransactionRolledBackByDatabase)
        ));
        db.transaction(|db| execute(db, batch, "INSERT INTO t VALUES(5)"))?;
        let ids =
            diesel::dsl::sql::<Integer>("SELECT id FROM t ORDER BY id").load::<i32>(&mut db)?;
        assert_eq!(ids, [1, 5]);
    }
    Ok(())
}

#[test]
fn loading_a_rollback_preserves_the_original_error() -> QueryResult<()> {
    use diesel::result::DatabaseErrorKind;

    let mut db = SqliteConnection::establish(":memory:").unwrap();
    db.batch_execute("CREATE TABLE t(id INTEGER PRIMARY KEY); INSERT INTO t VALUES(1)")?;
    let result = db.transaction::<_, Error, _>(|db| {
        diesel::dsl::sql::<Integer>("INSERT OR ROLLBACK INTO t VALUES(1) RETURNING id")
            .get_result::<i32>(db)
    });
    assert!(matches!(
        result,
        Err(Error::DatabaseError(DatabaseErrorKind::UniqueViolation, _))
    ));
    db.transaction(|db| db.batch_execute("INSERT INTO t VALUES(2)"))
}

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
#[test]
fn forgotten_iterator_does_not_poison_the_next_read() -> QueryResult<()> {
    use diesel::connection::DefaultLoadingMode;
    use diesel::serialize::{self, Output, ToSql};
    use diesel::sql_types::Text;
    use diesel::sqlite::Sqlite;
    use libsqlite3_sys as ffi;

    #[derive(Debug, diesel::expression::AsExpression)]
    #[diesel(sql_type = Text)]
    struct Rejected;

    impl ToSql<Text, Sqlite> for Rejected {
        fn to_sql<'b>(&'b self, _: &mut Output<'b, '_, Sqlite>) -> serialize::Result {
            Err("deliberate bind failure".into())
        }
    }

    let mut db = SqliteConnection::establish(":memory:").unwrap();
    let old = String::from("first");
    let mut rows = diesel::select(old.as_str().into_sql::<Text>())
        .load_iter::<String, DefaultLoadingMode>(&mut db)?;
    assert_eq!(rows.next().transpose()?.as_deref(), Some("first"));
    // Simulate a caller that never runs the iterator's destructor. Keep the
    // original storage alive so even a stale read would be safe to report.
    std::mem::forget(rows);

    // Stop before a fresh value could overwrite the previous binding.
    let failed = diesel::select(Rejected.into_sql::<Text>()).get_result::<String>(&mut db);
    assert!(matches!(failed, Err(Error::SerializationError(_))));
    // SAFETY: Only inspect the one live statement during this exclusive borrow.
    // Copy SQLite's expanded SQL before freeing it with the matching allocator.
    let sql = unsafe {
        db.with_raw_connection(|raw| {
            let stmt = ffi::sqlite3_next_stmt(raw, std::ptr::null_mut());
            assert!(!stmt.is_null());
            assert!(ffi::sqlite3_next_stmt(raw, stmt).is_null());
            let expanded = ffi::sqlite3_expanded_sql(stmt);
            assert!(!expanded.is_null());
            let sql = std::ffi::CStr::from_ptr(expanded).to_owned();
            ffi::sqlite3_free(expanded.cast());
            sql
        })
    };
    assert_eq!(sql.as_bytes(), b"SELECT NULL");

    let new = diesel::select("second".into_sql::<Text>()).get_result::<String>(&mut db)?;
    assert_eq!(new, "second");
    Ok(())
}

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
#[test]
fn repeated_first_reuses_the_prepared_limit() -> QueryResult<()> {
    use libsqlite3_sys as ffi;

    let mut db = SqliteConnection::establish(":memory:").unwrap();
    for _ in 0..128 {
        assert_eq!(
            diesel::select(7.into_sql::<Integer>()).first::<i32>(&mut db)?,
            7
        );
    }

    // SAFETY: The exclusive borrow keeps the connection and its cached statements
    // alive. We only read counters. No pointers leave this callback.
    unsafe {
        db.with_raw_connection(|raw| {
            let mut stmt = ffi::sqlite3_next_stmt(raw, std::ptr::null_mut());
            let mut found = false;
            while !stmt.is_null() {
                if ffi::sqlite3_stmt_status(stmt, ffi::SQLITE_STMTSTATUS_RUN, 0) == 128 {
                    found = true;
                    let count = ffi::sqlite3_stmt_status(stmt, ffi::SQLITE_STMTSTATUS_REPREPARE, 0);
                    // SQLite 3.48.0 through 3.54.0 always replan a bound LIMIT.
                    if !(3_048_000..3_054_001).contains(&ffi::sqlite3_libversion_number()) {
                        assert!(count <= 1, "SQLite replanned the same query {count} times");
                    }
                }
                stmt = ffi::sqlite3_next_stmt(raw, stmt);
            }
            assert!(found, "expected one cached statement with 128 executions");
        });
    }
    Ok(())
}
