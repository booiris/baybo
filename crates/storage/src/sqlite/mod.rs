mod agent_profile;
mod blob;
mod channel_bot;
mod channel_pairing;
mod channel_session;
mod cost;
mod cron;
mod deck;
mod device;
mod event_log;
mod human_ask;
mod payload;
mod project;
mod row;
mod search;
mod secret;
mod session;
mod session_folder;
mod skill_risk;
mod task;
mod time;
mod trace;
mod turn;

pub use agent_profile::SqliteAgentProfileStore;
pub use blob::SqliteBlobStore;
pub use channel_bot::SqliteChannelBotStore;
pub use channel_pairing::SqliteChannelPairingStore;
pub use channel_session::SqliteChannelSessionStore;
pub use cost::SqliteCostStore;
pub use cron::SqliteCronStore;
pub use deck::SqliteDeckCardStore;
pub use device::SqliteDeviceStore;
pub use human_ask::SqliteHumanAskStore;
pub use project::SqliteProjectStore;
pub use search::SqliteMessageSearchStore;
pub use secret::SqliteSecretStore;
pub use session::SqliteSessionStore;
pub use session_folder::SqliteSessionFolderStore;
pub use skill_risk::SqliteSkillRiskStore;
pub use task::SqliteTaskStore;
pub use trace::SqliteTraceStore;
pub use turn::SqliteTurnStore;

use baybo_store::{StorageError, StoreIdentity};
use parking_lot::Mutex;
use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Connections kept open by the pool. Readers never block each other under
/// WAL; writers serialise on the write lock regardless of how many handles
/// exist, so a bigger pool buys read parallelism and nothing else.
const POOL_SIZE: usize = 8;

/// Page size for new and compacted databases.
///
/// Compressed payloads in `content_payloads` cluster around 1–4 KiB. On
/// SQLite's 4 KiB default page, any 2–4 KiB row sits one-per-leaf-page without
/// spilling to overflow, leaving ~24% of leaf space permanently unused. 16 KiB
/// pages pack multiple compressed payloads per leaf while keeping single-row
/// WAL frames small.
const DB_PAGE_SIZE: i64 = 16 * 1024;

/// Size the WAL is truncated back to whenever a reset finds it larger.
///
/// Sqlite never shrinks a WAL on its own: a checkpoint *resets* it and the next
/// writer overwrites from frame 1, leaving the file at its all-time high-water
/// mark forever. Sqlite's default of no limit therefore prices the file at the
/// largest burst it has ever seen, however brief and however long ago.
///
/// This bounds only what a reset truncates *back to*, never how far a
/// transaction may grow the file — an oversized write still succeeds and
/// collapses at the next reset. Sitting an order of magnitude above the ~4 MiB
/// that the default 1000-page `wal_autocheckpoint` resets at is deliberate: the
/// limit is here to collapse a pathological high-water mark, not to police
/// ordinary traffic, which never comes near it and so never pays
/// truncate-and-regrow churn.
const WAL_SIZE_LIMIT: i64 = 64 * 1024 * 1024;

/// A writer outside this pool waits for the current one rather than failing.
/// Writers sharing the pool queue on `PoolInner::writer`, while a CLI process
/// or a separately opened pool can still contend inside SQLite. Its default of
/// 0 would turn that overlap into a spurious `SQLITE_BUSY`; CLI operations
/// retry contention that outlives this timeout via [`crate::retry`].
const BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Owner-only. Sqlite would otherwise create the file at whatever the umask
/// allows — world-readable on a default `022` — and this one holds every
/// transcript, the encrypted vault, blob read tokens and pairing codes.
/// Threat-model notes elsewhere (`baybo-gateway`'s channel auth) argue from
/// "a different UID can't read this file"; this is what makes that true.
const DB_FILE_MODE: u32 = 0o600;

/// Sidecars sqlite creates next to the database, inheriting its mode.
const DB_SIDECAR_SUFFIXES: [&str; 2] = ["-wal", "-shm"];

/// Create `path` at [`DB_FILE_MODE`] so it is never briefly world-readable
/// between sqlite's `creat()` and [`restrict_db_permissions`].
fn precreate_private(path: &std::path::Path) -> anyhow::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(DB_FILE_MODE)
        .open(path)
    {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(anyhow::anyhow!(
            "failed to create {} with mode {DB_FILE_MODE:o}: {e}",
            path.display()
        )),
    }
}

/// Force the database and its WAL/SHM sidecars to [`DB_FILE_MODE`].
///
/// Best-effort: a filesystem without Unix modes must not stop the process from
/// starting, so failures are logged rather than propagated.
fn restrict_db_permissions(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut targets = vec![path.to_path_buf()];
    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        targets.extend(
            DB_SIDECAR_SUFFIXES
                .iter()
                .map(|suffix| path.with_file_name(format!("{name}{suffix}"))),
        );
    }
    for target in targets {
        match std::fs::set_permissions(&target, std::fs::Permissions::from_mode(DB_FILE_MODE)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!(
                target: "baybo::storage",
                path = %target.display(),
                error = %e,
                "failed to restrict database file permissions"
            ),
        }
    }
}

/// One additive column migration.
///
/// Split into parts rather than held as a DDL string because sqlite has no
/// `ADD COLUMN IF NOT EXISTS`, and the obvious alternative — run the `ALTER`,
/// swallow errors whose text contains `"duplicate column name"` — makes a
/// message string load-bearing. That check silently stops matching if sqlite
/// rewords it, and cannot tell an already-applied migration from a broken one.
struct AddColumn {
    table: &'static str,
    column: &'static str,
    /// Type and constraints, i.e. everything after the column name.
    definition: &'static str,
}

impl AddColumn {
    /// Every field is a compile-time literal from [`ADD_COLUMNS`], so
    /// interpolating them into the DDL carries no injection surface — sqlite
    /// takes no bind parameters in `ALTER TABLE`.
    fn apply(&self, conn: &rusqlite::Connection) -> anyhow::Result<()> {
        let Self {
            table,
            column,
            definition,
        } = *self;
        if has_column(conn, table, column)? {
            return Ok(());
        }
        conn.execute(
            &format!("ALTER TABLE {table} ADD COLUMN {column} {definition}"),
            [],
        )
        .map_err(|e| anyhow::anyhow!("migration `{table}.{column}` failed: {e}"))?;
        Ok(())
    }
}

/// `table_xinfo` rather than `table_info`: the latter omits VIRTUAL generated
/// columns entirely, so `steps.turn_id` — a generated column — would read as
/// absent and every guard keyed on it would silently take the wrong branch.
fn has_column(conn: &rusqlite::Connection, table: &str, column: &str) -> anyhow::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_xinfo(?1) WHERE name = ?2)",
        rusqlite::params![table, column],
        |row| row.get(0),
    )
    .map_err(|e| anyhow::anyhow!("failed to inspect {table}.{column}: {e}"))
}

/// Columns introduced after the current schema baseline ships.
///
/// Keep the migration runner even when the list is empty. A future additive
/// change belongs both in the table's `CREATE` statement (fresh databases) and
/// here (databases created from this baseline).
const ADD_COLUMNS: &[AddColumn] = &[
    AddColumn {
        table: "sessions",
        column: "token_anchor_model",
        definition: "TEXT",
    },
    AddColumn {
        table: "sessions",
        column: "token_anchor_tokens",
        definition: "INTEGER",
    },
    AddColumn {
        table: "sessions",
        column: "token_anchor_message_count",
        definition: "INTEGER",
    },
    AddColumn {
        table: "sessions",
        column: "token_anchor_request_overhead",
        definition: "INTEGER",
    },
    AddColumn {
        table: "sessions",
        column: "token_anchor_through_ordinal",
        definition: "INTEGER",
    },
];

/// Pool of sqlite connections.
///
/// Cheap to clone (the state is one `Arc`) and shared by every store. Callers
/// reach the database only through [`SqlitePool::interact`] for reads or
/// [`SqlitePool::interact_write`] for mutations. Both check a connection out
/// *exclusively* for the whole closure; writes also queue before checkout.
///
/// That exclusivity is a memory-safety contract, not a throughput knob. A
/// sqlite connection owns an unsynchronised private heap — its lookaside
/// allocator — and the C API's own accessors mutate it: `sqlite3_value_text()`
/// on a TEXT column allocates in order to NUL-terminate. The decode is
/// therefore as much a critical section as the query, and two threads inside
/// one handle corrupt the free list; the process dies later, in an unrelated
/// allocation. `rusqlite::Connection` is `Send` but *not* `Sync`, so the
/// compiler — not a convention — is what keeps them out.
#[derive(Clone)]
pub struct SqlitePool {
    inner: Arc<PoolInner>,
    /// What this pool addresses. Carried so stores built on it can report a
    /// [`StoreIdentity`] — two pools over one file are one credential set,
    /// and subsystems that coordinate per credential need to see that.
    identity: StoreIdentity,
}

/// The connections, and the gates that hand them out safely.
struct PoolInner {
    /// Where a replacement connection comes from. Kept as the path the caller
    /// opened rather than the canonicalized one so a replacement resolves
    /// exactly as the original did.
    path: std::path::PathBuf,
    /// Connections parked while nobody holds them. A plain mutex is right here:
    /// the critical section is a `Vec` push or pop, never a query.
    idle: Mutex<Vec<rusqlite::Connection>>,
    /// One permit per connection, so a caller arriving at a fully checked-out
    /// pool waits here instead of finding `idle` empty. `Arc` because the
    /// permit outlives this borrow: it rides into the blocking task and is
    /// released only once the connection is back.
    permits: Arc<Semaphore>,
    /// SQLite permits one writer at a time. Queue writers here instead of
    /// making unrelated connections contend inside SQLite until busy_timeout.
    writer: Arc<Semaphore>,
}

impl PoolInner {
    /// Take the connection this caller's permit entitles it to.
    ///
    /// `idle` is empty only when the previous holder's closure panicked and
    /// unwound with the connection, so opening a replacement — rather than
    /// failing, or handing back one the panic may have left mid-statement — is
    /// what keeps "one permit, one connection" true.
    fn take(&self) -> anyhow::Result<rusqlite::Connection> {
        match self.idle.lock().pop() {
            Some(conn) => Ok(conn),
            None => open_connection(&self.path),
        }
    }

    fn give_back(&self, conn: rusqlite::Connection) {
        self.idle.lock().push(conn);
    }
}

/// Open one connection and put it in the state every connection must be in.
///
/// `page_size` and `journal_mode` are persisted in the file header once page 1
/// is written (`page_size` must come before `journal_mode = WAL`, which writes
/// page 1 on a zero-length file), while `synchronous`, `busy_timeout` and
/// `journal_size_limit` are per-handle and would otherwise silently sit at
/// sqlite's defaults. The size limit has to reach every connection because any
/// of them may be the one that resets the WAL.
fn open_connection(path: &std::path::Path) -> anyhow::Result<rusqlite::Connection> {
    let conn = rusqlite::Connection::open(path)
        .map_err(|e| anyhow::anyhow!("failed to open sqlite database {}: {e}", path.display()))?;
    let pragmas = || -> rusqlite::Result<()> {
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.pragma_update(None, "page_size", DB_PAGE_SIZE)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "journal_size_limit", WAL_SIZE_LIMIT)?;
        conn.pragma_update(None, "synchronous", "NORMAL")
    };
    pragmas().map_err(|e| {
        anyhow::anyhow!(
            "failed to configure sqlite connection to {}: {e}",
            path.display()
        )
    })?;
    Ok(conn)
}

/// Repack an existing database onto [`DB_PAGE_SIZE`] when no other process
/// holds it open.
///
/// Fresh files already start at [`DB_PAGE_SIZE`] from [`open_connection`], so
/// this runs at most once over an older deployment's lifetime — right after
/// [`init_db`], while the caller still holds only a single handle.
fn upgrade_page_size_if_needed(
    conn: &mut rusqlite::Connection,
    path: &std::path::Path,
) -> anyhow::Result<()> {
    let current_page_size: i64 = conn
        .query_row("PRAGMA page_size", [], |r| r.get(0))
        .map_err(|e| anyhow::anyhow!("failed to query page_size for {}: {e}", path.display()))?;
    if current_page_size == DB_PAGE_SIZE {
        return Ok(());
    }

    // Leaving WAL requires exclusive database access. Probe with a zero
    // timeout so a short-lived CLI sharing the file with a running gateway
    // skips immediately rather than waiting out BUSY_TIMEOUT.
    conn.busy_timeout(std::time::Duration::ZERO)
        .map_err(|e| anyhow::anyhow!("failed to zero busy_timeout for {}: {e}", path.display()))?;
    let switched = conn
        .query_row("PRAGMA journal_mode = DELETE", [], |r| {
            r.get::<_, String>(0)
        })
        .ok()
        .is_some_and(|mode| mode.eq_ignore_ascii_case("delete"));
    conn.busy_timeout(BUSY_TIMEOUT).map_err(|e| {
        anyhow::anyhow!("failed to restore busy_timeout for {}: {e}", path.display())
    })?;

    if !switched {
        return Ok(());
    }

    let repack = (|| -> rusqlite::Result<()> {
        conn.pragma_update(None, "page_size", DB_PAGE_SIZE)?;
        conn.execute_batch("VACUUM;")?;
        Ok(())
    })();

    conn.pragma_update(None, "journal_mode", "WAL")
        .map_err(|e| anyhow::anyhow!("failed to restore WAL mode for {}: {e}", path.display()))?;
    conn.pragma_update(None, "journal_size_limit", WAL_SIZE_LIMIT)
        .map_err(|e| {
            anyhow::anyhow!(
                "failed to restore journal_size_limit for {}: {e}",
                path.display()
            )
        })?;
    conn.pragma_update(None, "synchronous", "NORMAL")
        .map_err(|e| {
            anyhow::anyhow!("failed to restore synchronous for {}: {e}", path.display())
        })?;

    if let Err(error) = repack {
        tracing::warn!(
            target: "baybo::storage",
            path = %path.display(),
            from_page_size = current_page_size,
            to_page_size = DB_PAGE_SIZE,
            %error,
            "failed to repack sqlite database to target page size; keeping current page size"
        );
    } else {
        tracing::info!(
            target: "baybo::storage",
            path = %path.display(),
            from_page_size = current_page_size,
            to_page_size = DB_PAGE_SIZE,
            "repacked sqlite database to target page size"
        );
    }
    Ok(())
}

