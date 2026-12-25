//! The rewrite of the metadata database: its receipts fill B-tree pages in
//! random key order, as `git gc` repacks refs.
use super::super::acquisition::{SHORT_WAIT, acquire_unless_busy};
use super::super::forced::forced;
use super::super::{
    NativeStoreExclusive, NativeStoreInspection, durable_file, format, open_exclusive, sqlite,
};
use super::notes::{self, Failures};
use std::path::Path;

/// Under `metadata/`: the database's page count before its last rewrite, so a
/// rewrite waits for a quarter more data, not for pages refilling after the
/// last one.
const REWRITTEN_NOTE: &str = "metadata-rewritten";
/// The database is rewritten once it holds at least this many pages and a
/// quarter more than before the last rewrite. An empty database already holds
/// more than the floor: the growth rule decides.
const VACUUM_MIN_PAGES: u64 = 64;
/// Automatic maintenance rewrites a metadata database of at most this many
/// bytes: the rewrite holds the exclusive Store lock while it runs (about half
/// a second here, measured at 1.2 s for 38 MiB, under the 5 s a VFS capture
/// waits). An explicit `layrs maintenance` rewrites any size.
const AUTOMATIC_REWRITE_MAX_BYTES: u64 = 16 * 1024 * 1024;

/// What a metadata rewrite did (`rewrite_metadata`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetadataRewrite {
    /// The database has not grown enough, or it is past what automatic
    /// maintenance rewrites.
    NotDue,
    /// The Store stayed busy longer than the rewrite waits for it.
    Busy,
    /// Automatic maintenance stopped rewriting after failures in a row.
    Paused,
    /// The database was rewritten from `before` to `after` pages.
    Rewritten { before: u64, after: u64 },
}

/// Rewrites the metadata database (`VACUUM`, then the checked checkpoint) in a
/// short exclusive session when it holds at least `VACUUM_MIN_PAGES` pages and
/// a quarter more than before the last rewrite. The format and whether a
/// rewrite is due are read with no Store lock (the format marker, the
/// database's length); only a due rewrite takes the exclusive session, which
/// checks everything again. Run once after a maintenance run's passes.
/// `automatic` maintenance rewrites at most `AUTOMATIC_REWRITE_MAX_BYTES` and
/// pauses after failures in a row. A failure never undoes what the passes did,
/// and is returned for the caller to report.
pub fn rewrite_metadata(
    root: impl AsRef<Path>,
    automatic: bool,
) -> Result<MetadataRewrite, String> {
    let root = root.as_ref();
    let layout = match format::inspect(root).map_err(|error| error.to_string())? {
        NativeStoreInspection::NativeReady { layout, .. } => layout,
        // The passes before this rewrite say why it cannot be read.
        _ => return Ok(MetadataRewrite::NotDue),
    };
    if automatic && failures(layout.metadata_dir()).paused() {
        return Ok(MetadataRewrite::Paused);
    }
    let length = std::fs::metadata(layout.sqlite_path())
        .map_err(|error| error.to_string())?
        .len();
    if !due(root, layout.metadata_dir(), automatic, length / PAGE_SIZE) {
        return Ok(MetadataRewrite::NotDue);
    }
    let store = acquire_unless_busy("metadata rewrite", SHORT_WAIT, || open_exclusive(root));
    let Some(store) = store.map_err(|error| error.to_string())? else {
        return Ok(MetadataRewrite::Busy);
    };
    // Checked again and recorded in the session: attempts are serialized.
    let failures = failures(store.layout().metadata_dir());
    if automatic && failures.paused() {
        return Ok(MetadataRewrite::Paused);
    }
    let result = rewrite(&store, root, automatic);
    failures.record(&result, |outcome| {
        matches!(outcome, MetadataRewrite::Rewritten { .. })
    });
    result
}

const PAGE_SIZE: u64 = super::super::schema::PAGE_SIZE as u64;

fn failures(metadata: &Path) -> Failures<'_> {
    Failures {
        metadata,
        name: "metadata-rewrite-failed",
    }
}

/// Whether a database of `pages` pages is due for a rewrite.
fn due(root: &Path, metadata: &Path, automatic: bool, pages: u64) -> bool {
    let before_last = notes::read(metadata, REWRITTEN_NOTE)
        .and_then(|note| note.trim().parse::<u64>().ok())
        .unwrap_or(0);
    pages >= forced(root).vacuum_min_pages.unwrap_or(VACUUM_MIN_PAGES)
        && pages.saturating_mul(4) >= before_last.saturating_mul(5)
        && !(automatic && pages.saturating_mul(PAGE_SIZE) > AUTOMATIC_REWRITE_MAX_BYTES)
}

fn rewrite(
    store: &NativeStoreExclusive,
    root: &Path,
    automatic: bool,
) -> Result<MetadataRewrite, String> {
    let layout = store.layout();
    let connection = store
        .begin_session_writer()
        .map_err(|error| error.to_string())?;
    let page_count = || {
        connection
            .query_row("PRAGMA page_count", [], |row| row.get::<_, u64>(0))
            .map_err(|error| error.to_string())
    };
    let before = page_count()?;
    let mut outcome = MetadataRewrite::NotDue;
    if due(root, layout.metadata_dir(), automatic, before) {
        let _span = crate::perf::span("store.metadata_rewrite");
        connection
            .execute_batch("VACUUM")
            .map_err(|error| error.to_string())?;
        let after = page_count()?;
        outcome = MetadataRewrite::Rewritten { before, after };
    }
    sqlite::finish_writer(connection, layout.sqlite_path()).map_err(|error| error.to_string())?;
    if outcome != MetadataRewrite::NotDue {
        // Without it the next pass would rewrite again: its failure is the
        // rewrite's.
        let note = format!("{before}\n");
        durable_file::replace(layout.metadata_dir(), REWRITTEN_NOTE, note.as_bytes())
            .map_err(|error| format!("record the metadata rewrite: {error}"))?;
    }
    Ok(outcome)
}
