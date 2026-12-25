//! Bounded immutable Layer/Marker/Release admission. Layer revisions, Proofs and
//! policy changes have separate protocols and cannot be smuggled through here.
mod weave;
use super::space_steps::SpaceSteps;
use super::transaction_plan::{Checked, refuse, reject};
use super::*;
use layrs_core::scm::{ObjectId, SpaceId, Step, StepId};
use layrs_sync::v3::*;
use sqlx::{Postgres, Row, Transaction};
use std::collections::BTreeSet;

const MAX_RECORD_BYTES: u64 = 64 * 1024 * 1024;

fn corrupt(error: impl std::fmt::Display) -> V3StoreError {
    V3StoreError::CorruptObject(error.to_string())
}

pub(crate) struct PreparedProduct {
    pub envelope: ProductEnvelope,
    pub object: PreparedCasObject,
    pub root: ProductRoot,
    pub dependencies: Vec<ObjectId>,
    pub availability: Vec<ObjectId>,
    pub existing: bool,
}
struct NoObjectReferences;
impl ProductReferenceResolver for NoObjectReferences {
    fn classify(&self, _: &ObjectId) -> ProductReferenceClassification {
        ProductReferenceClassification::Missing
    }
}
pub(crate) fn product_root(product: &ProductEnvelope) -> Option<ProductRoot> {
    let object_id = product.object_id().clone();
    Some(match product {
        ProductEnvelope::Layer { product_id, .. } => ProductRoot::Layer {
            logical_id: product_id.clone(),
            object_id,
        },
        ProductEnvelope::Marker { product_id, .. } => ProductRoot::Marker {
            logical_id: product_id.clone(),
            object_id,
        },
        ProductEnvelope::Release { product_id, .. } => ProductRoot::Release {
            logical_id: product_id.clone(),
            object_id,
        },
        ProductEnvelope::Weave { product_id, .. } => ProductRoot::Weave {
            logical_id: product_id.clone(),
            object_id,
        },
        ProductEnvelope::Decision { product_id, .. } => ProductRoot::Decision {
            logical_id: product_id.clone(),
            object_id,
        },
        _ => return None,
    })
}
fn kind_and_space(product: &ProductEnvelope) -> Option<(&'static str, &SpaceId)> {
    match product {
        ProductEnvelope::Layer {
            record,
            previous_product_object_id,
            ..
        } if previous_product_object_id.is_none() => Some(("layer", record.space_id())),
        ProductEnvelope::Marker { record, .. } => Some(("marker", record.space_id())),
        ProductEnvelope::Release { record, .. } => Some(("release", record.space_id())),
        ProductEnvelope::Decision { record, .. } => Some(("decision", &record.space_id)),
        ProductEnvelope::Weave { record, .. }
            if record.gate_snapshot_id.is_none()
                && matches!(
                    record.outcome,
                    WeaveOutcome::Clean | WeaveOutcome::Conflicted
                ) =>
        {
            Some(("weave", &record.space_id))
        }
        _ => None,
    }
}
/// Checks the Products in the given order, in which a dependency comes before
/// its dependents, and makes them durable.
pub(crate) async fn prepare_products(
    repository: &PgV3Repository,
    space: &SpaceId,
    products: &[ProductEnvelope],
    steps: &mut SpaceSteps,
) -> Checked<Vec<PreparedProduct>> {
    let mut prepared = Vec::new();
    for product in products {
        check_record(space, product)?;
        if !steps.has(product.dependencies().0).await? {
            return Err(refuse(
                RejectionCode::MissingParent,
                "Product Step dependency is unavailable in this Space",
            ));
        }
        let mut availability = match product {
            ProductEnvelope::Weave { record, .. } => {
                weave::verify(repository, product, record, steps).await?
            }
            _ => vec![],
        };
        let existing = is_admitted(repository.pool(), space, product).await?;
        if existing {
            let id = product.object_id();
            let descriptor = load_space_descriptor(repository.pool(), space, id).await?;
            repository.cas().verify_existing(&descriptor).await?;
            availability.push(id.clone());
        }
        for step in product.dependencies().0 {
            if !steps.is_new(step) {
                availability.push(verify_step(repository, space, step).await?);
            }
        }
        let mut dependencies = Vec::new();
        for logical in product.dependencies().1 {
            let brought = (prepared.iter().rev()).find(|earlier: &&PreparedProduct| {
                earlier.envelope.logical_id() == logical.as_str()
            });
            dependencies.push(match brought {
                Some(earlier) => earlier.envelope.object_id().clone(),
                None => {
                    let id = verify_dependency(repository, space, logical).await?;
                    availability.push(id.clone());
                    id
                }
            });
        }
        dependencies.sort();
        dependencies.dedup();
        let bytes = serde_jcs::to_vec(product).map_err(|e| V3StoreError::Backend(e.to_string()))?;
        let object = repository
            .cas()
            .store_canonical(ObjectKind::Product, product.object_id().clone(), bytes)
            .await?;
        prepared.push(PreparedProduct {
            envelope: product.clone(),
            object,
            root: product_root(product).expect("supported kind"),
            dependencies,
            availability,
            existing,
        });
    }
    Ok(prepared)
}