impl SqlitePool {
    /// Open (or create) a local sqlite database at the given path.
    pub async fn open(path: impl AsRef<std::path::Path>) -> anyhow::Result<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| anyhow::anyhow!("failed to create {}: {e}", parent.display()))?;
        }
        // Canonicalize so two handles reached by different relative paths
        // still compare equal. The file may not exist yet on first open, so
        // fall back to the parent (which `create_dir_all` just ensured).
        let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| {
            match (path.parent(), path.file_name()) {
                (Some(parent), Some(name)) if !parent.as_os_str().is_empty() => {
                    std::fs::canonicalize(parent)
                        .map(|p| p.join(name))
                        .unwrap_or_else(|_| path.to_path_buf())
                }
                _ => path.to_path_buf(),
            }
        });
        // Pre-create at 0600 so a fresh database is never world-readable, not
        // even for the instant between sqlite's `creat()` and the chmod below.
        // A zero-length file is a valid empty database, so handing sqlite one
        // we made ourselves costs nothing.
        precreate_private(path)?;
        restrict_db_permissions(path);
        let pool = Self::build(path.to_path_buf(), StoreIdentity::File(canonical)).await?;
        // `build` ran `init_db` (and possibly a WAL reset during page-size
        // upgrade), so the WAL and shared-memory sidecars exist by now —
        // re-assert on all three so newly created sidecars stay owner-only.
        restrict_db_permissions(path);
        Ok(pool)
    }

    /// What this pool's data is, for per-credential coordination.
    pub(crate) fn identity(&self) -> StoreIdentity {
        self.identity.clone()
    }

    /// Open every connection up front, rather than lazily on first contention.
    ///
    /// Opening is I/O, and first contention is by definition the moment the
    /// process can least afford to pay for it — at shutdown, say, when every
    /// actor flushes at once. It also makes a database that cannot supply
    /// [`POOL_SIZE`] handles (an fd ceiling, say) fail here, where the error
    /// still names the file, rather than mid-query much later.
    async fn build(path: std::path::PathBuf, identity: StoreIdentity) -> anyhow::Result<Self> {
        let connections = crate::retry::retry_on_busy("sqlite.init_db", || {
            let path = path.clone();
            async move {
                let what = path.display().to_string();
                tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<rusqlite::Connection>> {
                    let mut first = open_connection(&path)?;
                    init_db(&mut first).map_err(|e| {
                        anyhow::anyhow!("failed to initialize schema for {}: {e}", path.display())
                    })?;
                    upgrade_page_size_if_needed(&mut first, &path)?;
                    let mut connections = Vec::with_capacity(POOL_SIZE);
                    connections.push(first);
                    for _ in 1..POOL_SIZE {
                        connections.push(open_connection(&path)?);
                    }
                    Ok(connections)
                })
                .await
                .map_err(|e| anyhow::anyhow!("failed to open sqlite pool for {what}: {e}"))?
            }
        })
        .await?;
        Ok(Self {
            inner: Arc::new(PoolInner {
                path,
                idle: Mutex::new(connections),
                permits: Arc::new(Semaphore::new(POOL_SIZE)),
                writer: Arc::new(Semaphore::new(1)),
            }),
            identity,
        })
    }

    /// Run a read-only `f` against a connection held exclusively for the whole
    /// closure.
    ///
    /// `f` runs on a blocking thread (rusqlite is synchronous), so it must own
    /// its inputs -- bind every parameter as an owned value. The query-only
    /// guard makes an accidentally misclassified write fail rather than bypass
    /// the process-wide writer queue. `op` names the call-site and prefixes
    /// any error.
    pub(crate) async fn interact<F, T>(&self, op: &'static str, f: F) -> Result<T, StorageError>
    where
        F: FnOnce(&mut rusqlite::Connection) -> anyhow::Result<T> + Send + 'static,
        T: Send + 'static,
    {
        self.interact_inner(op, true, None, f).await
    }

    /// Run a mutating `f` after joining this pool's single-writer queue.
    ///
    /// The queue makes an in-process `SQLITE_BUSY` unreachable, so a `BUSY` that
    /// still arrives here is by construction the *cross-process* case — a CLI
    /// invocation writing the file a gateway is live on — which is exactly what
    /// [`crate::retry`] exists for. Hence the retry wrapper on every write
    /// rather than on a hand-picked few.
    ///
    /// `f` is `Fn`, not `FnOnce`, because a retry re-runs it. That is only sound
    /// because a write closure is either a single statement or wraps its
    /// statements in one transaction, so a retried attempt cannot double-apply
    /// a half-finished one — `write_closures_are_retry_safe` guards the rule.
    /// The writer permit is taken *inside* each attempt so the backoff does not
    /// hold the queue shut against writers that would succeed.
    pub(crate) async fn interact_write<F, T>(
        &self,
        op: &'static str,
        f: F,
    ) -> Result<T, StorageError>
    where
        F: Fn(&mut rusqlite::Connection) -> anyhow::Result<T> + Send + Sync + 'static,
        T: Send + 'static,
    {
        let f = Arc::new(f);
        crate::retry::retry_on_busy(op, || {
            let f = Arc::clone(&f);
            async move {
                let writer = self
                    .inner
                    .writer
                    .clone()
                    .acquire_owned()
                    .await
                    .map_err(|e| {
                        StorageError::Internal(anyhow::anyhow!("{op}: writer queue: {e}"))
                    })?;
                self.interact_inner(op, false, Some(writer), move |conn| f(conn))
                    .await
            }
        })
        .await
    }

    async fn interact_inner<F, T>(
        &self,
        op: &'static str,
        read_only: bool,
        writer: Option<OwnedSemaphorePermit>,
        f: F,
    ) -> Result<T, StorageError>
    where
        F: FnOnce(&mut rusqlite::Connection) -> anyhow::Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let permit = self
            .inner
            .permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|e| StorageError::Internal(anyhow::anyhow!("{op}: pool checkout: {e}")))?;
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || {
            let _writer = writer;
            // Moved in so it is released on the blocking thread, after the
            // connection is back in `idle` — a permit handed on while the
            // connection is still out would admit a caller with nothing to
            // take. Declared first so it also drops last.
            let _permit = permit;
            let mut conn = inner
                .take()
                .map_err(|e| StorageError::Internal(anyhow::anyhow!("{op}: {e}")))?;
            let result = if read_only {
                interact_read_only(&mut conn, f)
            } else {
                f(&mut conn)
            };
            let out = result.map_err(|e| match e.downcast::<StorageError>() {
                Ok(error) => error,
                Err(error) => StorageError::Internal(anyhow::anyhow!("{op}: {error}")),
            });
            inner.give_back(conn);
            out
        })
        .await
        // The closure panicked, so it never produced a result. Its connection
        // went with it rather than returning to the pool possibly mid-statement.
        .map_err(|e| StorageError::Internal(anyhow::anyhow!("{op}: {e}")))?
    }
}

fn interact_read_only<F, T>(conn: &mut rusqlite::Connection, f: F) -> anyhow::Result<T>
where
    F: FnOnce(&mut rusqlite::Connection) -> anyhow::Result<T>,
{
    conn.pragma_update(None, "query_only", true)?;
    let result = f(conn);
    let reset = conn.pragma_update(None, "query_only", false);
    match (result, reset) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), Ok(())) => Err(error),
        (Ok(_), Err(error)) => Err(anyhow::anyhow!(
            "failed to leave sqlite read-only checkout: {error}"
        )),
        (Err(error), Err(reset_error)) => Err(error.context(format!(
            "also failed to leave sqlite read-only checkout: {reset_error}"
        ))),
    }
}

/// `?,?,...,?` for an `IN (...)` list of `n` bound values. Callers
/// chunk large lists (see `IN_CHUNK` sites) to stay under sqlite's
/// bound-variable limit.
pub(crate) fn in_placeholders(n: usize) -> String {
    std::iter::repeat_n("?", n).collect::<Vec<_>>().join(",")
}

/// `(?),(?),...,(?)` — the row list for a `VALUES` clause of `n` bound
/// values, i.e. [`in_placeholders`]'s set as a one-column relation that can
/// be joined against. Unlike `IN (...)`, `VALUES` keeps duplicates, so a
/// caller that joins on this must hand over distinct values or accept
/// duplicate output rows.
pub(crate) fn values_placeholders(n: usize) -> String {
    std::iter::repeat_n("(?)", n).collect::<Vec<_>>().join(",")
}

/// Whether a write failed because a **uniqueness** constraint refused it —
/// the row is already there — rather than for any other reason.
///
/// The distinction is between "this was already there" and "sqlite is busy
/// / the disk is full / that column takes another type", and a caller that
/// reports the second as the first tells its user something that never
/// happened.
///
/// The **extended** code, not `ErrorCode::ConstraintViolation`. That wider
/// bucket also holds NOT NULL and CHECK, which are bugs in the statement
/// rather than a row that lost a race, and reporting one of those as
/// "somebody got there first" is the same lie one altitude down.
///
/// Both uniqueness codes are needed. A duplicate `TEXT PRIMARY KEY` reports
/// `SQLITE_CONSTRAINT_PRIMARYKEY` while its *message* still reads "UNIQUE
/// constraint failed", so matching on UNIQUE alone would misfile it.
pub(crate) fn already_there(e: &rusqlite::Error) -> bool {
    matches!(
        e,
        rusqlite::Error::SqliteFailure(err, _)
            if err.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE
                || err.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_PRIMARYKEY
    )
}

fn unique_conflict(error: rusqlite::Error, message: impl std::fmt::Display) -> anyhow::Error {
    if already_there(&error) {
        StorageError::Conflict(message.to_string()).into()
    } else {
        error.into()
    }
}

