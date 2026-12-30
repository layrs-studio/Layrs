use super::*;
use std::collections::{BTreeMap, BTreeSet};

impl PartialStoreFamily {
    /// Explicit bounded reclamation; no capture, state, recovery or manual pin
    /// is removed. A Windows sharing violation leaves a durable sweep intent.
    pub fn evict_unretained(&self) -> Result<u64> {
        let lease = self.lease(SessionMode::Exclusive)?;
        reconcile(&lease)?;
        let (installing_manifests, installing_chunks) = lease.installation_dependencies()?;
        let mut catalog = lease.catalog(true)?;
        let tx = catalog
            .connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut query=tx.prepare("SELECT id,length(payload) FROM manifests WHERE NOT EXISTS(SELECT 1 FROM root_manifests WHERE manifest_id=manifests.id) ORDER BY id LIMIT 1024")?;
        let manifests = query
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, u64>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(query);
        for (id, bytes) in manifests {
            if installing_manifests.contains(&id) {
                continue;
            }
            tx.execute(
                "INSERT INTO sweep VALUES('manifests',?1,?2) ON CONFLICT DO NOTHING",
                params![id, bytes],
            )?;
            tx.execute("DELETE FROM manifest_chunks WHERE manifest_id=?1", [&id])?;
            tx.execute("DELETE FROM manifests WHERE id=?1", [&id])?;
        }
        let mut query=tx.prepare("SELECT id,bytes FROM chunks WHERE NOT EXISTS(SELECT 1 FROM manifest_chunks WHERE chunk_id=chunks.id) ORDER BY id LIMIT 16384")?;
        let chunks = query
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, u64>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(query);
        for (id, bytes) in chunks {
            if installing_chunks.contains(&id) {
                continue;
            }
            tx.execute(
                "INSERT INTO sweep VALUES('chunks',?1,?2) ON CONFLICT DO NOTHING",
                params![id, bytes],
            )?;
            tx.execute("DELETE FROM chunks WHERE id=?1", [&id])?;
        }
        tx.commit()?;
        let mut query = catalog
            .connection
            .prepare("SELECT kind,id FROM sweep ORDER BY kind,id LIMIT 17408")?;
        let objects = query
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(query);
        let mut count = 0;
        for (kind, id) in objects {
            if (kind == "manifests" && installing_manifests.contains(&id))
                || (kind == "chunks" && installing_chunks.contains(&id))
            {
                continue;
            }
            let name = id
                .strip_prefix("blake3:")
                .filter(|s| {
                    s.len() == 64
                        && s.bytes()
                            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
                })
                .ok_or_else(|| invalid("invalid sweep content ID"))?;
            let path = self.root.join("objects").join(&kind);
            let directory = PinnedDirectory::open(&path)?;
            match directory.open_file(name.as_ref()) {
                Ok(pin) => {
                    pin.unlink()?;
                    directory.sync()?;
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
            catalog.connection.execute(
                "DELETE FROM sweep WHERE kind=?1 AND id=?2",
                params![kind, id],
            )?;
            count += 1;
        }
        lease.verify()?;
        Ok(count)
    }
}

/// What the members of a family still use. Durable private claims include
/// completed journals.
#[derive(Default)]
struct InUse {
    /// Root to its owner and digest.
    claims: BTreeMap<String, (String, String)>,
    /// Reservation to its owner.
    reservations: BTreeMap<String, String>,
    /// Reservations whose content was accepted.
    committed: BTreeSet<String>,
}

/// No TTL. Every owner must be readable and identity-valid before removing
/// any excess protection.
fn reconcile(lease: &Lease) -> Result<()> {
    let catalog = lease.catalog(false)?;
    let owners = rows::<5>(
        &catalog.connection,
        "SELECT id,metadata_path,database_identity,CAST(marker AS TEXT),state FROM worktrees ORDER BY id LIMIT 16385",
    )?;
    drop(catalog);
    if owners.len() > 16384 {
        return Err(invalid("family owner reconciliation exceeds bound"));
    }
    let mut used = InUse::default();
    for owner in &owners {
        used.add_owner(lease, owner)?;
    }
    release_reservations(lease, &used)?;
    release_roots(lease, &used.claims)
}

/// Text rows, read to the end so that nothing holds the connection.
fn rows<const N: usize>(c: &Connection, sql: &str) -> Result<Vec<[String; N]>> {
    let mut query = c.prepare(sql)?;
    let rows = query.query_map([], |r| {
        let mut row = std::array::from_fn(|_| String::new());
        for (n, column) in row.iter_mut().enumerate() {
            *column = r.get(n)?;
        }
        Ok(row)
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

impl InUse {
    fn add_owner(
        &mut self,
        lease: &Lease,
        [id, path, db_identity, marker, state]: &[String; 5],
    ) -> Result<()> {
        if state != "ready" {
            return Err(invalid("initializing owner prevents reclamation"));
        }
        let marker: format::Marker = serde_json::from_str(marker).map_err(invalid)?;
        marker.validate()?;
        let binding = marker
            .shared
            .as_ref()
            .ok_or_else(|| invalid("owner is not a shared Worktree"))?;
        if !lease.family.owns(&marker)
            || marker.identity.worktree_id.as_str() != id
            || binding.metadata_path != Path::new(path)
            || binding.database_identity != *db_identity
        {
            return Err(invalid("owner registry identity mismatch"));
        }
        let database = binding.metadata_path.join("projection.sqlite3");
        let metadata = PinnedDirectory::open(&binding.metadata_path)?;
        let pin = super::super::file::DatabasePin::open(&database)?;
        if pin.identity() != db_identity || metadata.identity_token() != marker.metadata_identity {
            return Err(invalid(
                "owner metadata identity changed; retention preserved",
            ));
        }
        let _owner_lock = StoreLock::acquire_existing(
            &binding.metadata_path.join("layrs.lock"),
            SessionMode::Exclusive,
        )
        .map_err(invalid)?;
        let c = database::read_owner_readonly(&database, &marker, &pin)?;
        for [root, digest] in rows(&c, "SELECT root_id,digest FROM projection_claims")? {
            lease.verify_protection(&marker, &root, &digest)?;
            self.claims.insert(root, (id.clone(), digest));
        }
        let committed = "SELECT reservation FROM projection_budgets WHERE state='committed' UNION SELECT reservation FROM projection_preparations WHERE status IN ('ready','released')";
        self.committed.extend(
            rows(&c, committed)?
                .into_iter()
                .map(|[reservation]| reservation),
        );
        let all = "SELECT reservation FROM projection_budgets UNION SELECT reservation FROM projection_preparations";
        for [reservation] in rows(&c, all)? {
            let other = self.reservations.insert(reservation, id.clone());
            if other.is_some_and(|other| other != *id) {
                return Err(invalid("reservation claimed by multiple Worktrees"));
            }
        }
        pin.verify(&database)?;
        metadata.verify_path_identity()?;
        Ok(())
    }
}

/// All owners were readable under the exclusive lifecycle. A reservation with
/// no private budget/preparation cannot still be acquiring. Recover only its
/// authenticated shared installation intents before releasing its charge.
fn release_reservations(lease: &Lease, used: &InUse) -> Result<()> {
    let catalog = lease.catalog(false)?;
    let reservations = rows(
        &catalog.connection,
        "SELECT id,owner FROM reservations ORDER BY id LIMIT 16385",
    )?;
    drop(catalog);
    if reservations.len() > 16384 {
        return Err(invalid("reservation reconciliation exceeds bound"));
    }
    for [reservation, owner] in reservations {
        let user = used.reservations.get(&reservation);
        if user.is_some_and(|user| *user != owner) {
            return Err(invalid("reservation ownership mismatch"));
        }
        if user.is_none() || used.committed.contains(&reservation) {
            let owner = WorktreeId::parse(owner).map_err(invalid)?;
            lease.cancel_installations(&reservation, &owner)?;
            lease.release_reservation(&reservation, &owner)?;
        }
    }
    Ok(())
}

fn release_roots(lease: &Lease, claims: &BTreeMap<String, (String, String)>) -> Result<()> {
    let mut catalog = lease.catalog(true)?;
    let roots = rows(
        &catalog.connection,
        "SELECT id,owner,digest FROM roots ORDER BY id",
    )?;
    let tx = catalog
        .connection
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    for [root, owner, digest] in roots {
        match claims.get(&root) {
            Some(claim) if *claim != (owner, digest) => {
                return Err(invalid("private claim binding differs from shared root"));
            }
            Some(_) => (),
            None => {
                tx.execute("DELETE FROM roots WHERE id=?1", [root])?;
            }
        }
    }
    tx.commit()?;
    Ok(())
}
