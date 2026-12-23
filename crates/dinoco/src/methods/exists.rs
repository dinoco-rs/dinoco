use std::future::Future;
use std::marker::PhantomData;

use dinoco_engine::{DinocoEntity, ExistsQuery, FindWhere, WhereComplex};

use crate::{ReadExecutor, Route};

pub struct Exists<M> {
    conditions: Vec<FindWhere>,
    complex_where: bool,
    read_primary: bool,
    fallback: bool,
    marker: PhantomData<M>,
}

impl<M> Exists<M>
where
    M: DinocoEntity,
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

    pub fn read_in_primary(mut self) -> Self {
        self.read_primary = true;

        self
    }

    /// Lets this query move to the database's fallback when the database
    /// can't be reached, as `client.enable_fallback_automatic()` does for
    /// every query.
    pub fn with_fallback(mut self) -> Self {
        self.fallback = true;

        self
    }

    pub fn execute<C>(self, client: C) -> impl Future<Output = anyhow::Result<bool>>
    where
        C: ReadExecutor,
    {
        let query = ExistsQuery { table: M::TABLE_NAME, conditions: self.conditions };
        let (read_primary, fallback) = (self.read_primary, self.fallback);

        async move {
            let exists = client.read_source(Route::of::<M>(fallback), read_primary)?.exists(query);
            exists.await
        }
    }
}

pub fn exists<M>() -> Exists<M>
where
    M: DinocoEntity,
{
    Exists { conditions: Vec::new(), complex_where: false, read_primary: false, fallback: false, marker: PhantomData }
}
