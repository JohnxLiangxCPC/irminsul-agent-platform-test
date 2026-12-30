//! Decode objects before schema validation so duplicate keys (even escaped
//! ones) cannot disappear. The workflow language has only integer numbers.
use crate::Error;
use serde::{
    Deserialize, Deserializer,
    de::{self, MapAccess, SeqAccess, Visitor},
};
use serde_json::{Map, Value};
use std::fmt;

struct Unique(Value);
struct Strict;

impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(Strict)
    }
}
impl<'de> Visitor<'de> for Strict {
    type Value = Unique;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("workflow JSON")
    }
    fn visit_bool<E>(self, v: bool) -> Result<Unique, E> {
        Ok(Unique(v.into()))
    }
    fn visit_str<E>(self, v: &str) -> Result<Unique, E> {
        Ok(Unique(v.into()))
    }
    fn visit_i64<E>(self, v: i64) -> Result<Unique, E> {
        Ok(Unique(v.into()))
    }
    fn visit_u64<E>(self, v: u64) -> Result<Unique, E> {
        Ok(Unique(v.into()))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<Unique, A::Error> {
        let mut fields = Map::new();
        while let Some((name, Unique(v))) = a.next_entry::<String, Unique>()? {
            if fields.insert(name, v).is_some() {
                return Err(de::Error::custom("duplicate field"));
            }
        }
        Ok(Unique(Value::Object(fields)))
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<Unique, A::Error> {
        let mut items = vec![];
        while let Some(Unique(v)) = a.next_element()? {
            items.push(v)
        }
        Ok(Unique(Value::Array(items)))
    }
}

pub(crate) fn decode(bytes: &[u8]) -> Result<Value, Error> {
    serde_json::from_slice::<Unique>(bytes)
        .map(|x| x.0)
        .map_err(|_| Error::Format)
}

pub(crate) fn sensitive(value: &Value) -> bool {
    match value {
        Value::Object(o) => o
            .iter()
            .any(|(k, v)| definition::sensitive_text(k) || sensitive(v)),
        Value::Array(a) => a.iter().any(sensitive),
        Value::String(s) => definition::sensitive_text(s),
        _ => false,
    }
}