fn check_record(space: &SpaceId, product: &ProductEnvelope) -> Result<(), Rejection> {
    let Some((_, record_space)) = kind_and_space(product) else {
        return Err(reject(
            RejectionCode::IncompatibleVersion,
            "only initial Layer definitions and immutable Markers/Releases are admitted by this transaction endpoint",
        ));
    };
    if record_space != space {
        return Err(reject(
            RejectionCode::PermissionDenied,
            "Product belongs to another Space",
        ));
    }
    if product.verify_identity().is_err()
        || product
            .verify_dependency_projection(&NoObjectReferences)
            .is_err()
    {
        return Err(reject(
            RejectionCode::ImmutableObjectMismatch,
            "Product identity or exact dependency projection is invalid",
        ));
    }
    Ok(())
}

/// Whether the Space has the Product. A logical ID names one immutable record,
/// in all Spaces.
async fn is_admitted(
    db: impl sqlx::PgExecutor<'_>,
    space: &SpaceId,
    product: &ProductEnvelope,
) -> Checked<bool> {
    let rows =
        sqlx::query("SELECT space_id,product_object_id FROM products WHERE logical_id=$1 LIMIT 2")
            .bind(product.logical_id())
            .fetch_all(db)
            .await?;
    if rows.iter().any(|row| {
        row.get::<String, _>("space_id") != space.as_str()
            || row.get::<String, _>("product_object_id") != product.object_id().as_str()
    }) {
        return Err(refuse(
            RejectionCode::DuplicateIdentity,
            "logical Product ID is already bound to another immutable record",
        ));
    }
    Ok(!rows.is_empty())
}

async fn verify_step(
    repository: &PgV3Repository,
    space: &SpaceId,
    step: &StepId,
) -> V3StoreResult<ObjectId> {
    let id = ObjectId::parse(step.as_str()).expect("typed Step ID");
    let descriptor = load_space_descriptor(repository.pool(), space, &id).await?;
    let bytes =
        read_canonical_object(repository.cas().as_ref(), &descriptor, MAX_RECORD_BYTES).await?;
    let record: Step = serde_json::from_slice(&bytes).map_err(corrupt)?;
    if descriptor.kind != ObjectKind::Step || record.id() != step {
        return Err(V3StoreError::IdentityMismatch);
    }
    Ok(id)
}

/// The Proof or the current Layer definition that a logical ID names.
async fn verify_dependency(
    repository: &PgV3Repository,
    space: &SpaceId,
    logical: &ProductLogicalId,
) -> Checked<ObjectId> {
    let found: Option<String> = sqlx::query_scalar("SELECT p.product_object_id FROM products p LEFT JOIN current_layer_definitions d ON d.space_id=p.space_id AND d.layer_id=p.logical_id WHERE p.space_id=$1 AND p.logical_id=$2 AND (p.product_kind='proof' OR (p.product_kind='layer' AND d.current_product_object_id=p.product_object_id))")
        .bind(space.as_str()).bind(logical.as_str()).fetch_optional(repository.pool()).await?;
    let Some(found) = found else {
        return Err(refuse(
            RejectionCode::MissingObject,
            "Product dependency is not admitted before its dependent",
        ));
    };
    let id = ObjectId::parse(found).map_err(corrupt)?;
    let descriptor = load_space_descriptor(repository.pool(), space, &id).await?;
    let bytes =
        read_canonical_object(repository.cas().as_ref(), &descriptor, MAX_RECORD_BYTES).await?;
    let dependency: ProductEnvelope = serde_json::from_slice(&bytes).map_err(corrupt)?;
    dependency.verify_descriptor(&descriptor).map_err(corrupt)?;
    dependency.verify_canonical_wire(&bytes).map_err(corrupt)?;
    if dependency.logical_id() != logical.as_str() {
        return Err(corrupt("Product dependency identity disagrees with catalog").into());
    }
    Ok(id)
}

