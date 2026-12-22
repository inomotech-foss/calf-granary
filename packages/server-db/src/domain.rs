// This file was generated with `cornucopia`. Do not modify.

use std::error::Error;
use std::fmt::{Debug, Formatter};
use std::marker::PhantomData;

use postgres_protocol::types::{ArrayDimension, array_to_sql};
use postgres_types::private::BytesMut;
use postgres_types::{FromSql, IsNull, Kind, ToSql, Type};

use super::type_traits::ArraySql;
use super::utils::escape_domain;
/// Writes a value of a `via-base` mapped domain as the domain's base type `B`,
/// lent through `AsRef<B>`. Made from a reference, so a query can hold it as
/// long as the value it wraps.
#[repr(transparent)]
pub struct AsBase<T, B: ?Sized>(PhantomData<fn() -> *const B>, T);
/// [`AsBase`] for a nullable value.
#[repr(transparent)]
pub struct NullableAsBase<T, B: ?Sized>(PhantomData<fn() -> *const B>, Option<T>);
/// Writes a value of a `via-base` mapped domain as the domain's `Copy` base
/// type `B`, made through `From<&T>`.
#[repr(transparent)]
pub struct IntoBase<T, B>(PhantomData<fn() -> B>, T);
/// [`IntoBase`] for a nullable value.
#[repr(transparent)]
pub struct NullableIntoBase<T, B>(PhantomData<fn() -> B>, Option<T>);
macro_rules! from_ref {
    ($inner:ty) => {
        pub fn from_ref(value: &$inner) -> &Self {
            unsafe { &*std::ptr::from_ref(value).cast::<Self>() }
        }
    };
}
impl<T: AsRef<B>, B: ?Sized> AsBase<T, B> {
    from_ref!(T);
}
impl<T: AsRef<B>, B: ?Sized> NullableAsBase<T, B> {
    from_ref!(Option<T>);
}
impl<T, B: for<'b> From<&'b T>> IntoBase<T, B> {
    from_ref!(T);
}
impl<T, B: for<'b> From<&'b T>> NullableIntoBase<T, B> {
    from_ref!(Option<T>);
}
impl<T: AsRef<B>, B: Debug + ?Sized> Debug for AsBase<T, B> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("AsBase").field(&self.1.as_ref()).finish()
    }
}
impl<T: AsRef<B>, B: Debug + ?Sized> Debug for NullableAsBase<T, B> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("NullableAsBase")
            .field(&self.1.as_ref().map(AsRef::as_ref))
            .finish()
    }
}
impl<T, B: for<'b> From<&'b T> + Debug> Debug for IntoBase<T, B> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("IntoBase").field(&B::from(&self.1)).finish()
    }
}
impl<T, B: for<'b> From<&'b T> + Debug> Debug for NullableIntoBase<T, B> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("NullableIntoBase")
            .field(&self.1.as_ref().map(B::from))
            .finish()
    }
}
impl<T, B> ToSql for AsBase<T, B>
where
    T: AsRef<B> + Sync,
    B: Debug + Sync + ?Sized + 'static,
    for<'b> &'b B: ToSql,
{
    fn to_sql(
        &self,
        ty: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
        ToSql::to_sql(&self.1.as_ref(), escape_domain(ty), out)
    }
    fn accepts(ty: &Type) -> bool {
        <&'static B as ToSql>::accepts(escape_domain(ty))
    }
    fn to_sql_checked(
        &self,
        ty: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
        postgres_types::__to_sql_checked(self, ty, out)
    }
}
impl<T, B> ToSql for NullableAsBase<T, B>
where
    T: AsRef<B> + Sync,
    B: Debug + Sync + ?Sized + 'static,
    for<'b> &'b B: ToSql,
{
    fn to_sql(
        &self,
        ty: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
        match self.1 {
            Some(ref value) => AsBase::<T, B>::from_ref(value).to_sql(ty, out),
            None => Ok(IsNull::Yes),
        }
    }
    fn accepts(ty: &Type) -> bool {
        AsBase::<T, B>::accepts(ty)
    }
    fn to_sql_checked(
        &self,
        ty: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
        postgres_types::__to_sql_checked(self, ty, out)
    }
}
impl<T, B> ToSql for IntoBase<T, B>
where
    T: Sync,
    B: for<'b> From<&'b T> + ToSql,
{
    fn to_sql(
        &self,
        ty: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
        B::from(&self.1).to_sql(escape_domain(ty), out)
    }
    fn accepts(ty: &Type) -> bool {
        B::accepts(escape_domain(ty))
    }
    fn to_sql_checked(
        &self,
        ty: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
        postgres_types::__to_sql_checked(self, ty, out)
    }
}
impl<T, B> ToSql for NullableIntoBase<T, B>
where
    T: Sync,
    B: for<'b> From<&'b T> + ToSql,
{
    fn to_sql(
        &self,
        ty: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
        match self.1 {
            Some(ref value) => IntoBase::<T, B>::from_ref(value).to_sql(ty, out),
            None => Ok(IsNull::Yes),
        }
    }
    fn accepts(ty: &Type) -> bool {
        IntoBase::<T, B>::accepts(ty)
    }
    fn to_sql_checked(
        &self,
        ty: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
        postgres_types::__to_sql_checked(self, ty, out)
    }
}
/// Reads a value of a `via-base` mapped domain from the domain's base type `B`.
/// A value the mapped type refuses is a decoding error.
pub struct FromBase<T, B>(pub T, PhantomData<fn() -> B>);
impl<'a, T, B> FromSql<'a> for FromBase<T, B>
where
    B: FromSql<'a>,
    T: TryFrom<B>,
    T::Error: Into<Box<dyn Error + Sync + Send>>,
{
    fn from_sql(ty: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn Error + Sync + Send>> {
        let base = B::from_sql(escape_domain(ty), raw)?;
        T::try_from(base)
            .map(|value| Self(value, PhantomData))
            .map_err(Into::into)
    }
    fn accepts(ty: &Type) -> bool {
        B::accepts(escape_domain(ty))
    }
}
pub struct Domain<T: ToSql>(pub T);
impl<T: ToSql + Debug> Debug for Domain<T> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("DomainWrapper").field(&self.0).finish()
    }
}
impl<T: ToSql> ToSql for Domain<T> {
    fn to_sql(&self, ty: &Type, out: &mut BytesMut) -> Result<IsNull, Box<dyn Error + Sync + Send>>
    where
        Self: Sized,
    {
        postgres_types::ToSql::to_sql(&self.0, escape_domain(ty), out)
    }
    fn accepts(ty: &Type) -> bool
    where
        Self: Sized,
    {
        T::accepts(escape_domain(ty))
    }
    fn to_sql_checked(
        &self,
        ty: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
        postgres_types::__to_sql_checked(self, ty, out)
    }
}
pub struct DomainArray<'a, T: ToSql + Sync, A: ArraySql<Item = T>>(pub &'a A);
impl<T: ToSql + Sync, A: ArraySql<Item = T>> Debug for DomainArray<'_, T, A> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("ArrayDomain").field(&self.0).finish()
    }
}
impl<'a, T: ToSql + Sync + 'a, A: ArraySql<Item = T>> ToSql for DomainArray<'a, T, A> {
    fn to_sql(&self, ty: &Type, w: &mut BytesMut) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
        self.0.escape_domain_to_sql(ty, w)
    }
    fn accepts(ty: &Type) -> bool {
        match *ty.kind() {
            Kind::Array(ref member) => T::accepts(escape_domain(member)),
            _ => false,
        }
    }
    fn to_sql_checked(
        &self,
        ty: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
        postgres_types::__to_sql_checked(self, ty, out)
    }
}
pub fn escape_domain_to_sql<T: ToSql>(
    ty: &Type,
    w: &mut BytesMut,
    iter: impl ExactSizeIterator<Item = T>,
) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
    let member_type = match *ty.kind() {
        Kind::Array(ref member) => escape_domain(member),
        _ => panic!("expected array type got {ty}"),
    };
    let dimension = ArrayDimension {
        len: downcast(iter.len())?,
        lower_bound: 1,
    };
    array_to_sql(
        Some(dimension),
        member_type.oid(),
        iter,
        |e, w| match Domain(e).to_sql(member_type, w)? {
            IsNull::No => Ok(postgres_protocol::IsNull::No),
            IsNull::Yes => Ok(postgres_protocol::IsNull::Yes),
        },
        w,
    )?;
    Ok(IsNull::No)
}
fn downcast(len: usize) -> Result<i32, Box<dyn Error + Sync + Send>> {
    if len > i32::MAX as usize {
        Err("value too large to transmit".into())
    } else {
        Ok(len as i32)
    }
}
