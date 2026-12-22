// This file was generated with `cornucopia`. Do not modify.

mod array_iterator;
pub mod client;
mod domain;
#[allow(clippy::all, clippy::pedantic)]
#[allow(unused_variables)]
#[allow(unused_imports)]
#[allow(dead_code)]
pub mod queries;
mod type_traits;
#[allow(clippy::all, clippy::pedantic)]
#[allow(unused_variables)]
#[allow(unused_imports)]
#[allow(dead_code)]
pub mod types;
mod utils;
pub use array_iterator::ArrayIterator;
#[cfg(feature = "deadpool")]
pub use deadpool_postgres;
pub use domain::{
    AsBase, Domain, DomainArray, FromBase, IntoBase, NullableAsBase, NullableIntoBase,
};
#[cfg(not(feature = "deadpool"))]
pub use postgres;
#[cfg(not(feature = "deadpool"))]
pub use postgres::fallible_iterator;
#[cfg(feature = "deadpool")]
pub use tokio_postgres;
#[cfg(feature = "deadpool")]
pub use tokio_postgres::fallible_iterator;
pub use type_traits::{ArraySql, BytesSql, IterSql, StringSql};