/// Called while the Space is locked. Revalidation handles concurrent publication
/// of an immutable logical ID even when that transaction changed no View.
pub(crate) async fn recheck_products(
    repository: &PgV3Repository,
    tx: &mut Transaction<'_, Postgres>,
    space: &SpaceId,
    products: &mut [PreparedProduct],
) -> Checked {
    let logical_ids: BTreeSet<_> = products.iter().map(|p| p.envelope.logical_id()).collect();
    for id in logical_ids {
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,5))")
            .bind(format!("product:{id}"))
            .execute(&mut **tx)
            .await?;
    }
    for product in products {
        product.existing = is_admitted(&mut **tx, space, &product.envelope).await?;
        if product.existing {
            let id = product.envelope.object_id();
            if !product.availability.contains(id) {
                product.availability.push(id.clone());
            }
        } else if let ProductEnvelope::Weave { record, .. } = &product.envelope {
            weave::recheck_lenses(repository, tx, record).await?;
        }
        for id in &product.availability {
            let exists:Option<String>=sqlx::query_scalar("SELECT a.object_id FROM space_object_availability a JOIN canonical_objects o ON o.object_id=a.object_id WHERE a.space_id=$1 AND a.object_id=$2 AND a.availability_state='available' AND o.verification_state='verified' FOR SHARE OF a,o")
                .bind(space.as_str()).bind(id.as_str()).fetch_optional(&mut **tx).await?;
            if exists.is_none() {
                return Err(refuse(
                    RejectionCode::MissingObject,
                    "Product dependency was quarantined before admission",
                ));
            }
        }
    }
    Ok(())
}

pub(crate) async fn insert_products(
    tx: &mut Transaction<'_, Postgres>,
    catalog: &PgCatalogStore,
    space: &SpaceId,
    products: &[PreparedProduct],
) -> V3StoreResult<Vec<ProductRoot>> {
    let mut accepted = Vec::new();
    for product in products {
        if product.existing {
            continue;
        }
        catalog.install(tx, space, &[&product.object]).await?;
        let (kind, _) = kind_and_space(&product.envelope).expect("prepared supported kind");
        sqlx::query("INSERT INTO products(product_object_id,space_id,product_kind,logical_id,canonical_envelope_jcs) VALUES($1,$2,$3,$4,$5)")
            .bind(product.envelope.object_id().as_str()).bind(space.as_str()).bind(kind).bind(product.envelope.logical_id()).bind(serde_jcs::to_string(&product.envelope).map_err(|e|V3StoreError::Backend(e.to_string()))?).execute(&mut **tx).await?;
        for (ordinal, step) in product.envelope.dependencies().0.iter().enumerate() {
            sqlx::query("INSERT INTO product_step_dependencies(space_id,product_object_id,ordinal,step_id) VALUES($1,$2,$3,$4)").bind(space.as_str()).bind(product.envelope.object_id().as_str()).bind(ordinal as i32).bind(step.as_str()).execute(&mut **tx).await?;
        }
        for (ordinal, id) in product.dependencies.iter().enumerate() {
            sqlx::query("INSERT INTO product_dependencies(space_id,product_object_id,ordinal,dependency_product_object_id) VALUES($1,$2,$3,$4)").bind(space.as_str()).bind(product.envelope.object_id().as_str()).bind(ordinal as i32).bind(id.as_str()).execute(&mut **tx).await?;
        }
        accepted.push(product.root.clone());
    }
    accepted.sort();
    Ok(accepted)
}
pub(crate) async fn install_layer_definitions(
    tx: &mut Transaction<'_, Postgres>,
    space: &SpaceId,
    products: &[PreparedProduct],
    transaction: Option<&TransactionId>,
) -> V3StoreResult<()> {
    for product in products {
        if !product.existing {
            if let ProductEnvelope::Layer { product_id, .. } = &product.envelope {
                sqlx::query("SELECT layrs_cas_layer_definition($1,$2,NULL,0,$3,$4)")
                    .bind(space.as_str())
                    .bind(product_id.as_str())
                    .bind(product.envelope.object_id().as_str())
                    .bind(transaction.map(TransactionId::as_str))
                    .execute(&mut **tx)
                    .await?;
            }
        }
    }
    Ok(())
}
