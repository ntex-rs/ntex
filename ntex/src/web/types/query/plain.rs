use serde::de::value::{Error, MapDeserializer};
use serde::de::{self, Deserializer, Error as _, IntoDeserializer, Visitor};
use serde::forward_to_deserialize_any;

/// A form query known to contain neither percent escapes nor `+`.
pub(super) struct PlainQuery<'a>(pub(super) &'a str);

impl<'a> PlainQuery<'a> {
    fn pairs(mut self) -> MapDeserializer<'a, impl Iterator<Item = (Field<'a>, Field<'a>)>, Error> {
        MapDeserializer::new(std::iter::from_fn(move || self.next_pair()))
    }

    // Keep the scanner out of each monomorphized Serde visitor.
    #[inline(never)]
    fn next_pair(&mut self) -> Option<(Field<'a>, Field<'a>)> {
        while !self.0.is_empty() {
            let end = memchr::memchr2(b'=', b'&', self.0.as_bytes()).unwrap_or(self.0.len());
            let (key, tail) = self.0.split_at(end);
            if let Some(after_eq) = tail.strip_prefix('=') {
                let (value, next) = after_eq.split_once('&').unwrap_or((after_eq, ""));
                self.0 = next;
                return Some((Field(key), Field(value)));
            }
            self.0 = tail.strip_prefix('&').unwrap_or("");
            if !key.is_empty() {
                return Some((Field(key), Field("")));
            }
        }
        None
    }
}

impl<'de> Deserializer<'de> for PlainQuery<'de> {
    type Error = Error;

    // At the top level serde_urlencoded presents a map, even to tuple visitors.
    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        visitor.visit_map(self.pairs())
    }

    fn deserialize_seq<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        visitor.visit_seq(self.pairs())
    }

    fn deserialize_unit<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.pairs().end()?;
        visitor.visit_unit()
    }

    forward_to_deserialize_any! {
        bool i8 i16 i32 i64 u8 u16 u32 u64 f32 f64 char str string bytes byte_buf option
        unit_struct newtype_struct tuple tuple_struct map struct enum identifier ignored_any
    }
}

struct Field<'a>(&'a str);

impl<'de> IntoDeserializer<'de, Error> for Field<'de> {
    type Deserializer = Self;

    fn into_deserializer(self) -> Self {
        self
    }
}

macro_rules! parse_fields {
    ($($method:ident => $visit:ident),+) => {
        $(fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
            visitor.$visit(self.0.parse().map_err(Error::custom)?)
        })+
    };
}

impl<'de> Deserializer<'de> for Field<'de> {
    type Error = Error;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        visitor.visit_borrowed_str(self.0)
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        visitor.visit_some(self)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        visitor: V,
    ) -> Result<V::Value, Error> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _: &'static str,
        _: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        visitor.visit_enum(self)
    }

    parse_fields! {
        deserialize_bool => visit_bool,
        deserialize_i8 => visit_i8, deserialize_i16 => visit_i16,
        deserialize_i32 => visit_i32, deserialize_i64 => visit_i64,
        deserialize_u8 => visit_u8, deserialize_u16 => visit_u16,
        deserialize_u32 => visit_u32, deserialize_u64 => visit_u64,
        deserialize_f32 => visit_f32, deserialize_f64 => visit_f64
    }

    forward_to_deserialize_any! {
        char str string bytes byte_buf unit unit_struct seq tuple tuple_struct map struct
        identifier ignored_any
    }
}

impl<'de> de::EnumAccess<'de> for Field<'de> {
    type Error = Error;
    type Variant = UnitVariant;

    fn variant_seed<S: de::DeserializeSeed<'de>>(
        self,
        seed: S,
    ) -> Result<(S::Value, UnitVariant), Error> {
        Ok((seed.deserialize(self.0.into_deserializer())?, UnitVariant))
    }
}

// Like serde_urlencoded, a single form field can name a variant but cannot carry its data.
struct UnitVariant;

impl<'de> de::VariantAccess<'de> for UnitVariant {
    type Error = Error;

    fn unit_variant(self) -> Result<(), Error> {
        Ok(())
    }

    fn newtype_variant_seed<S: de::DeserializeSeed<'de>>(self, _: S) -> Result<S::Value, Error> {
        Err(Error::custom("expected unit variant"))
    }

    fn tuple_variant<V: Visitor<'de>>(self, _: usize, _: V) -> Result<V::Value, Error> {
        Err(Error::custom("expected unit variant"))
    }

    fn struct_variant<V: Visitor<'de>>(
        self,
        _: &'static [&'static str],
        _: V,
    ) -> Result<V::Value, Error> {
        Err(Error::custom("expected unit variant"))
    }
}