/// Create all required tables if they do not already exist.
///
/// Timestamp columns (`created_at`, `started_at` on `turns`, etc.) are Unix
/// microseconds — round-trip via `sqlite::time::{to_us, from_us}`. µs is
/// finer than the millisecond granularity of typical web tooling so sub-ms
/// ordering survives (useful for fast local tool spans), and
/// `chrono::timestamp_micros` is infallible. API surfaces (HTTP /
/// OpenAPI / web) re-encode as RFC3339 and don't expose raw µs.
///
/// **Exception — trace tables (`steps`, `spans`).** The `started_at`
/// / `ended_at` columns are TEXT generated columns extracted from
/// the JSON `data` blob via `json_extract`. `baybo-trace` serialises
/// `chrono::DateTime<Utc>` as RFC3339 strings, so these columns
/// hold RFC3339 — sortable lexicographically because the leading
/// `YYYY-MM-DDTHH:MM:SS` prefix is fixed-width and any
/// fractional-second suffix shares a common prefix length within
/// a single insertion path. They don't follow the µs invariant
/// the rest of the schema uses; querying these columns means
/// string comparison, not integer comparison.
fn init_db(conn: &mut rusqlite::Connection) -> anyhow::Result<()> {
    conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS sessions (
                    id                    TEXT PRIMARY KEY,
                    root_session_id       TEXT NOT NULL,
                    trigger_kind          TEXT NOT NULL,
                    -- Flat projection used to scope chat-list reads without
                    -- deserializing every session blob.
                    channel               TEXT,
                    parent_session_id     TEXT,
                    parent_turn_id        TEXT,
                    -- `ToolCall(spawn_subagent)` span on the parent
                    -- that birthed this session, recorded so trace
                    -- viewers can hop from the parent's span to the
                    -- child's session and so sibling subagents from
                    -- one parent turn stay distinguishable. NULL for
                    -- non-subagent (root) sessions.
                    parent_span_id        TEXT,
                    lineage_kind          TEXT,
                    created_at            INTEGER NOT NULL,
                    last_active           INTEGER NOT NULL,
                    -- User-facing chat-list hide flag, set by
                    -- DELETE /v1/chat/sessions/:id. Filtered at the
                    -- chat API layer only; SessionStore::list_all
                    -- does NOT exclude hidden rows, so admin / trace
                    -- surfaces still see them.
                    hidden                INTEGER NOT NULL DEFAULT 0,
                    -- Per-session LLM pin (chat model switch). Flat column,
                    -- NULL ⇒ follow `default-llm`. Like `hidden`, it is owned
                    -- by a targeted UPDATE (`set_last_llm`) and the DO UPDATE
                    -- in `save` omits it, so a concurrent `touch` (load + full
                    -- save) can't clobber a just-set pin; `get` patches
                    -- `Session.state.last_llm` from this column on read.
                    last_llm              TEXT,
                    -- Per-session MODEL pin WITHIN `last_llm`'s entry (a
                    -- `model_list` id). Flat column with the same
                    -- targeted-UPDATE discipline as `last_llm` (owned by
                    -- `set_last_model`, omitted from `save`'s DO UPDATE),
                    -- NULL ⇒ the entry's default model; `get` patches
                    -- `Session.state.last_model` from it on read.
                    last_model            TEXT,
                    -- Per-session reasoning-effort pin, sibling of
                    -- `last_model` with the same targeted-UPDATE discipline
                    -- (`set_last_effort`, omitted from `save`); NULL ⇒ the
                    -- entry's default effort; `get` patches
                    -- `Session.state.last_effort` from it.
                    last_effort           TEXT,
                    -- User-facing chat-list pin flag, set by
                    -- PUT /v1/chat/sessions/:id/pin. Like `hidden` /
                    -- `last_llm` it is a flat column owned by a targeted
                    -- UPDATE (`set_pinned`) and omitted from the DO UPDATE
                    -- in `save`, so a concurrent `touch` (load + full save)
                    -- can't clobber a just-set pin; `get` patches
                    -- `Session.pinned` from this column on read.
                    pinned                INTEGER NOT NULL DEFAULT 0,
                    -- User-facing chat-list archive flag, set by
                    -- PUT /v1/chat/sessions/:id/archive. Presentation
                    -- only — the chat list endpoint returns it on every
                    -- row and never filters on it; clients group
                    -- archived rows themselves. Like `pinned` it is a
                    -- flat column owned by a targeted UPDATE
                    -- (`set_archived`) and omitted from the DO UPDATE
                    -- in `save`; `get` patches `Session.archived` from
                    -- this column on read.
                    archived              INTEGER NOT NULL DEFAULT 0,
                    -- User-facing chat-list folder assignment, set by
                    -- PUT /v1/chat/sessions/:id/folder. NULL ⇒ uncategorized.
                    -- Like `pinned` / `last_llm` it is a flat column owned by
                    -- a targeted UPDATE (`set_folder`) and omitted from the DO
                    -- UPDATE in `save`, so a concurrent `touch` can't clobber a
                    -- just-set assignment; `get` patches `Session.folder_id`
                    -- from this column on read. No FK to session_folders —
                    -- SQLite FKs are off (see set_wal_mode), so folder delete
                    -- nulls this column manually.
                    folder_id             TEXT,
                    -- Per-session read cursor for the chat-list unread badge:
                    -- the highest `session_messages.ordinal` a viewer has read.
                    -- Set (max-wins) by PUT /v1/chat/sessions/:id/read; the
                    -- list endpoint derives `unread_count` = visible replies
                    -- with ordinal > read_cursor. Like the other chat-list flat
                    -- columns it is owned by a targeted UPDATE (`set_read_cursor`)
                    -- and omitted from the DO UPDATE in `save`, so a concurrent
                    -- `touch` can't clobber it. NULL ⇒ nothing read yet.
                    read_cursor           INTEGER,
                    -- Conversation title: generated on the first user turn
                    -- (set_title_if_absent) or renamed by the user
                    -- (set_title). Never written by a blob `save`.
                    title                 TEXT,
                    -- The agent profile this session's work belongs to: its
                    -- soul, skill overlay and memory partition. NULL ⇒ the
                    -- built-in `baybo` profile, which is what every
                    -- unbound channel/TUI session reads as.
                    -- Unlike the other flat columns these two have NO setter
                    -- at all: `save`'s INSERT seeds them and its DO UPDATE
                    -- omits them, which is what makes the binding write-once
                    -- structurally rather than by convention.
                    agent_id              TEXT,
                    -- The bound profile's framework as it stood at creation
                    -- (AgentFramework::as_str()). A snapshot on purpose: a
                    -- transcript written by baybo's own loop cannot later be
                    -- served by an external CLI. NULL ⇒ baybo.
                    agent_framework       TEXT,
                    -- Highest session_messages.ordinal the dream pass has
                    -- been offered for this session; NULL means never
                    -- offered. It is the pass's cursor, and the only one it
                    -- has: rows above it are what new-since-I-last-looked
                    -- means, whoever wrote them. A time window cannot answer
                    -- that, because the rows a pass misses are the ones
                    -- appended AFTER it read -- by a turn that was still
                    -- running, or by a background-notification delivery that
                    -- opens no turn at all -- and those carry
                    -- MessageSource::Agent, so no human-message predicate
                    -- over any window will ever select them. Owned by a
                    -- targeted UPDATE (set_dreamed_through_ordinal,
                    -- max-wins) and omitted from save's DO UPDATE like every
                    -- other flat column. See docs/modules/memory-builtin.md.
                    dreamed_through_ordinal INTEGER,
                    -- The provider's input-token count for the first
                    -- `token_anchor_message_count` active rows as of
                    -- `token_anchor_through_ordinal`, under the model and
                    -- tool-schema estimate it was measured with
                    -- (`baybo_store::TokenAnchor`). Replaced after every
                    -- main LLM call by `record_token_anchor` so a rehydrated
                    -- actor budgets from the provider's number instead of a
                    -- full re-estimate. Derived data: NULL costs one
                    -- estimate, nothing more. Flat columns under the same
                    -- targeted-UPDATE discipline as the cursors above,
                    -- omitted from save's DO UPDATE, and never read into
                    -- `Session` -- `load_token_anchor` is their only reader.
                    token_anchor_model    TEXT,
                    token_anchor_tokens   INTEGER,
                    token_anchor_message_count INTEGER,
                    token_anchor_request_overhead INTEGER,
                    token_anchor_through_ordinal INTEGER,
                    data                  TEXT NOT NULL,
                    -- The board this session's work belongs to, extracted
                    -- from the trigger rather than stored a second time.
                    -- Both board-bearing triggers keep it at the same JSON
                    -- path: `Issue` always carries one, `Cron` carries one
                    -- when the job files onto a board. A subagent inherits
                    -- its parent's trigger, so a whole spawn tree answers
                    -- this column identically without walking lineage.
                    -- NULL for ordinary chat and for board-less cron.
                    project_id            TEXT GENERATED ALWAYS AS
                                          (json_extract(data, '$.trigger.project_id')) VIRTUAL
                );
                -- Serves the board spend readers, which bill a run for what
                -- its subagents spent: a subagent session's root is the
                -- session the run works in, so this is the edge from one
                -- run to its whole spawn tree. (Dropped in the 2026-07
                -- unused-column audit when nothing filtered on the column;
                -- the budget gate now does.)
                CREATE INDEX IF NOT EXISTS idx_sessions_root
                    ON sessions(root_session_id);
                -- User-created folders for organising the chat-session list.
                -- Two-level tree via self-referential `parent_id` (NULL =
                -- top-level; the depth cap of 2 is enforced in the session
                -- manager, not here). This is the PARENT entity —
                -- sessions.folder_id points into it — so it is NOT a
                -- per-session CASCADE child; deleting a folder dissolves the
                -- grouping in code (nulls child sessions, promotes
                -- sub-folders) and never removes session rows.
                CREATE TABLE IF NOT EXISTS session_folders (
                    id          TEXT PRIMARY KEY,
                    parent_id   TEXT,
                    name        TEXT NOT NULL,
                    position    INTEGER NOT NULL,
                    created_at  INTEGER NOT NULL
                );
                CREATE INDEX IF NOT EXISTS idx_session_folders_parent
                    ON session_folders(parent_id);
                CREATE INDEX IF NOT EXISTS idx_sessions_parent
                    ON sessions(parent_session_id, lineage_kind)
                    WHERE lineage_kind IS NOT NULL;
                CREATE INDEX IF NOT EXISTS idx_sessions_parent_span
                    ON sessions(parent_span_id)
                    WHERE parent_span_id IS NOT NULL;
                CREATE INDEX IF NOT EXISTS idx_sessions_last_active
                    ON sessions(last_active DESC);
                -- Append-only per-message log. One row per appended
                -- ChatMessage; `/compact` does not delete or rewrite
                -- prior rows — it inserts the summary message(s) at
                -- the next ordinal and bulk-marks earlier active rows
                -- with `superseded_by = first_summary_ordinal`. The
                -- active LLM context is the rows where
                -- `superseded_by IS NULL` ordered by `ordinal`; the
                -- full historical transcript ignores the column.
                CREATE TABLE IF NOT EXISTS session_messages (
                    session_id    TEXT NOT NULL,
                    ordinal       INTEGER NOT NULL,
                    role          TEXT NOT NULL,
                    content       TEXT NOT NULL,
                    created_at    INTEGER NOT NULL,
                    superseded_by INTEGER,
                    -- Provenance of the row (`baybo_model::MessageSource`):
                    -- 'user' (a genuine channel input), 'cron' (a cron fire's
                    -- framed prompt), or 'agent' (everything else the agent
                    -- injects/produces). The agent appends several
                    -- `role = 'user'` rows (skill reminders, the cron fire,
                    -- subagent tasks); this column tells the genuine prompt and
                    -- the cron fire apart from them without guessing by content.
                    source        TEXT NOT NULL DEFAULT 'agent',
                    -- Client idempotency key for genuine channel input. Used by
                    -- reconnect/history replay to reconcile optimistic user
                    -- bubbles; empty for rows without a client-supplied id.
                    platform_msg_id TEXT NOT NULL DEFAULT '',
                    -- Durable idempotency key for a source event that may be
                    -- replayed after a crash (for example a cron execution or
                    -- a background-notification batch operation). NULL for
                    -- ordinary transcript rows.
                    source_event_id TEXT,
                    -- 1 for a row `apply_session_compaction` wrote (the reseeded
                    -- system prompt, the summary head, and the recent turns kept
                    -- verbatim + re-injected into the new active set); 0 for a
                    -- genuine appended transcript turn. The chat DISPLAY reads
                    -- (`_tail`, `_since`, `last_user_messages`) filter
                    -- `compaction_inserted = 0` so the view is the real
                    -- conversation once — the re-injected copies are hidden and
                    -- their still-present superseded originals render instead.
                    -- The LLM-context reads (`load_active_session_messages`,
                    -- `_up_to`) and trace reads MUST ignore this column: the
                    -- machinery rows ARE the model's context.
                    compaction_inserted INTEGER NOT NULL DEFAULT 0,
                    -- Large content arrays live in `content_payloads` under a
                    -- 32-byte SHA-256 BLOB key; this row keeps `[]` so
                    -- generated/inspection paths still see valid JSON. NULL
                    -- means `content` itself is authoritative.
                    content_payload_hash BLOB,
                    PRIMARY KEY (session_id, ordinal)
                );
                CREATE INDEX IF NOT EXISTS idx_session_messages_active
                    ON session_messages(session_id, ordinal)
                    WHERE superseded_by IS NULL;
                -- Distinct compaction watermarks (`superseded_by IS NOT NULL`)
                -- for `compaction_boundaries` — the summary-head ordinals the
                -- chat view draws its pre-compaction dividers at. A covering
                -- partial index so that lookup never scans the full per-session
                -- log; the active index's `WHERE superseded_by IS NULL` cannot
                -- serve the opposite predicate.
                CREATE INDEX IF NOT EXISTS idx_session_messages_superseded
                    ON session_messages(session_id, superseded_by)
                    WHERE superseded_by IS NOT NULL;
                -- Cross-session, time-ranged lookup of human messages —
                -- what the dream pass asks for: who spoke to me since the
                -- last pass. Both indexes above are keyed on
                -- `session_id` first, so neither can serve a global
                -- `created_at` range scan; without this the query reads the
                -- whole message log. Plain composite rather than partial:
                -- sqlite will not reliably match a query's `source IN (…)`
                -- against a partial index's identical WHERE clause.
                CREATE INDEX IF NOT EXISTS idx_session_messages_source_created
                    ON session_messages(source, created_at);

                -- Identity of the pipeline that produced `message_fts`, so a
                -- changed segmenter rebuilds instead of leaving half the index
                -- speaking a different alphabet than the queries. `message_fts`
                -- itself is NOT created here: it is dropped and recreated by
                -- `search::rebuild_if_stale` off this fingerprint, because
                -- `CREATE ... IF NOT EXISTS` cannot migrate a column onto a table
                -- that already exists. See `docs/search.md`.
                CREATE TABLE IF NOT EXISTS search_meta (
                    key   TEXT PRIMARY KEY,
                    value TEXT NOT NULL
                );

                -- Out-of-band events shown in the chat transcript but NOT part
                -- of the LLM conversation: a user's control-command echo
                -- (`/stop`, `/compact`) and the resulting notices (plus any other
                -- out-of-band notice). Kept out of `session_messages` on purpose
                -- so that table stays exactly the LLM context — no filtering,
                -- intact ordinal/marker invariants, accurate trace inputs. The
                -- chat view interleaves these by `after_ordinal` (the
                -- `session_messages.ordinal` the event follows, or -1 if none
                -- yet) so they land in the right page on scroll-up too. `kind` is
                -- one of 'command' / 'notice_info' / 'notice_warn' /
                -- 'notice_error' (`baybo_model::ControlEventKind`); `seq` is a
                -- per-session monotonic id (stable key + same-anchor tiebreak);
                -- `created_at` is the event's own time, shown in the UI.
                CREATE TABLE IF NOT EXISTS session_control_events (
                    session_id      TEXT    NOT NULL,
                    seq             INTEGER NOT NULL,
                    after_ordinal   INTEGER NOT NULL,
                    kind            TEXT    NOT NULL,
                    text            TEXT    NOT NULL,
                    created_at      INTEGER NOT NULL,
                    platform_msg_id TEXT    NOT NULL DEFAULT '',
                    PRIMARY KEY (session_id, seq)
                );

                -- The session planning checklist (Task*). One row
                -- per task; each TaskUpdate is a per-row UPDATE so it never
                -- clobbers, and is never clobbered by, the full-blob writers
                -- on the `sessions` row. CASCADE reaps tasks on user-triggered
                -- session delete; the runtime never sweeps them.
                CREATE TABLE IF NOT EXISTS session_tasks (
                    session_id  TEXT    NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                    task_id     TEXT    NOT NULL,
                    -- Brief title.
                    subject     TEXT    NOT NULL,
                    -- Task body (what needs to be done).
                    description TEXT    NOT NULL,
                    -- TaskStatus::as_str(); an unrecognized value (future
                    -- variant) is skipped on read, never 500s the list.
                    status      TEXT    NOT NULL,
                    -- JSON array of TaskId strings (advisory ordering).
                    depends_on  TEXT    NOT NULL DEFAULT '[]',
                    -- Unix µs (matches the rest of the µs schema).
                    created_at  INTEGER NOT NULL,
                    updated_at  INTEGER NOT NULL,
                    PRIMARY KEY (session_id, task_id)
                );
                CREATE INDEX IF NOT EXISTS idx_session_tasks_session
                    ON session_tasks(session_id);

                -- The human-ask ledger: every prompt handed to a human
                -- (tool approvals, AskUser questions), written before it is
                -- shown. Rows are NEVER deleted — resolved rows are the audit
                -- trail. pending = resolved_at IS NULL; resolved = decided,
                -- applied_at IS NULL; applied = a turn consumed it.
                CREATE TABLE IF NOT EXISTS human_asks (
                    ask_id        TEXT PRIMARY KEY,
                    session_id    TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                    -- ChannelType; which queue a pending row reloads into.
                    channel       TEXT NOT NULL,
                    -- The LLM tool_use id the ask blocks (not unique).
                    tool_call_id  TEXT NOT NULL,
                    -- The turn that raised the ask.
                    turn_id       TEXT NOT NULL,
                    -- AskKind::as_str(): 'approval' | 'question'.
                    kind          TEXT NOT NULL,
                    -- AskPhase::as_str(): 'before_execute' | 'during_execute_resumable' | 'during_execute_non_resumable'.
                    phase         TEXT NOT NULL,
                    -- AskRequest JSON.
                    request       TEXT NOT NULL,
                    -- Unix µs.
                    created_at    INTEGER NOT NULL,
                    -- NULL = pending.
                    resolved_at   INTEGER,
                    -- AskResolution JSON, NULL while pending.
                    resolution    TEXT,
                    -- NULL until a turn consumed the resolution.
                    applied_at    INTEGER
                );
                CREATE INDEX IF NOT EXISTS idx_human_asks_unapplied
                    ON human_asks(session_id, created_at) WHERE applied_at IS NULL;

                CREATE TABLE IF NOT EXISTS secrets (
                    name            TEXT PRIMARY KEY,
                    encrypted_value BLOB NOT NULL
                );

                CREATE TABLE IF NOT EXISTS cost_records (
                    id                              INTEGER PRIMARY KEY AUTOINCREMENT,
                    user_id                         TEXT    NOT NULL,
                    session_id                      TEXT    NOT NULL,
                    turn_id                         TEXT    NOT NULL,
                    span_id                         TEXT    NOT NULL,
                    -- Call purpose (CallReason). Nullable: rows written before
                    -- this column read NULL and map to the default reason.
                    reason                          TEXT,
                    model                           TEXT    NOT NULL,
                    -- Reasoning effort carried by the call request. Nullable
                    -- for requests without the setting.
                    reasoning_effort                TEXT,
                    input_tokens                    INTEGER NOT NULL,
                    output_tokens                   INTEGER NOT NULL,
                    cached_input_tokens             INTEGER NOT NULL DEFAULT 0,
                    cache_creation_input_tokens     INTEGER NOT NULL DEFAULT 0,
                    -- Spend in micro-USD (USD × 10^6). INTEGER, never REAL —
                    -- floats accumulate rounding error across SUM() and
                    -- quota comparisons.
                    cost_usd                        INTEGER NOT NULL,
                    timestamp                       INTEGER NOT NULL
                );
                -- Covers both `(user_id, timestamp)` range queries and any
                -- `user_id`-only prefix lookup.
                CREATE INDEX IF NOT EXISTS idx_cost_user_ts ON cost_records(user_id, timestamp);
                CREATE INDEX IF NOT EXISTS idx_cost_timestamp ON cost_records(timestamp);
                CREATE INDEX IF NOT EXISTS idx_cost_session ON cost_records(session_id);
                CREATE INDEX IF NOT EXISTS idx_cost_turn ON cost_records(turn_id);

                -- Shared immutable zstd payloads. Compressible JSON bodies of
                -- at least 1 KiB point here by raw 32-byte SHA-256 digest from
                -- their first write; small or incompressible rows stay inline.
                -- The owning row keeps a tiny valid-JSON projection so its
                -- generated/index columns continue to work without teaching
                -- SQLite how to decompress zstd.
                CREATE TABLE IF NOT EXISTS content_payloads (
                    hash          BLOB PRIMARY KEY
                                  CHECK (typeof(hash) = 'blob' AND length(hash) = 32),
                    original_size INTEGER NOT NULL,
                    data          BLOB NOT NULL,
                    ref_count     INTEGER NOT NULL DEFAULT 0 CHECK (ref_count >= 0)
                );

                CREATE TABLE IF NOT EXISTS turns (
                    id                       TEXT PRIMARY KEY,
                    session_id               TEXT NOT NULL,
                    parent_turn_id           TEXT,
                    kind                     TEXT NOT NULL,
                    status_kind              TEXT NOT NULL,
                    created_at               INTEGER NOT NULL,
                    started_at               INTEGER,
                    ended_at                 INTEGER,
                    created_subus_ns         INTEGER NOT NULL DEFAULT 0,
                    started_subus_ns         INTEGER NOT NULL DEFAULT 0,
                    ended_subus_ns           INTEGER NOT NULL DEFAULT 0,
                    origin                   TEXT NOT NULL,
                    status_detail            TEXT,
                    final_result             TEXT,
                    result_payload_hash      BLOB,
                    emitted_span_ids         TEXT,
                    data                     TEXT NOT NULL,
                    data_payload_hash        BLOB
                );
                CREATE INDEX IF NOT EXISTS idx_turns_session
                    ON turns(session_id, created_at);
                CREATE INDEX IF NOT EXISTS idx_turns_status
                    ON turns(status_kind);
                CREATE INDEX IF NOT EXISTS idx_turns_created
                    ON turns(created_at DESC);
                CREATE INDEX IF NOT EXISTS idx_turns_parent
                    ON turns(parent_turn_id);

                -- Trace tables: one logical canonical JSON value per row.
                -- Large values are payload-backed while `data` retains the
                -- fields VIRTUAL generated columns need for indexed lookups.
                -- Adding a non-indexed field remains a serde-only change in
                -- `baybo-trace`.
                CREATE TABLE IF NOT EXISTS steps (
                    id         TEXT PRIMARY KEY,
                    data       TEXT NOT NULL,
                    data_payload_hash BLOB,
                    turn_id    TEXT GENERATED ALWAYS AS (json_extract(data, '$.turn_id')) VIRTUAL,
                    started_at TEXT GENERATED ALWAYS AS (json_extract(data, '$.started_at')) VIRTUAL,
                    ended_at   TEXT GENERATED ALWAYS AS (json_extract(data, '$.ended_at')) VIRTUAL
                );
                CREATE INDEX IF NOT EXISTS idx_steps_turn
                    ON steps(turn_id, started_at);
                -- Serves the boot recovery sweep: only genuinely open
                -- rows are read instead of json_extract-scanning every
                -- step/span blob.
                CREATE INDEX IF NOT EXISTS idx_steps_open
                    ON steps(id) WHERE ended_at IS NULL;

                CREATE TABLE IF NOT EXISTS spans (
                    id         TEXT PRIMARY KEY,
                    data       TEXT NOT NULL,
                    data_payload_hash BLOB,
                    step_id    TEXT GENERATED ALWAYS AS (json_extract(data, '$.step_id')) VIRTUAL,
                    started_at TEXT GENERATED ALWAYS AS (json_extract(data, '$.started_at')) VIRTUAL,
                    ended_at   TEXT GENERATED ALWAYS AS (json_extract(data, '$.ended_at')) VIRTUAL
                );
                CREATE INDEX IF NOT EXISTS idx_spans_step
                    ON spans(step_id, started_at);
                CREATE INDEX IF NOT EXISTS idx_spans_open_step
                    ON spans(step_id) WHERE ended_at IS NULL;

                CREATE TABLE IF NOT EXISTS span_events (
                    span_id         TEXT    NOT NULL,
                    seq             INTEGER NOT NULL,
                    data            TEXT    NOT NULL,
                    data_payload_hash BLOB,
                    PRIMARY KEY (span_id, seq)
                );

                -- Tool definitions an `LlmCall` span offered the model,
                -- content-addressed so a session-stable set is stored once
                -- instead of on every span that saw it (tens of KB each —
                -- inline copies would dwarf the spans referencing them).
                -- `hash` is the digest of `data`, so writes are INSERT OR
                -- IGNORE and rows are immutable.
                CREATE TABLE IF NOT EXISTS llm_tool_sets (
                    hash            TEXT    PRIMARY KEY,
                    data            TEXT    NOT NULL,
                    data_payload_hash BLOB
                );

                CREATE TABLE IF NOT EXISTS cron_jobs (
                    id              TEXT    PRIMARY KEY,
                    user_id         TEXT    NOT NULL,
                    status          TEXT    NOT NULL,
                    -- Unix µs; 0 means 'no scheduled fire'
                    -- (replaces the empty-string sentinel from the prior
                    -- TEXT/RFC3339 schema).
                    next_trigger_at INTEGER NOT NULL DEFAULT 0,
                    -- Recycle bin (Unix µs; NULL = live). Orthogonal to
                    -- `status`. Every listing filters on `deleted_at IS NULL`
                    -- in SQL, which is what keeps a deleted turn out of the
                    -- tick loop; the full value also rides in `data`.
                    deleted_at      INTEGER,
                    -- Whether the job's cron GROUP is pinned in the chat list
                    -- (docs/cron-groups.md). A flat column, never the `data`
                    -- blob (like `deleted_at`): every blob write reconstructs the
                    -- row from a snapshot the caller holds and `record_fire`
                    -- re-serializes it on every fire, so a pin in the blob would
                    -- be reverted by the next tick. Written only by `set_pinned`.
                    pinned          INTEGER NOT NULL DEFAULT 0,
                    -- Whether the runtime seeds and owns this job (the dream
                    -- pass). Flat, never the blob, for the same reason
                    -- `pinned` is. A built-in job is pausable and
                    -- reschedulable but not deletable — `delete` refuses it.
                    builtin         INTEGER NOT NULL DEFAULT 0,
                    data            TEXT    NOT NULL
                );

                CREATE TABLE IF NOT EXISTS cron_executions (
                    id                  TEXT    PRIMARY KEY,
                    job_id              TEXT    NOT NULL,
                    user_id             TEXT    NOT NULL,
                    scheduled_fire_time INTEGER NOT NULL DEFAULT 0,
                    triggered_at        INTEGER NOT NULL,
                    status              TEXT    NOT NULL DEFAULT 'pending',
                    -- Delivery ledger for a one-shot fire's result (Unix µs;
                    -- NULL = not yet). `completed_at` is set when the fire's
                    -- turn ends, `notified_at` when its result reached the
                    -- origin conversation (or was terminally dropped) — the
                    -- pair drives the boot re-drive scan. The full ledger
                    -- (outcome, reply ordinal, fire session) rides in `data`;
                    -- these two are columns so the scan is a query, not a
                    -- full-table deserialize.
                    completed_at        INTEGER,
                    notified_at         INTEGER,
                    data                TEXT    NOT NULL
                );
                CREATE INDEX IF NOT EXISTS idx_cron_executions_job_id ON cron_executions(job_id);
                CREATE UNIQUE INDEX IF NOT EXISTS idx_cron_executions_dedup ON cron_executions(job_id, scheduled_fire_time);
                CREATE INDEX IF NOT EXISTS idx_cron_executions_status ON cron_executions(status);
                CREATE TABLE IF NOT EXISTS skill_risk_assessments (
                    skill_name   TEXT NOT NULL,
                    content_hash TEXT NOT NULL,
                    level        TEXT NOT NULL,
                    rationale    TEXT NOT NULL,
                    model        TEXT NOT NULL,
                    assessed_at  INTEGER NOT NULL,
                    PRIMARY KEY (skill_name, content_hash)
                );

                CREATE TABLE IF NOT EXISTS skill_risk_assessment_jobs (
                    skill_name   TEXT    NOT NULL,
                    content_hash TEXT    NOT NULL,
                    source_path  TEXT    NOT NULL,
                    status       TEXT    NOT NULL,
                    attempts     INTEGER NOT NULL DEFAULT 0,
                    last_error   TEXT,
                    created_at   INTEGER NOT NULL,
                    updated_at   INTEGER NOT NULL,
                    PRIMARY KEY (skill_name, content_hash)
                );
                CREATE TABLE IF NOT EXISTS channel_sessions (
                    channel_type TEXT    NOT NULL,
                    user_id      TEXT    NOT NULL,
                    session_id   TEXT    NOT NULL,
                    created_at   INTEGER NOT NULL,
                    PRIMARY KEY (channel_type, user_id)
                );
                CREATE INDEX IF NOT EXISTS idx_channel_sessions_session
                    ON channel_sessions(session_id);

                CREATE TABLE IF NOT EXISTS channel_bots (
                    channel_type TEXT    NOT NULL,
                    bot_id       TEXT    NOT NULL,
                    created_at   INTEGER NOT NULL,
                    PRIMARY KEY (channel_type, bot_id)
                );

                CREATE TABLE IF NOT EXISTS blobs (
                    blob_id           TEXT PRIMARY KEY,
                    mime_type         TEXT NOT NULL,
                    size              INTEGER NOT NULL,
                    uploader_identity TEXT,
                    read_token        TEXT,
                    created_at        INTEGER NOT NULL,
                    last_accessed_at  INTEGER NOT NULL
                );
                CREATE INDEX IF NOT EXISTS idx_blobs_uploader_identity_size
                    ON blobs(uploader_identity, size)
                    WHERE uploader_identity IS NOT NULL;

                -- User-managed agent profiles (chat personas). The seeded
                -- built-in `baybo` row (builtin = 1) is read-only except its
                -- avatar: update/delete run WHERE builtin = 0 in the store
                -- impl and create never binds `builtin`, so the open()-time
                -- seed is the only writer of 1. avatar_blob_id is a soft
                -- reference into blobs (FKs are off — see set_wal_mode).
                -- Skills, prompt and display NAME are all absent on
                -- purpose: skills come live from the registry, and an
                -- agent's prompt and name are its own
                -- `personas/<id>/{SOUL,IDENTITY}.md` — files it rewrites
                -- itself, which no column could track (see
                -- docs/modules/agent-profiles.md).
                CREATE TABLE IF NOT EXISTS agent_profiles (
                    id              TEXT PRIMARY KEY,
                    description     TEXT NOT NULL,
                    avatar_blob_id  TEXT,
                    framework       TEXT NOT NULL,
                    -- What this agent runs on, one column per level of
                    -- `LlmPin`: the entry, the model within it, the thinking
                    -- rung. NULL inherits at each level, and the three are
                    -- only ever written together.
                    llm             TEXT,
                    llm_model       TEXT,
                    llm_effort      TEXT,
                    builtin         INTEGER NOT NULL DEFAULT 0,
                    -- A project team member. Both NULL for a global agent;
                    -- both set for a teammate. Nothing sets one alone —
                    -- see `TeamMembership`.
                    project_id      TEXT,
                    handle          TEXT,
                    -- Which agent hired this one. NULL is the operator.
                    hired_by        TEXT,
                    -- Removed from its team. The row stays: issues, runs and
                    -- timeline entries all name agents by id.
                    deleted_at      INTEGER,
                    created_at      INTEGER NOT NULL,
                    updated_at      INTEGER NOT NULL
                );

                CREATE TABLE IF NOT EXISTS channel_pairings (
                    channel_type TEXT    NOT NULL,
                    bot_id       TEXT    NOT NULL,
                    user_id      TEXT    NOT NULL,
                    code         TEXT    NOT NULL,
                    status       TEXT    NOT NULL,
                    created_at   INTEGER NOT NULL,
                    expires_at   INTEGER,
                    approved_at  INTEGER,
                    PRIMARY KEY (channel_type, bot_id, user_id)
                );
                CREATE UNIQUE INDEX IF NOT EXISTS idx_channel_pairings_code
                    ON channel_pairings(code);

                -- `auth_token` holds `sha256:<hex>` — the DIGEST of the
                -- bearer, never the bearer itself. The column name is
                -- historical; the `sha256:` tag makes the value self-describing.
                CREATE TABLE IF NOT EXISTS devices (
                    device_id     TEXT    NOT NULL,
                    device_pubkey BLOB    NOT NULL,
                    auth_token    TEXT    NOT NULL,
                    status        TEXT    NOT NULL,
                    rendezvous_id TEXT,
                    created_at    INTEGER NOT NULL,
                    approved_at   INTEGER,
                    last_seen_at  INTEGER,
                    relay_url     TEXT    NOT NULL DEFAULT '',
                    push_url      TEXT    NOT NULL DEFAULT '',
                    remote_api_key  TEXT    NOT NULL DEFAULT '',
                    PRIMARY KEY (device_id)
                );
                CREATE UNIQUE INDEX IF NOT EXISTS idx_devices_auth_token
                    ON devices(auth_token);
                -- One gateway = one app: at most one Approved device at a time.
                -- A partial unique index on the (constant-valued) status column
                -- of approved rows admits exactly one such row. Re-pairing the
                -- same device refreshes its row in place; a different device
                -- supersedes the prior binding (see
                -- DeviceStore::create_replacing_approved), whose row goes Revoked
                -- and drops out of this partial index.
                CREATE UNIQUE INDEX IF NOT EXISTS idx_devices_one_approved
                    ON devices(status) WHERE status = 'approved';

                -- Deck cards (docs/modules/deck.md). The row is authoritative
                -- runtime state; the agent-authored bundle lives on disk at
                -- workspace/deck/<id>/. last_seq is the push counter — on the
                -- card row, never derived from the prunable snapshot table,
                -- so it cannot regress across a restart. deleted_at is the
                -- soft-delete recycle bin (the cron_jobs pattern).
                CREATE TABLE IF NOT EXISTS deck_cards (
                    id             TEXT    PRIMARY KEY,
                    title          TEXT    NOT NULL,
                    position       INTEGER NOT NULL,
                    size           TEXT    NOT NULL,
                    -- Comma-separated grid sizes the card implements; the ⤢
                    -- cycle stays inside this set. Empty falls back to [size].
                    sizes          TEXT    NOT NULL DEFAULT '',
                    -- Whether the card declares a maximized layout (⛶).
                    maximize       INTEGER NOT NULL DEFAULT 0,
                    enabled        INTEGER NOT NULL DEFAULT 1,
                    quarantined_at INTEGER,
                    deleted_at     INTEGER,
                    spec_hash      TEXT    NOT NULL,
                    last_seq       INTEGER NOT NULL DEFAULT 0,
                    created_at     INTEGER NOT NULL
                );
                CREATE INDEX IF NOT EXISTS idx_deck_cards_live
                    ON deck_cards(position) WHERE deleted_at IS NULL;

                -- Ephemeral render snapshots, pruned to latest-N on insert by
                -- the store impl (no background sweeper).
                CREATE TABLE IF NOT EXISTS deck_snapshots (
                    card_id    TEXT    NOT NULL,
                    seq        INTEGER NOT NULL,
                    payload    TEXT    NOT NULL,
                    fetched_at INTEGER NOT NULL,
                    error      TEXT,
                    PRIMARY KEY (card_id, seq)
                );

                -- Kanban projects (docs/todo/kanban.md). The id is also the
                -- project's directory name under workspace/projects/, which
                -- is why ProjectId carries a grammar rather than being
                -- opaque. archived_at is the soft-archive recycle bin (the
                -- cron_jobs pattern); there is no hard delete.
                CREATE TABLE IF NOT EXISTS projects (
                    id          TEXT    PRIMARY KEY,
                    name        TEXT    NOT NULL,
                    description TEXT    NOT NULL DEFAULT '',
                    -- Absolute path to the git repo the team works in.
                    workdir     TEXT    NOT NULL,
                    -- Micro-USD this board's agents may spend per UTC day.
                    -- NULL is no ceiling. INTEGER, never REAL — see
                    -- `cost_records.cost_usd`.
                    daily_budget_micros INTEGER,
                    -- Tokens this board's agents may spend per UTC day,
                    -- over the same window and the same rows as
                    -- `daily_budget_micros`. NULL is no ceiling. The meter
                    -- that still measures something on a subscription
                    -- plan, where every `cost_records.cost_usd` is 0.
                    daily_budget_tokens INTEGER,
                    -- How many runs this board may start on its own by
                    -- promoting Todo cards. NULL on a row written before
                    -- the column existed, and resolved on the way out to
                    -- `DEFAULT_MAX_PARALLEL_ISSUE_RUNS` rather than to a SQL
                    -- default that would be the number's second home.
                    max_parallel_issue_runs INTEGER,
                    -- Whether this board's agents may land a card's branch
                    -- in the repository's own checkout, through
                    -- `IssueMerge`. NULL resolves to
                    -- `DEFAULT_AGENTS_MAY_MERGE`, for the reason above.
                    agents_may_merge INTEGER,
                    -- Last time a scheduling rule changed; ordinary metadata
                    -- edits leave it untouched.
                    rules_changed_at INTEGER,
                    archived_at INTEGER,
                    created_at  INTEGER NOT NULL,
                    updated_at  INTEGER NOT NULL
                );

                -- One card on one board. `number` is the human address and
                -- is per-project, assigned inside the insert transaction;
                -- the unique index below is the backstop that turns a race
                -- into a constraint trip rather than two issues called #3.
                -- The ULID `id` is what child tables (runs, events) will
                -- reference — the REST surface never addresses by it, so a
                -- request cannot name an issue without naming its project.
                CREATE TABLE IF NOT EXISTS issues (
                    id             TEXT    PRIMARY KEY,
                    project_id     TEXT    NOT NULL,
                    number         INTEGER NOT NULL,
                    title          TEXT    NOT NULL,
                    description    TEXT    NOT NULL DEFAULT '',
                    -- Files hung on the description, as a JSON array of
                    -- `IssueAttachment`. A blob store id is a capability,
                    -- so this column holds read tokens: it is as sensitive
                    -- as the bytes it points at.
                    attachments    TEXT    NOT NULL DEFAULT '[]',
                    status         TEXT    NOT NULL,
                    priority       TEXT    NOT NULL DEFAULT 'none',
                    -- Who is on it. An agent profile id, or NULL for work
                    -- nobody has picked up.
                    assignee       TEXT,
                    -- Dense rank within (project_id, status); a move
                    -- renumbers the whole target column in one transaction.
                    position       INTEGER NOT NULL,
                    blocked_reason TEXT,
                    -- Sub-issues, one level deep. `stage` is the barrier a
                    -- child belongs to under its parent; it is 0 and
                    -- meaningless on a top-level issue.
                    parent_issue_id TEXT,
                    stage          INTEGER NOT NULL DEFAULT 0,
                    -- What opened this card, for callers that must not open
                    -- it twice. Namespaced server-side; NULL for anything a
                    -- person or an ordinary run created.
                    source_key     TEXT,
                    -- The card whose run filed this one. Provenance, not
                    -- hierarchy: unbounded in depth, gates nothing, and
                    -- written once at creation so it can never cycle.
                    filed_from_issue_id TEXT,
                    -- The branch this issue's work landed on. NULL until it
                    -- has a commit: worktree and branch are separate ideas,
                    -- and a research issue that produced a report and no
                    -- code should show no branch anywhere.
                    branch         TEXT,
                    -- Kept in front of the operator: a pinned card is read
                    -- first in its column. Reading order only — it is not a
                    -- second `position` and not a second `priority`, and no
                    -- query orders by it.
                    pinned         INTEGER NOT NULL DEFAULT 0,
                    -- When the operator last opened this card. The only read
                    -- state in the feature: an agent's comment and a card
                    -- arriving in Review leave no other trace when read, and
                    -- it lives per card rather than per board so that opening
                    -- one card cannot silence a question asked on another.
                    read_at        INTEGER,
                    cancelled_at   INTEGER,
                    created_at     INTEGER NOT NULL,
                    updated_at     INTEGER NOT NULL
                );
                CREATE UNIQUE INDEX IF NOT EXISTS idx_issues_number
                    ON issues(project_id, number);
                -- Serves the board's only read: one project's cards,
                -- column by column, in order.
                CREATE INDEX IF NOT EXISTS idx_issues_board
                    ON issues(project_id, status, position);

                -- One execution of one issue by its assignee. The row IS the
                -- delivery ledger entry: it is written before anything is
                -- dispatched, stamped on resolution, and re-driven at boot,
                -- so a crash anywhere in between leaves work that resumes
                -- rather than a card that shimmers forever.
                CREATE TABLE IF NOT EXISTS issue_runs (
                    id         TEXT    PRIMARY KEY,
                    issue_id   TEXT    NOT NULL,
                    project_id TEXT    NOT NULL,
                    number     INTEGER NOT NULL,
                    agent_id   TEXT    NOT NULL,
                    -- The issue's session, stamped when the run is claimed
                    -- and null until then. NOT cleared by the boot sweep: a
                    -- run returned to the queue keeps the session it was
                    -- already working in, so the resumed run continues one
                    -- transcript instead of opening a second.
                    session_id TEXT,
                    trigger    TEXT    NOT NULL,
                    status     TEXT    NOT NULL,
                    attempt    INTEGER NOT NULL,
                    -- How many process starts have found this run in flight
                    -- and handed it back to the queue. Zero on a row written
                    -- before the meter existed, which reads as never
                    -- interrupted: the counter starts when the meter does,
                    -- and back-filling it from timeline entries would be a
                    -- second home for the rule that bounds it.
                    resumes    INTEGER NOT NULL DEFAULT 0,
                    error      TEXT,
                    created_at INTEGER NOT NULL,
                    started_at INTEGER,
                    settled_at INTEGER
                );
                -- The dedupe guard, structural rather than checked: an issue
                -- may hold at most one unfinished run. Two drags racing trip
                -- the constraint instead of starting the same work twice —
                -- and it is what lets the waiter treat 'the newest terminal
                -- turn' as unambiguously its own.
                CREATE UNIQUE INDEX IF NOT EXISTS idx_issue_runs_live
                    ON issue_runs(issue_id) WHERE settled_at IS NULL;
                -- The narrower half of that guard, stated separately because
                -- two rules downstream depend on *it* rather than on the one
                -- above, and would break silently if the one above were ever
                -- widened to allow a card more than one live run:
                --   * `RUN_COST_WINDOW` attributes a cost row by session tree
                --     and claim→settle window, and one session is shared by
                --     every run the same agent makes on a card
                --     (`runs::session_run_to_continue`), so two live runs of
                --     one agent give two overlapping windows over one
                --     transcript and bill the card twice;
                --   * the run waiter matches a terminal turn on session and
                --     input kind alone (`is_our_run`), so those same two runs
                --     settle each other's rows.
                -- Redundant today and deliberately so: it is the constraint
                -- those two rules actually need, and a runtime check could
                -- not replace it — at the write site the index above already
                -- refuses first, so such a check can never fire until the
                -- thing it defends against has already happened.
                CREATE UNIQUE INDEX IF NOT EXISTS idx_issue_runs_live_agent
                    ON issue_runs(issue_id, agent_id) WHERE settled_at IS NULL;
                -- The unfinished slice of a table that only grows: at most
                -- one row per live issue, and every sweep works from it.
                -- The process-start requeue rewrites it whole, `held_runs`
                -- reads it in this order, and `active_runs` narrows it to
                -- one board (re-sorting a handful of rows by issue number,
                -- which is cheaper than a second index to serve).
                CREATE INDEX IF NOT EXISTS idx_issue_runs_unsettled
                    ON issue_runs(created_at) WHERE settled_at IS NULL;
                -- The per-issue execution log, newest attempt first.
                CREATE INDEX IF NOT EXISTS idx_issue_runs_attempt
                    ON issue_runs(issue_id, attempt);
                CREATE INDEX IF NOT EXISTS idx_issue_runs_log
                    ON issue_runs(issue_id, created_at DESC);
                -- The issue timeline: comments and system events in one
                -- stream, because a reader wants them interleaved and a
                -- second table would only have to be merged back.
                CREATE TABLE IF NOT EXISTS issue_events (
                    id         TEXT    PRIMARY KEY,
                    issue_id   TEXT    NOT NULL,
                    project_id TEXT    NOT NULL,
                    number     INTEGER NOT NULL,
                    -- 'user', 'system' or 'agent:<id>' — the three forms
                    -- `IssueActor::to_storage` writes. The read is
                    -- fail-closed (an unrecognised value fails the whole
                    -- timeline), so anything writing this column has to
                    -- spell it the way that enum does.
                    actor      TEXT    NOT NULL,
                    -- Derived from `body`, stored so a filter by kind does
                    -- not have to parse every row's JSON.
                    kind       TEXT    NOT NULL,
                    body       TEXT    NOT NULL,
                    -- UUID minted by a client for an operator comment.
                    -- NULL for every other timeline event.
                    client_msg_id TEXT,
                    -- Client-keyed comments insert 0, then flip to 1 after
                    -- uncancel / mention / wake consequences finish. Other
                    -- event kinds are complete at insertion.
                    comment_consequences_applied INTEGER NOT NULL DEFAULT 1,
                    created_at INTEGER NOT NULL
                );
                -- Reading order for one issue, and the range scan a
                -- follow-up run's brief uses to take only the delta.
                CREATE INDEX IF NOT EXISTS idx_issue_events_timeline
                    ON issue_events(issue_id, created_at);
                -- The project-wide activity feed, derived from this same
                -- table rather than stored a second time.
                CREATE INDEX IF NOT EXISTS idx_issue_events_feed
                    ON issue_events(project_id, created_at DESC);

                CREATE TABLE IF NOT EXISTS event_log (
                    seq INTEGER PRIMARY KEY AUTOINCREMENT,
                    event_id TEXT NOT NULL UNIQUE,
                    scope TEXT NOT NULL CHECK (length(trim(scope)) > 0),
                    producer TEXT NOT NULL CHECK (length(trim(producer)) > 0),
                    dedup_key TEXT NOT NULL CHECK (length(trim(dedup_key)) > 0),
                    kind TEXT NOT NULL CHECK (length(trim(kind)) > 0),
                    schema_version INTEGER NOT NULL CHECK (schema_version > 0),
                    subject_kind TEXT NOT NULL CHECK (length(trim(subject_kind)) > 0),
                    subject_id TEXT NOT NULL CHECK (length(trim(subject_id)) > 0),
                    cause_id TEXT,
                    occurred_at INTEGER NOT NULL,
                    payload TEXT NOT NULL CHECK (json_valid(payload)),
                    UNIQUE (scope, producer, dedup_key)
                );
                CREATE TABLE IF NOT EXISTS event_checkpoints (
                    scope TEXT NOT NULL,
                    consumer TEXT NOT NULL CHECK (length(trim(consumer)) > 0),
                    subscription_version INTEGER NOT NULL CHECK (subscription_version > 0),
                    position INTEGER NOT NULL CHECK (position > 0),
                    PRIMARY KEY (scope, consumer, subscription_version)
                );",
    )
    .map_err(|e| anyhow::anyhow!("failed to initialize sqlite schema: {e}"))?;

    // Keep new columns in both the CREATE statement above and this migration
    // list: fresh databases use the baseline, existing databases use ALTER.
    for migration in ADD_COLUMNS {
        migration.apply(conn)?;
    }
    payload::migrate_text_hashes_to_blob(conn)?;
    drop_retired_schema_objects(conn)?;
    payload::install_refcount_triggers(conn)?;

    // Views, indexes, and triggers are installed after migrations so future
    // entries may add columns that these objects reference. `IF NOT EXISTS`
    // keeps subsequent boots read-only with respect to existing definitions.
    conn.execute_batch(
        "CREATE VIEW IF NOT EXISTS session_messages_read AS
         SELECT sm.session_id,
                sm.ordinal,
                sm.role,
                CASE WHEN sm.content_payload_hash IS NULL
                     THEN sm.content ELSE cp.data END AS content,
                sm.created_at,
                sm.superseded_by,
                sm.source,
                sm.platform_msg_id,
                sm.source_event_id,
                sm.compaction_inserted,
                sm.content_payload_hash
           FROM session_messages sm
           LEFT JOIN content_payloads cp ON cp.hash = sm.content_payload_hash;

         CREATE VIEW IF NOT EXISTS turns_read AS
         SELECT t.id, t.session_id, t.parent_turn_id, t.kind, t.status_kind,
                t.created_at, t.started_at, t.ended_at,
                t.created_subus_ns, t.started_subus_ns, t.ended_subus_ns,
                t.origin, t.status_detail, t.emitted_span_ids,
                CASE WHEN t.result_payload_hash IS NULL
                     THEN t.final_result ELSE result.data END AS final_result,
                t.result_payload_hash,
                CASE WHEN t.data_payload_hash IS NULL
                     THEN t.data ELSE cp.data END AS data,
                t.data_payload_hash
           FROM turns t
           LEFT JOIN content_payloads cp ON cp.hash = t.data_payload_hash
           LEFT JOIN content_payloads result ON result.hash = t.result_payload_hash;

         CREATE VIEW IF NOT EXISTS steps_read AS
         SELECT s.id,
                CASE WHEN s.data_payload_hash IS NULL
                     THEN s.data ELSE cp.data END AS data,
                s.turn_id, s.started_at, s.ended_at, s.data_payload_hash
           FROM steps s
           LEFT JOIN content_payloads cp ON cp.hash = s.data_payload_hash;

         CREATE VIEW IF NOT EXISTS spans_read AS
         SELECT s.id,
                CASE WHEN s.data_payload_hash IS NULL
                     THEN s.data ELSE cp.data END AS data,
                s.step_id, s.started_at, s.ended_at, s.data_payload_hash
           FROM spans s
           LEFT JOIN content_payloads cp ON cp.hash = s.data_payload_hash;

         CREATE VIEW IF NOT EXISTS span_events_read AS
         SELECT e.span_id, e.seq,
                CASE WHEN e.data_payload_hash IS NULL
                     THEN e.data ELSE cp.data END AS data,
                e.data_payload_hash
           FROM span_events e
           LEFT JOIN content_payloads cp ON cp.hash = e.data_payload_hash;

         CREATE VIEW IF NOT EXISTS llm_tool_sets_read AS
         SELECT s.hash,
                CASE WHEN s.data_payload_hash IS NULL
                     THEN s.data ELSE cp.data END AS data,
                s.data_payload_hash
           FROM llm_tool_sets s
           LEFT JOIN content_payloads cp ON cp.hash = s.data_payload_hash;

         CREATE INDEX IF NOT EXISTS idx_event_log_scope
             ON event_log(scope, seq);
         CREATE INDEX IF NOT EXISTS idx_event_log_subject
             ON event_log(scope, subject_kind, subject_id, seq);
         CREATE TRIGGER IF NOT EXISTS event_log_no_update BEFORE UPDATE ON event_log
             BEGIN SELECT RAISE(ABORT, 'event_log is append-only'); END;
         CREATE TRIGGER IF NOT EXISTS event_log_no_delete BEFORE DELETE ON event_log
             BEGIN SELECT RAISE(ABORT, 'event_log is append-only'); END;

         CREATE INDEX IF NOT EXISTS idx_sessions_folder
             ON sessions(folder_id) WHERE folder_id IS NOT NULL;
         -- Serves the boot re-drive's 'completed but not yet delivered' scan.
         CREATE INDEX IF NOT EXISTS idx_cron_executions_awaiting_delivery
             ON cron_executions(completed_at) WHERE notified_at IS NULL;
         -- Serves the tick loop's due scan, which only ever considers live rows.
         CREATE INDEX IF NOT EXISTS idx_cron_jobs_live_due
             ON cron_jobs(status, next_trigger_at) WHERE deleted_at IS NULL;
         CREATE INDEX IF NOT EXISTS idx_cron_jobs_deleted
             ON cron_jobs(deleted_at) WHERE deleted_at IS NOT NULL;
         CREATE UNIQUE INDEX IF NOT EXISTS idx_session_messages_source_event
             ON session_messages(session_id, source_event_id)
             WHERE source_event_id IS NOT NULL;
         CREATE UNIQUE INDEX IF NOT EXISTS idx_issue_events_client_msg
             ON issue_events(issue_id, client_msg_id)
             WHERE client_msg_id IS NOT NULL;
         -- Serves the chat-list base query (channel scope + newest-first).
         CREATE INDEX IF NOT EXISTS idx_sessions_channel_active
             ON sessions(channel, last_active DESC);
         -- A handle is unique within its board and stays reserved after the
         -- agent is removed: reissuing it would silently repoint every
         -- timeline entry that already said '@dev-1'. Hence no
         -- `deleted_at IS NULL` here.
         CREATE UNIQUE INDEX IF NOT EXISTS idx_agent_profiles_handle
             ON agent_profiles(project_id, handle) WHERE project_id IS NOT NULL;
         -- …and unique is only half of it: the pair is also INSERT-only. A
         -- membership is granted when the agent is hired and never moves,
         -- because `issues.assignee`, `issue_runs.agent_id` and every
         -- timeline `actor` resolve through it, and the '@dev-1' already
         -- typed into a comment resolves through nothing else at all.
         --
         -- Stated here rather than left to the store's statements happening
         -- not to name these columns: that is a coincidence, and one future
         -- `UPDATE` ends it. It is also the store's half of a fixed identity
         -- — the display name the handle was derived from is frozen too, and
         -- freezing one without the other only moves the drift. That name is
         -- a line in the agent's own IDENTITY.md, which no column here can
         -- hold, so its rule lives in `baybo_workspace::name`; this is the
         -- half SQL *can* keep.
         CREATE TRIGGER IF NOT EXISTS agent_profiles_team_is_insert_only
             BEFORE UPDATE OF project_id, handle ON agent_profiles
             WHEN NEW.project_id IS NOT OLD.project_id
               OR NEW.handle IS NOT OLD.handle
             BEGIN
                 SELECT RAISE(ABORT, 'an agent''s board and @handle are fixed when it is hired');
             END;
         -- Serves the board's roster read.
         CREATE INDEX IF NOT EXISTS idx_agent_profiles_team
             ON agent_profiles(project_id)
             WHERE project_id IS NOT NULL AND deleted_at IS NULL;
         -- The other half of the budget gate's membership test: every
         -- session whose trigger names the board, which is what brings a
         -- board-bound cron fire — and every subagent of one — inside the
         -- ceiling. Kept after the migration loop so the generated column may
         -- be introduced additively in a future schema revision.
         CREATE INDEX IF NOT EXISTS idx_sessions_project
             ON sessions(project_id) WHERE project_id IS NOT NULL;
         -- Serves the budget gate: one board's run sessions, which the
         -- spend query joins `cost_records` against.
         CREATE INDEX IF NOT EXISTS idx_issue_runs_project_session
             ON issue_runs(project_id, session_id) WHERE session_id IS NOT NULL;
         -- The same rows addressed the other way, for `board_activity`:
         -- it asks every board at once, so it holds no board id to lead
         -- the index above with, and two of its three union arms read
         -- `issue_runs` by session alone. Session-first is the only
         -- ordering that answers that, and carrying `project_id` second
         -- keeps both arms covering.
         CREATE INDEX IF NOT EXISTS idx_issue_runs_session
             ON issue_runs(session_id, project_id) WHERE session_id IS NOT NULL;
         -- Serves the stage barrier and the card's progress ring: one
         -- parent's children, in stage order.
         -- One LIVE card per key per board. The card leaves the index when
         -- it is finished or cancelled, which is the whole design: this
         -- month's build failure gets a fresh card, and this month's does
         -- not get thirty.
         CREATE UNIQUE INDEX IF NOT EXISTS idx_issues_source_key
             ON issues(project_id, source_key)
             WHERE source_key IS NOT NULL AND cancelled_at IS NULL AND status <> 'done';
         CREATE INDEX IF NOT EXISTS idx_issues_children
             ON issues(parent_issue_id, stage, position)
             WHERE parent_issue_id IS NOT NULL;",
    )
    .map_err(|e| anyhow::anyhow!("failed to create schema indexes and triggers: {e}"))?;

    search::rebuild_if_stale(conn)
        .map_err(|e| anyhow::anyhow!("search index rebuild failed: {e}"))?;

    Ok(())
}

