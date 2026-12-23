use std::future::Future;
use std::marker::PhantomData;

use dinoco_engine::{DinocoEntity, DinocoProjection, DinocoRowModel, FindWhere, UpdateQuery, UpdateSet, WhereComplex};

use crate::{
    AtomicUpdateError, DinocoRelationValue, IntoUpdateSets, MutationExecutor, Route, duplicate_update_field,
    execute_relation_update_sets, has_many_to_many_update_sets, load_update_matches, split_update_sets,
    touch_updated_at,
};

pub struct FindAndUpdate<M> {
    sets: Vec<UpdateSet>,
    conditions: Vec<FindWhere>,
    complex_where: bool,
    fallback: bool,
    marker: PhantomData<M>,
}

pub fn find_and_update<M>() -> FindAndUpdate<M>
where
    M: DinocoEntity,
{
    FindAndUpdate {
        sets: Vec::new(),
        conditions: Vec::new(),
        complex_where: false,
        fallback: false,
        marker: PhantomData,
    }
}

impl<M> FindAndUpdate<M>
where
    M: DinocoEntity + DinocoProjection<M> + DinocoRowModel + DinocoRelationValue,
{
    pub fn where_<F>(mut self, callback: F) -> Self
    where
        F: FnOnce(M::Where) -> FindWhere,
    {
        if !self.complex_where {
            self.conditions.push(callback(M::Where::default()));
        }

        self
    }

    pub fn where_complex<F>(mut self, callback: F) -> Self
    where
        F: FnOnce(M::Where, WhereComplex) -> FindWhere,
    {
        self.conditions = vec![callback(M::Where::default(), WhereComplex)];
        self.complex_where = true;

        self
    }

    pub fn update<F, R>(mut self, callback: F) -> Self
    where
        F: FnOnce(M::Update) -> R,
        R: IntoUpdateSets,
    {
        self.sets.extend(callback(M::Update::default()).into_update_sets());

        self
    }

    /// Lets this write move to the database's fallback when the database
    /// can't be reached, as `client.enable_fallback_automatic()` does for
    /// every query.
    pub fn with_fallback(mut self) -> Self {
        self.fallback = true;
        self
    }

    // Not an `async fn`: the builder is taken apart first, so the future
    // keeps each part once instead of the builder and a copy of it.
    pub fn execute<C>(self, client: C) -> impl Future<Output = Result<M, AtomicUpdateError>>
    where
        C: MutationExecutor,
    {
        let Self { sets, conditions, fallback, .. } = self;

        async move {
            // One database runs every query of the write: its model's.
            let client = client.routed(Route::of::<M>(fallback)).map_err(AtomicUpdateError::from_database)?;
            if sets.is_empty() {
                return Err(AtomicUpdateError::EmptyUpdate);
            }
            if let Some(field) = duplicate_update_field(&sets) {
                return Err(AtomicUpdateError::DuplicateField(field));
            }

            let has_many_to_many = has_many_to_many_update_sets(&sets);
            let (sets, connects, disconnects) = split_update_sets(sets);
            let mut parents = if !connects.is_empty() || !disconnects.is_empty() {
                // Relation updates are rare; awaiting them boxed keeps their
                // state out of every find_and_update's future.
                Box::pin(async {
                    let parents = load_update_matches::<M, M, _>(&conditions, &client)
                        .await
                        .map_err(AtomicUpdateError::from_database)?;
                    let relation_parents = if has_many_to_many { parents.as_slice() } else { &[] };
                    execute_relation_update_sets(
                        M::TABLE_NAME,
                        &conditions,
                        connects,
                        disconnects,
                        relation_parents,
                        &client,
                    )
                    .await
                    .map_err(AtomicUpdateError::from_database)?;

                    Ok::<_, AtomicUpdateError>(parents)
                })
                .await?
            } else {
                Vec::new()
            };

            if sets.is_empty() {
                return parents.pop().ok_or(AtomicUpdateError::RowNotAffected);
            }

            let query = UpdateQuery {
                table: M::TABLE_NAME,
                sets: touch_updated_at::<M>(sets),
                conditions,
                returning: Some(<M as DinocoProjection<M>>::FIELDS),
            };
            let mut rows =
                client.atomic_update_returning::<M>(query).await.map_err(AtomicUpdateError::from_database)?;

            rows.pop().ok_or(AtomicUpdateError::RowNotAffected)
        }
    }
}
