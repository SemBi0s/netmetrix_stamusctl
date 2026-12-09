//! The dataset list (`GET /datasets`) and the checks of `DELETE /datasets/{id}`.

use duckdb::{Connection, OptionalExt};
use netmap_types::{Dataset, DatasetKind};

use super::{QResult, QueryError, from_micros, invalid};
use crate::store::dataset_dir_name;

/// Name shown for the live dataset.
pub const LIVE_NAME: &str = "Direct";
/// Longest accepted dataset id, in bytes.
pub const MAX_DATASET_ID: usize = 255;

/// Every dataset of the store: `live` ("Direct") first, then the replays,
/// most recently imported first. A replay is named after its id (the
/// capture's EVE `host`). Empty on a fresh store.
pub fn datasets(c: &Connection) -> QResult<Vec<Dataset>> {
    let mut st = c.prepare(
        "SELECT id, kind, epoch_us(first_event), epoch_us(last_event), \
         epoch_us(imported_at), flows FROM datasets \
         ORDER BY kind <> 'live', imported_at DESC, id",
    )?;
    let rows = st
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, u64>(5)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows
        .into_iter()
        .map(|(id, kind, first, last, imported, flows)| {
            let live = kind == "live";
            Dataset {
                name: if live { LIVE_NAME.into() } else { id.clone() },
                id,
                kind: if live {
                    DatasetKind::Live
                } else {
                    DatasetKind::Replay
                },
                first_event: Some(from_micros(first)),
                last_event: Some(from_micros(last)),
                imported_at: from_micros(imported),
                flows,
            }
        })
        .collect())
}

/// Checks the id of a dataset to delete: `live` and malformed ids are
/// [`QueryError::Invalid`], an id that is not a known replay is
/// [`QueryError::UnknownDataset`]. The id is only ever bound as a SQL
/// parameter; the store maps it to a directory through
/// [`dataset_dir_name`] (never joined raw into a path).
pub fn check_deletable(c: &Connection, id: &str) -> QResult<()> {
    if id == "live" {
        return invalid("le jeu de données « Direct » ne peut pas être supprimé");
    }
    let ok = !id.is_empty()
        && id.len() <= MAX_DATASET_ID
        && !id.chars().any(char::is_control)
        && dataset_dir_name(id).is_ok();
    if !ok {
        return invalid("identifiant de jeu de données invalide");
    }
    let known = c
        .query_row(
            "SELECT 1 FROM datasets WHERE id = ? AND kind = 'replay'",
            [id],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if !known {
        return Err(QueryError::UnknownDataset(id.chars().take(64).collect()));
    }
    Ok(())
}