const RETIRED_INDEXES: &[&str] = &[
    // Redundant leftmost prefix of `idx_cost_user_ts(user_id, timestamp)`.
    "idx_cost_user_id",
    // Superseded by partial index `idx_cron_jobs_live_due` (`WHERE deleted_at IS NULL`).
    "idx_cron_jobs_due",
    // Pre-baseline leftovers still present on older deployments.
    "idx_span_events_kind",
    "idx_cron_executions_triggered_at",
    "idx_cron_executions_user_id",
    "idx_cron_jobs_user_id",
    "idx_skill_risk_jobs_status",
];

const RETIRED_TABLES: &[&str] = &[
    "content_payload_meta",
    "job_transitions",
    "session_summaries",
];

fn drop_retired_schema_objects(conn: &rusqlite::Connection) -> anyhow::Result<()> {
    for index in RETIRED_INDEXES {
        conn.execute(&format!("DROP INDEX IF EXISTS {index}"), [])
            .map_err(|e| anyhow::anyhow!("failed to drop retired index {index}: {e}"))?;
    }
    for table in RETIRED_TABLES {
        conn.execute(&format!("DROP TABLE IF EXISTS {table}"), [])
            .map_err(|e| anyhow::anyhow!("failed to drop retired table {table}: {e}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// [`open_connection`] is the only thing standing between the pool and
    /// sqlite's defaults, and a PRAGMA that silently fails to apply looks
    /// exactly like one that applied — the query still runs, just with the old
    /// setting. Assert the connection's actual state rather than trusting that
    /// the pragmas ran.
    #[tokio::test]
    async fn every_connection_gets_the_pragmas() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pool = SqlitePool::open(dir.path().join("t.db"))
            .await
            .expect("open");

        // Ask enough connections to cover the pool: a hook that fires only for
        // the first one would pass a single-connection check.
        for _ in 0..POOL_SIZE * 2 {
            let (page_size, journal_mode, busy_timeout, synchronous, journal_size_limit) = pool
                .interact("test.pragmas", |conn| {
                    Ok((
                        conn.query_row("PRAGMA page_size", [], |r| r.get::<_, i64>(0))?,
                        conn.query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))?,
                        conn.query_row("PRAGMA busy_timeout", [], |r| r.get::<_, i64>(0))?,
                        conn.query_row("PRAGMA synchronous", [], |r| r.get::<_, i64>(0))?,
                        conn.query_row("PRAGMA journal_size_limit", [], |r| r.get::<_, i64>(0))?,
                    ))
                })
                .await
                .expect("read pragmas");
            assert_eq!(page_size, DB_PAGE_SIZE);
            assert_eq!(journal_mode, "wal");
            assert_eq!(busy_timeout, BUSY_TIMEOUT.as_millis() as i64);
            assert_eq!(synchronous, 1, "NORMAL");
            assert_eq!(journal_size_limit, WAL_SIZE_LIMIT);
        }
    }

    /// A shared-cache in-memory database exists only while some connection to
    /// it is open. The pool must therefore keep one alive between calls —
    /// otherwise the schema would silently vanish and the next call would open
    /// a fresh, empty database.
    #[tokio::test]
    async fn in_memory_database_survives_between_checkouts() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .expect("open");
        pool.interact_write("test.write", |conn| {
            conn.execute(
                "INSERT INTO secrets (name, encrypted_value) VALUES ('k', x'01')",
                [],
            )?;
            Ok(())
        })
        .await
        .expect("write");

        let n: i64 = pool
            .interact("test.read", |conn| {
                Ok(conn.query_row("SELECT count(*) FROM secrets", [], |r| r.get(0))?)
            })
            .await
            .expect("read");
        assert_eq!(n, 1, "the in-memory database outlived the first checkout");
    }

    /// The shared cache the in-memory pool relies on locks at *table* level and
    /// signals contention with `SQLITE_LOCKED`, which `busy_timeout` does not
    /// wait out. Every unit test in the crate runs on this pool, so if
    /// concurrent writers could trip that, the whole suite would flake. Prove
    /// they don't.
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn in_memory_pool_tolerates_concurrent_writers() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .expect("open");
        let mut tasks = Vec::new();
        for w in 0..8 {
            let pool = pool.clone();
            tasks.push(tokio::spawn(async move {
                for i in 0..25 {
                    let name = format!("k{w}-{i}");
                    pool.interact_write("test.concurrent_write", move |conn| {
                        conn.execute(
                            "INSERT INTO secrets (name, encrypted_value) VALUES (?1, x'01')",
                            rusqlite::params![name],
                        )?;
                        Ok(())
                    })
                    .await
                    .expect("concurrent insert");
                }
            }));
        }
        for t in tasks {
            t.await.expect("writer panicked");
        }

        let n: i64 = pool
            .interact("test.count", |conn| {
                Ok(conn.query_row("SELECT count(*) FROM secrets", [], |r| r.get(0))?)
            })
            .await
            .expect("count");
        assert_eq!(n, 200, "no writer was silently dropped");
    }

    /// `interact_write` re-runs its closure on a `SQLITE_BUSY`, and in
    /// autocommit mode each statement commits on its own — so a closure with
    /// two bare writes can land the first, fail BUSY on the second, and
    /// double-apply the first on the retry. Every write closure must therefore
    /// issue at most one mutating statement or wrap them in one transaction.
    ///
    /// Checked against the source because the rule is about a shape the type
    /// system cannot express, and the failure is silent: it needs cross-process
    /// contention to show up at all, and then it corrupts rather than errors.
    #[test]
    fn write_closures_are_retry_safe() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/sqlite");
        let mut offenders = Vec::new();

        for entry in std::fs::read_dir(&dir).expect("sqlite module dir") {
            let path = entry.expect("dir entry").path();
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let source = std::fs::read_to_string(&path).expect("read source");
            // Inline `mod tests` hand-writes throwaway schema surgery that no
            // retry ever sees; the rule is about the production write surface.
            let production = source.split("#[cfg(test)]").next().unwrap_or(&source);
            let lines: Vec<&str> = production.lines().collect();

            for (i, line) in lines.iter().enumerate() {
                let Some(col) = line.find(".interact_write(") else {
                    continue;
                };
                // Closure body: down to the first line no deeper than the call
                // that closes it.
                let mut body = String::new();
                for next in &lines[i + 1..] {
                    let indent = next.len() - next.trim_start().len();
                    if !next.trim().is_empty() && indent <= col && next.contains("})") {
                        break;
                    }
                    body.push_str(next);
                    body.push('\n');
                }
                if body.contains(".transaction") || body.contains("tx.") {
                    continue;
                }
                let writes = body.matches(".execute").count();
                if writes > 1 {
                    offenders.push(format!(
                        "{}:{} — {writes} bare mutating statements, no transaction",
                        path.file_name().and_then(|n| n.to_str()).unwrap_or("?"),
                        i + 1
                    ));
                }
            }
        }

        assert!(
            offenders.is_empty(),
            "retry-unsafe write closures (wrap them in one transaction): {offenders:#?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn write_checkouts_are_serialized_before_entering_sqlite() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .expect("open");
        let start = Arc::new(tokio::sync::Barrier::new(9));
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let mut tasks = Vec::new();

        for writer_id in 0..8 {
            let pool = pool.clone();
            let start = start.clone();
            let active = active.clone();
            let peak = peak.clone();
            tasks.push(tokio::spawn(async move {
                start.wait().await;
                pool.interact_write("test.writer_queue", move |conn| {
                    let now_active = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now_active, Ordering::SeqCst);
                    for _ in 0..1_000 {
                        std::thread::yield_now();
                    }
                    conn.execute(
                        "INSERT INTO secrets (name, encrypted_value) VALUES (?1, x'01')",
                        rusqlite::params![format!("writer-{writer_id}")],
                    )?;
                    active.fetch_sub(1, Ordering::SeqCst);
                    Ok(())
                })
                .await
                .expect("queued write");
            }));
        }

        start.wait().await;
        for task in tasks {
            task.await.expect("writer task");
        }

        assert_eq!(
            peak.load(Ordering::SeqCst),
            1,
            "only one write closure may enter SQLite at a time"
        );
    }

    #[tokio::test]
    async fn read_checkout_rejects_writes_and_resets_the_connection() {
        let tmpdir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::open(tmpdir.path().join("test.db"))
            .await
            .expect("open");

        let error = pool
            .interact("test.misclassified_write", |conn| {
                conn.execute(
                    "INSERT INTO secrets (name, encrypted_value) VALUES ('wrong-gate', x'01')",
                    [],
                )?;
                Ok(())
            })
            .await
            .expect_err("read checkout must reject a write");
        assert!(
            error.to_string().contains("readonly"),
            "sqlite should identify the query-only refusal: {error}"
        );

        pool.interact_write("test.write_after_read_refusal", |conn| {
            conn.execute(
                "INSERT INTO secrets (name, encrypted_value) VALUES ('right-gate', x'01')",
                [],
            )?;
            Ok(())
        })
        .await
        .expect("query_only must be reset before the connection is returned");
    }

    /// An open pool must already hold every connection, leaving none to open
    /// lazily later.
    ///
    /// `already_there` is asked of the extended code, so this pins what
    /// sqlite actually reports — every claim in its doc comment is
    /// measurable, and a rusqlite bump that changed any of them would
    /// otherwise turn a refusal into an internal error, or the reverse.
    #[tokio::test]
    async fn already_there_separates_a_duplicate_row_from_every_other_failure() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pool = SqlitePool::open(dir.path().join("t.db"))
            .await
            .expect("open");

        let verdicts = pool
            .interact_write("test.classify", |conn| {
                conn.execute_batch(
                    "CREATE TABLE t (id TEXT PRIMARY KEY, uniq TEXT UNIQUE, needed TEXT NOT NULL,                      checked INTEGER CHECK (checked > 0));
                     INSERT INTO t VALUES ('a', 'a', 'x', 1);",
                )?;
                let classify = |sql: &str| {
                    let e = conn.execute(sql, []).expect_err("the statement must fail");
                    (already_there(&e), e.to_string())
                };
                Ok(vec![
                    // Both uniqueness codes, and the reason the PK arm is
                    // needed: its message says UNIQUE while its code does not.
                    classify("INSERT INTO t VALUES ('a', 'b', 'x', 1)"),
                    classify("INSERT INTO t VALUES ('b', 'a', 'x', 1)"),
                    // A constraint, but not a row that was already there.
                    classify("INSERT INTO t (id, uniq, checked) VALUES ('c', 'c', 1)"),
                    classify("INSERT INTO t VALUES ('d', 'd', 'x', 0)"),
                    // Not a constraint at all.
                    classify("INSERT INTO t (nope) VALUES ('e')"),
                ])
            })
            .await
            .expect("classify");

        let (duplicate_pk, duplicate_unique, not_null, check, no_column) = (
            &verdicts[0],
            &verdicts[1],
            &verdicts[2],
            &verdicts[3],
            &verdicts[4],
        );

        assert!(
            duplicate_pk.0,
            "a duplicate primary key is a row already there: {duplicate_pk:?}"
        );
        assert!(
            duplicate_pk.1.contains("UNIQUE"),
            "and it says UNIQUE in its message while reporting the PRIMARYKEY code — which is              why matching on the UNIQUE code alone would misfile it: {duplicate_pk:?}"
        );
        assert!(
            duplicate_unique.0,
            "so is a duplicate unique index: {duplicate_unique:?}"
        );

        assert!(
            !not_null.0,
            "a missing NOT NULL column is a broken statement: {not_null:?}"
        );
        assert!(!check.0, "so is a failed CHECK: {check:?}");
        assert!(
            !no_column.0,
            "and a column that does not exist: {no_column:?}"
        );
    }

    /// The narrow guard the cost window and the run waiter actually depend
    /// on is enforced, and is not the same constraint as the card's slot.
    ///
    /// `idx_issue_runs_live` is what stops a *card* holding two live runs;
    /// `idx_issue_runs_live_agent` is what stops one *agent* holding two on
    /// one card. The second is what makes `RUN_COST_WINDOW` and `is_our_run`
    /// unambiguous — both key on the session, and one session is shared by
    /// every run an agent makes on a card (`runs::session_run_to_continue`),
    /// so two live runs of one agent would double-bill the card and settle
    /// each other's rows.
    ///
    /// The wide index subsumes the narrow one today, so the narrow one can
    /// only be *observed* with the wide one out of the way — which is also
    /// exactly the future it is written down for. Dropping it here is the
    /// test standing in for that change: widen the card's slot and this must
    /// still refuse. A runtime check could not stand in for it, because it
    /// could never fire while the wider index refuses first.
    #[tokio::test]
    async fn one_agent_may_hold_only_one_live_run_on_a_card() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pool = SqlitePool::open(dir.path().join("t.db"))
            .await
            .expect("open");
        pool.interact_write("test.init_db", init_db)
            .await
            .expect("schema");

        async fn run(
            pool: &SqlitePool,
            id: &'static str,
            agent: &'static str,
            settled: Option<i64>,
        ) -> Result<usize, StorageError> {
            pool.interact_write("test.insert_run", move |conn| {
                Ok(conn.execute(
                    "INSERT INTO issue_runs (id, issue_id, project_id, number, agent_id, \
                     trigger, status, attempt, created_at, settled_at) \
                     VALUES (?1, 'i-1', 'p-1', 1, ?2, 'comment', 'queued', 1, 1, ?3)",
                    rusqlite::params![id, agent, settled],
                )?)
            })
            .await
        }

        // As shipped, the card's own slot is what refuses — whoever asks.
        run(&pool, "run-1", "agent-1", None).await.expect("first");
        run(&pool, "run-2", "agent-2", None)
            .await
            .expect_err("one card, one live run");

        // Now widen the card's slot, which is the change this index exists
        // to survive, and the per-agent guard must still hold.
        pool.interact_write("test.widen", |conn| {
            Ok(conn.execute_batch("DROP INDEX idx_issue_runs_live;")?)
        })
        .await
        .expect("drop the wide index");

        run(&pool, "run-3", "agent-2", None)
            .await
            .expect("a second agent may now hold a run on the card");
        run(&pool, "run-4", "agent-1", None)
            .await
            .expect_err("but one agent still may not hold two on it");
        // Settled rows sit outside the partial index entirely, so a card's
        // history stays unbounded: the guard is on what is *unfinished*.
        run(&pool, "run-5", "agent-1", Some(2))
            .await
            .expect("a settled row is not in the index at all");
    }

    /// The one path that opens a connection after `build` — the replacement
    /// branch in [`PoolInner::take`] — exists solely to recover from a
    /// panicking closure, and must stay unreached in ordinary service.
    /// Asserting the idle count is what pins that down: a pool that filled
    /// itself on demand would pass every other test in this file.
    #[tokio::test]
    async fn open_leaves_no_connection_to_be_created_later() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pool = SqlitePool::open(dir.path().join("t.db"))
            .await
            .expect("open");
        assert_eq!(
            pool.inner.idle.lock().len(),
            POOL_SIZE,
            "every connection must be open before the pool is handed out",
        );
        assert_eq!(
            pool.inner.permits.available_permits(),
            POOL_SIZE,
            "and all of them idle"
        );
    }

    /// A panicking closure takes its connection down with it — the handle may be
    /// mid-statement, so it is dropped rather than returned. What must not go
    /// with it is the *permit*: leak one per panic and the pool silently loses a
    /// slot each time, until the ninth caller waits on a semaphore that will
    /// never be posted. The concurrent burst below is the assertion — it can
    /// only finish if all [`POOL_SIZE`] slots came back.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_panicking_closure_costs_the_pool_no_capacity() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pool = SqlitePool::open(dir.path().join("t.db"))
            .await
            .expect("open");

        // One more than the pool holds, so the last one is served by a
        // replacement connection rather than an original.
        for _ in 0..POOL_SIZE + 1 {
            let err = pool
                .interact("test.panic", |_| -> anyhow::Result<()> {
                    panic!("closure blew up")
                })
                .await
                .expect_err("a panicking closure must surface as an error, not a value");
            assert!(
                err.to_string().contains("test.panic"),
                "the error should name the call site, got {err}"
            );
        }

        let mut tasks = Vec::new();
        for w in 0..POOL_SIZE {
            let pool = pool.clone();
            tasks.push(tokio::spawn(async move {
                let name = format!("k{w}");
                pool.interact_write("test.after_panic", move |conn| {
                    conn.execute(
                        "INSERT INTO secrets (name, encrypted_value) VALUES (?1, x'01')",
                        rusqlite::params![name],
                    )?;
                    Ok(())
                })
                .await
                .expect("the pool still serves every slot after a panic");
            }));
        }
        for t in tasks {
            t.await.expect("writer panicked");
        }

        assert!(
            pool.inner.idle.lock().len() <= POOL_SIZE,
            "replacements must not grow the pool past its capacity"
        );
    }

    /// The mode is load-bearing rather than hygiene — other crates' threat
    /// models argue from "another UID can't read this file". Asserted on the
    /// sidecars too: they carry the same rows and sqlite creates them itself.
    #[tokio::test]
    async fn open_leaves_database_and_sidecars_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("t.db");
        let pool = SqlitePool::open(&path).await.expect("open");
        // Force a WAL write so the sidecars exist for the assertion below.
        pool.interact_write("test.write", |conn| {
            Ok(conn.execute(
                "INSERT INTO secrets (name, encrypted_value) VALUES ('k', x'00')",
                [],
            )?)
        })
        .await
        .expect("write");

        for suffix in ["", "-wal", "-shm"] {
            let target = dir.path().join(format!("t.db{suffix}"));
            let mode = std::fs::metadata(&target)
                .unwrap_or_else(|e| panic!("stat {}: {e}", target.display()))
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(
                mode,
                DB_FILE_MODE,
                "{} must be owner-only, got {mode:o}",
                target.display()
            );
        }
    }

    /// Databases created before this rule existed are world-readable on disk,
    /// so reopening has to re-tighten rather than only setting the mode at
    /// creation.
    #[tokio::test]
    async fn open_tightens_a_preexisting_world_readable_database() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("legacy.db");
        SqlitePool::open(&path).await.expect("first open");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("loosen");

        SqlitePool::open(&path).await.expect("reopen");

        let mode = std::fs::metadata(&path).expect("stat").permissions().mode() & 0o777;
        assert_eq!(mode, DB_FILE_MODE, "reopen must re-tighten, got {mode:o}");
    }

    /// `init_db` runs on every open, so each migration is attempted many times
    /// over a database's life. Both halves — add when missing, skip when
    /// present — have to hold.
    #[tokio::test]
    async fn add_column_migration_adds_once_then_becomes_a_noop() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pool = SqlitePool::open(dir.path().join("m.db"))
            .await
            .expect("open");

        let migration = AddColumn {
            table: "legacy",
            column: "added_later",
            definition: "TEXT NOT NULL DEFAULT 'seed'",
        };

        pool.interact_write("test.migrate", move |conn| {
            conn.execute("CREATE TABLE legacy (id INTEGER PRIMARY KEY)", [])?;
            conn.execute("INSERT INTO legacy (id) VALUES (1)", [])?;

            migration.apply(conn).expect("first apply adds the column");
            migration.apply(conn).expect("second apply is a no-op");
            migration.apply(conn).expect("and stays one");

            // The pre-existing row picked up the default rather than being lost.
            let seeded: String =
                conn.query_row("SELECT added_later FROM legacy WHERE id = 1", [], |r| {
                    r.get(0)
                })?;
            assert_eq!(seeded, "seed");

            // Exactly one column was added, not one per apply.
            let count: i64 = conn.query_row(
                "SELECT count(*) FROM pragma_table_info('legacy') WHERE name = 'added_later'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(count, 1, "column added more than once");
            Ok(())
        })
        .await
        .expect("migration interact");
    }
    /// A migration naming a missing table is a programming error in
    /// [`ADD_COLUMNS`], not a benign already-applied case, and must surface as
    /// one.
    #[tokio::test]
    async fn add_column_migration_surfaces_a_missing_table() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pool = SqlitePool::open(dir.path().join("m.db"))
            .await
            .expect("open");

        let migration = AddColumn {
            table: "no_such_table",
            column: "whatever",
            definition: "TEXT",
        };

        let err = pool
            .interact_write("test.migrate", move |conn| {
                migration
                    .apply(conn)
                    .map_err(|e| StorageError::Storage(e.to_string()))?;
                Ok(())
            })
            .await
            .expect_err("missing table must not be swallowed");
        assert!(
            err.to_string().contains("no_such_table"),
            "error should name the table, got {err}"
        );
    }

    /// Guards against a fallback that also compares the presented token against
    /// the stored value directly — that would re-admit the replayable
    /// credential hashing removed.
    #[tokio::test]
    async fn a_plaintext_device_token_row_does_not_authenticate() {
        use baybo_store::device::DeviceStore;

        let dir = tempfile::tempdir().expect("tempdir");
        let pool = SqlitePool::open(dir.path().join("legacy-device.db"))
            .await
            .expect("open");

        let plaintext = "b7f3c1d9e2a48605f1c3d7b9e0a2f4c68d1b3e5a7c9f0b2d4e6a8c0f2b4d6e81";
        let seed = plaintext.to_string();
        pool.interact_write("test.seed", move |conn| {
            conn.execute(
                "INSERT INTO devices
                   (device_id, device_pubkey, auth_token, status, created_at, approved_at)
                 VALUES ('dev-legacy', x'00', ?1, 'approved', 1, 1)",
                rusqlite::params![seed],
            )?;
            Ok(())
        })
        .await
        .expect("seed legacy row");

        let store = device::SqliteDeviceStore::new(pool);
        assert!(
            store
                .lookup_approved_by_auth_token(plaintext)
                .await
                .expect("lookup")
                .is_none(),
            "a plaintext token column must not authenticate its own value"
        );
    }

    /// Two pools over two files must not see each other's data, or tests
    /// running in parallel would interfere.
    #[tokio::test]
    async fn separate_databases_are_isolated_from_each_other() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let a = SqlitePool::open(dir_a.path().join("test.db"))
            .await
            .expect("open a");
        let b = SqlitePool::open(dir_b.path().join("test.db"))
            .await
            .expect("open b");
        a.interact_write("test.write", |conn| {
            conn.execute(
                "INSERT INTO secrets (name, encrypted_value) VALUES ('k', x'01')",
                [],
            )?;
            Ok(())
        })
        .await
        .expect("write");

        let n: i64 = b
            .interact("test.read", |conn| {
                Ok(conn.query_row("SELECT count(*) FROM secrets", [], |r| r.get(0))?)
            })
            .await
            .expect("read");
        assert_eq!(n, 0, "pools must not share an in-memory database");
    }

    fn legacy_zstd_entry(body: &str) -> (String, i64, Vec<u8>) {
        use sha2::{Digest, Sha256};

        let compressed = zstd::bulk::compress(body.as_bytes(), 3).expect("compress fixture");
        let hex_digest = hex::encode(Sha256::digest(body.as_bytes()));
        (
            format!("sha256:{hex_digest}"),
            body.len() as i64,
            compressed,
        )
    }

    #[tokio::test]
    async fn legacy_4k_text_hash_database_migrates_to_16k_blob_hashes_and_drops_retired_objects() {
        use baybo_model::{
            ChatMessage, ContentBlock, SessionId, SpanId, StepId, ToolSetHash, TurnId,
        };
        use baybo_store::{
            session::SessionStore,
            trace::{SpanRow, TraceStore},
            turn::TurnStore,
        };

        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("legacy.db");

        let msg_text = "compressed transcript message ".repeat(120);
        let msg = ChatMessage::user(vec![ContentBlock::Text(msg_text)]);
        let msg_json = serde_json::to_string(&msg.content).expect("serialize message");

        let turn_id = TurnId::new();
        let input_json = serde_json::json!({
            "content": [ContentBlock::Text("turn body ".repeat(300))]
        })
        .to_string();

        let step_id = StepId::new();
        let step_json = serde_json::json!({
            "id": step_id.to_string(),
            "turn_id": turn_id.to_string(),
            "started_at": "2026-08-01T00:00:00Z",
            "ended_at": "2026-08-01T00:00:01Z",
            "detail": "step body ".repeat(300),
        })
        .to_string();
        let step_proj = serde_json::json!({
            "turn_id": turn_id.to_string(),
            "started_at": "2026-08-01T00:00:00Z",
            "ended_at": "2026-08-01T00:00:01Z",
        })
        .to_string();

        let span_id = SpanId::new();
        let span_json = serde_json::json!({
            "id": span_id.to_string(),
            "step_id": step_id.to_string(),
            "started_at": "2026-08-01T00:00:00Z",
            "ended_at": "2026-08-01T00:00:01Z",
            "detail": "span body ".repeat(300),
        })
        .to_string();
        let span_proj = serde_json::json!({
            "step_id": step_id.to_string(),
            "started_at": "2026-08-01T00:00:00Z",
            "ended_at": "2026-08-01T00:00:01Z",
        })
        .to_string();

        let event_json = serde_json::json!({
            "event": "tool output ".repeat(300),
        })
        .to_string();

        let tool_set_hash = ToolSetHash::from_digest(&[0x42; 32]);
        let tool_set_json = serde_json::json!({
            "tools": "schema ".repeat(400),
        })
        .to_string();

        {
            let mut conn = rusqlite::Connection::open(&db_path).expect("open raw");
            conn.pragma_update(None, "page_size", 4096_i64)
                .expect("4k page_size");
            conn.pragma_update(None, "journal_mode", "WAL")
                .expect("wal");
            init_db(&mut conn).expect("seed current baseline tables");

            // Downgrade `content_payloads`, owner columns, views, triggers, and
            // retired objects back to the exact pre-change 4 KiB TEXT-hash shape.
            conn.execute_batch(
                r#"DROP VIEW IF EXISTS session_messages_read;
                   DROP VIEW IF EXISTS turns_read;
                   DROP VIEW IF EXISTS steps_read;
                   DROP VIEW IF EXISTS spans_read;
                   DROP VIEW IF EXISTS span_events_read;
                   DROP VIEW IF EXISTS llm_tool_sets_read;
                   DROP TABLE content_payloads;
                   CREATE TABLE content_payloads (
                       hash          TEXT PRIMARY KEY,
                       codec         TEXT NOT NULL CHECK (codec = 'zstd'),
                       original_size INTEGER NOT NULL,
                       data          BLOB NOT NULL,
                       ref_count     INTEGER NOT NULL DEFAULT 0 CHECK (ref_count >= 0)
                   );
                   CREATE TABLE content_payload_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                   INSERT INTO content_payload_meta VALUES ('refcounts-v1', 'complete');
                   CREATE TABLE job_transitions (id INTEGER PRIMARY KEY, job_id TEXT NOT NULL, data TEXT NOT NULL);
                   CREATE INDEX idx_job_transitions_job_id ON job_transitions(job_id);
                   CREATE TABLE session_summaries (session_id TEXT PRIMARY KEY);
                   CREATE INDEX idx_cost_user_id ON cost_records(user_id);
                   CREATE INDEX idx_cron_jobs_due ON cron_jobs(status, next_trigger_at);
                   CREATE INDEX idx_span_events_kind ON span_events(seq);
                   CREATE INDEX idx_cron_executions_triggered_at ON cron_executions(triggered_at);
                   CREATE INDEX idx_cron_executions_user_id ON cron_executions(user_id);
                   CREATE INDEX idx_cron_jobs_user_id ON cron_jobs(user_id);
                   CREATE INDEX idx_skill_risk_jobs_status ON skill_risk_assessment_jobs(status);"#,
            )
            .expect("downgrade to legacy payload schema");
            payload::install_refcount_triggers(&conn).expect("legacy triggers");

            let (msg_h, msg_sz, msg_z) = legacy_zstd_entry(&msg_json);
            let (turn_h, turn_sz, turn_z) = legacy_zstd_entry(&input_json);
            let (step_h, step_sz, step_z) = legacy_zstd_entry(&step_json);
            let (span_h, span_sz, span_z) = legacy_zstd_entry(&span_json);
            let (ev_h, ev_sz, ev_z) = legacy_zstd_entry(&event_json);
            let (ts_h, ts_sz, ts_z) = legacy_zstd_entry(&tool_set_json);
            let (orphan_h, orphan_sz, orphan_z) =
                legacy_zstd_entry(&"unreferenced payload ".repeat(150));

            for (h, sz, z) in [
                (&msg_h, msg_sz, &msg_z),
                (&turn_h, turn_sz, &turn_z),
                (&step_h, step_sz, &step_z),
                (&span_h, span_sz, &span_z),
                (&ev_h, ev_sz, &ev_z),
                (&ts_h, ts_sz, &ts_z),
                (&orphan_h, orphan_sz, &orphan_z),
            ] {
                conn.execute(
                    "INSERT INTO content_payloads (hash, codec, original_size, data) \
                     VALUES (?1, 'zstd', ?2, ?3)",
                    rusqlite::params![h, sz, z],
                )
                .expect("insert legacy payload");
            }

            // Two deduplicated transcript rows + one inline row.
            conn.execute(
                r#"INSERT INTO session_messages
                   (session_id, ordinal, role, content, created_at, source, content_payload_hash)
                   VALUES ('s-legacy', 0, 'user', '[]', 1, 'user', ?1),
                          ('s-legacy', 1, 'user', '[]', 2, 'user', ?1),
                          ('s-legacy', 2, 'assistant', '[{"Text":"short"}]', 3, 'agent', NULL)"#,
                rusqlite::params![msg_h],
            )
            .expect("insert legacy messages");
            conn.execute(
                "INSERT INTO turns \
                 (id, session_id, origin, kind, status_kind, created_at, data, data_payload_hash) \
                 VALUES (?1, 's-legacy', 'user', 'user_chat', 'pending', 1, '{}', ?2)",
                rusqlite::params![turn_id.to_string(), turn_h],
            )
            .expect("insert turn with a text payload hash");
            conn.execute(
                "INSERT INTO steps (id, data, data_payload_hash) VALUES (?1, ?2, ?3)",
                rusqlite::params![step_id.to_string(), step_proj, step_h],
            )
            .expect("insert legacy step");
            conn.execute(
                "INSERT INTO spans (id, data, data_payload_hash) VALUES (?1, ?2, ?3)",
                rusqlite::params![span_id.to_string(), span_proj, span_h],
            )
            .expect("insert legacy span");
            conn.execute(
                "INSERT INTO span_events (span_id, seq, data, data_payload_hash) \
                 VALUES (?1, 0, '{}', ?2)",
                rusqlite::params![span_id.to_string(), ev_h],
            )
            .expect("insert legacy span_event");
            conn.execute(
                "INSERT INTO llm_tool_sets (hash, data, data_payload_hash) VALUES (?1, '{}', ?2)",
                rusqlite::params![tool_set_hash.to_string(), ts_h],
            )
            .expect("insert legacy tool_set");

            let ps: i64 = conn
                .query_row("PRAGMA page_size", [], |r| r.get(0))
                .expect("pre page_size");
            assert_eq!(ps, 4096);
        }

        let pool = SqlitePool::open(&db_path).await.expect("open and migrate");

        pool.interact("test.verify_migrated_physical_layout", |conn| {
            let page_size: i64 = conn.query_row("PRAGMA page_size", [], |r| r.get(0))?;
            let journal_mode: String =
                conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
            assert_eq!(page_size, DB_PAGE_SIZE);
            assert_eq!(journal_mode, "wal");
            assert!(
                !has_column(conn, "content_payloads", "codec")?,
                "codec column must be removed by binary payload migration"
            );

            let (total_payloads, non_blob_32, total_refs): (i64, i64, i64) = conn.query_row(
                "SELECT COUNT(*), \
                        COALESCE(SUM(CASE WHEN typeof(hash) != 'blob' OR length(hash) != 32 THEN 1 ELSE 0 END), 0), \
                        COALESCE(SUM(ref_count), 0) \
                   FROM content_payloads",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            // 6 live payloads survived (the ref_count=0 orphan was pruned); 7 total refs (msg_h has 2).
            assert_eq!((total_payloads, non_blob_32, total_refs), (6, 0, 7));

            for (table, col) in [
                ("session_messages", "content_payload_hash"),
                ("turns", "data_payload_hash"),
                ("steps", "data_payload_hash"),
                ("spans", "data_payload_hash"),
                ("span_events", "data_payload_hash"),
                ("llm_tool_sets", "data_payload_hash"),
            ] {
                let remaining_text: i64 = conn.query_row(
                    &format!(
                        "SELECT COUNT(*) FROM {table} \
                          WHERE {col} IS NOT NULL AND (typeof({col}) != 'blob' OR length({col}) != 32)"
                    ),
                    [],
                    |r| r.get(0),
                )?;
                assert_eq!(remaining_text, 0, "{table}.{col} still holds non-32B hash");
            }

            for retired in RETIRED_INDEXES.iter().chain(RETIRED_TABLES.iter()) {
                let exists: bool = conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = ?1)",
                    [retired],
                    |r| r.get(0),
                )?;
                assert!(!exists, "retired schema object {retired} should be dropped");
            }
            Ok(())
        })
        .await
        .expect("verify physical layout");

        // All six owner domains decompress cleanly through their store impls.
        let sessions = SqliteSessionStore::new(pool.clone());
        let active = sessions
            .load_active_session_messages(&SessionId::from("s-legacy"))
            .await
            .expect("load migrated messages");
        assert_eq!(active.len(), 3);
        assert_eq!(active[0], msg);
        assert_eq!(active[1], msg);
        assert_eq!(
            active[2],
            ChatMessage::assistant(vec![ContentBlock::Text("short".into())])
        );

        let turns = SqliteTurnStore::new(pool.clone());
        let row = turns.get(&turn_id).await.unwrap().unwrap();
        assert_eq!(row.input, input_json);

        let traces = SqliteTraceStore::new(pool.clone());
        assert_eq!(
            traces
                .load_step(&step_id)
                .await
                .expect("load step")
                .expect("step exists")
                .data,
            step_json
        );
        assert_eq!(
            traces
                .load_span(&span_id)
                .await
                .expect("load span")
                .expect("span exists")
                .data,
            span_json
        );
        assert_eq!(
            traces
                .list_span_events(&span_id)
                .await
                .expect("load span events")[0]
                .data,
            event_json
        );
        assert_eq!(
            traces
                .load_tool_set(&tool_set_hash)
                .await
                .expect("load tool set")
                .expect("tool set exists")
                .data,
            tool_set_json
        );

        // Updating a migrated payload-backed row to a small inline JSON body
        // fires the reinstalled trigger against the 32-byte BLOB hash and
        // deletes the unreferenced payload row.
        traces
            .save_span(&SpanRow {
                id: span_id,
                data: span_proj,
            })
            .await
            .expect("replace span with inline body");
        let (remaining_payloads, remaining_refs): (i64, i64) = pool
            .interact("test.verify_trigger_after_migration", |conn| {
                Ok(conn.query_row(
                    "SELECT COUNT(*), COALESCE(SUM(ref_count), 0) FROM content_payloads",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?)
            })
            .await
            .expect("read payload counts");
        assert_eq!((remaining_payloads, remaining_refs), (5, 6));

        drop(traces);
        drop(turns);
        drop(sessions);
        drop(pool);

        // Reopening an already-migrated 16 KiB database is an idempotent no-op.
        let reopened = SqlitePool::open(&db_path).await.expect("reopen migrated");
        let count: i64 = reopened
            .interact("test.reopen_count", |conn| {
                Ok(conn.query_row("SELECT COUNT(*) FROM content_payloads", [], |r| r.get(0))?)
            })
            .await
            .expect("count after reopen");
        assert_eq!(count, 5);
    }

    #[tokio::test]
    async fn page_size_repack_skips_without_blocking_when_another_handle_holds_wal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("shared.db");

        let peer = rusqlite::Connection::open(&db_path).expect("open peer");
        peer.pragma_update(None, "page_size", 4096_i64)
            .expect("4k page_size");
        peer.pragma_update(None, "journal_mode", "WAL")
            .expect("wal");
        peer.execute_batch(
            "CREATE TABLE peer_marker (x INTEGER); INSERT INTO peer_marker VALUES (1);",
        )
        .expect("seed peer");
        let _: i64 = peer
            .query_row("SELECT x FROM peer_marker", [], |r| r.get(0))
            .expect("attach peer to wal shm");

        let start = std::time::Instant::now();
        let pool = SqlitePool::open(&db_path)
            .await
            .expect("open alongside peer");
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "shared open must skip repack immediately rather than waiting out BUSY_TIMEOUT"
        );
        let shared_ps: i64 = pool
            .interact("test.shared_ps", |conn| {
                Ok(conn.query_row("PRAGMA page_size", [], |r| r.get(0))?)
            })
            .await
            .expect("read shared page_size");
        assert_eq!(shared_ps, 4096);

        drop(pool);
        drop(peer);

        let exclusive = SqlitePool::open(&db_path)
            .await
            .expect("reopen exclusively");
        let upgraded_ps: i64 = exclusive
            .interact("test.upgraded_ps", |conn| {
                Ok(conn.query_row("PRAGMA page_size", [], |r| r.get(0))?)
            })
            .await
            .expect("read upgraded page_size");
        assert_eq!(upgraded_ps, DB_PAGE_SIZE);
    }

    #[test]
    fn blob_hash_migration_refuses_malformed_legacy_hash_without_data_loss() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut conn = rusqlite::Connection::open(dir.path().join("corrupt.db")).expect("open");
        init_db(&mut conn).expect("baseline");
        conn.execute_batch(
            r#"DROP TABLE content_payloads;
               CREATE TABLE content_payloads (
                   hash          TEXT PRIMARY KEY,
                   codec         TEXT NOT NULL CHECK (codec = 'zstd'),
                   original_size INTEGER NOT NULL,
                   data          BLOB NOT NULL,
                   ref_count     INTEGER NOT NULL DEFAULT 1
               );
               INSERT INTO turns
                   (id, session_id, origin, kind, status_kind, created_at, data, data_payload_hash)
               VALUES ('t-bad', 's-1', 'user', 'user_chat', 'completed', 1, '{}', 'sha256:not-hex');"#,
        )
        .expect("seed malformed legacy hash");

        let err = payload::migrate_text_hashes_to_blob(&mut conn)
            .expect_err("malformed legacy hash must abort migration");
        assert!(
            err.to_string().contains("turns.data_payload_hash"),
            "error should pinpoint the table and column, got {err}"
        );
        assert!(
            has_column(&conn, "content_payloads", "codec").expect("inspect codec"),
            "failed migration must leave legacy schema untouched"
        );
        let preserved: String = conn
            .query_row(
                "SELECT data_payload_hash FROM turns WHERE id = 't-bad'",
                [],
                |r| r.get(0),
            )
            .expect("read preserved value");
        assert_eq!(preserved, "sha256:not-hex");
    }
}
