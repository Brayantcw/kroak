//! Turns an answer into text. Everything goes through here, so no part of an answer can
//! skip `redact`, whoever wrote it.

use super::redact;
use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{MapAccess, SeqAccess, Visitor},
};
use serde_json::Value;
use std::fmt;

/// Like `Value`, but keeps the order of the fields.
enum Tree {
    Map(Vec<(String, Tree)>),
    List(Vec<Tree>),
    Text(String),
    Other(Value),
}

impl<'de> Deserialize<'de> for Tree {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Tree;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("JSON")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut m: A) -> Result<Tree, A::Error> {
                let mut all = vec![];
                while let Some((k, v)) = m.next_entry::<String, Tree>()? {
                    all.push((redact::line(&k), v));
                }
                Ok(Tree::Map(all))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut s: A) -> Result<Tree, A::Error> {
                let mut all = vec![];
                while let Some(v) = s.next_element()? {
                    all.push(v);
                }
                Ok(Tree::List(all))
            }

            fn visit_str<E>(self, v: &str) -> Result<Tree, E> {
                Ok(Tree::Text(redact::line(v)))
            }

            fn visit_bool<E>(self, v: bool) -> Result<Tree, E> {
                Ok(Tree::Other(v.into()))
            }

            fn visit_i64<E>(self, v: i64) -> Result<Tree, E> {
                Ok(Tree::Other(v.into()))
            }

            fn visit_u64<E>(self, v: u64) -> Result<Tree, E> {
                Ok(Tree::Other(v.into()))
            }

            fn visit_f64<E>(self, v: f64) -> Result<Tree, E> {
                Ok(Tree::Other(v.into()))
            }

            fn visit_unit<E>(self) -> Result<Tree, E> {
                Ok(Tree::Other(Value::Null))
            }
        }
        d.deserialize_any(V)
    }
}

impl Serialize for Tree {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Tree::Map(m) => s.collect_map(m.iter().map(|(k, v)| (k, v))),
            Tree::List(l) => s.collect_seq(l),
            Tree::Text(t) => s.serialize_str(t),
            Tree::Other(v) => v.serialize(s),
        }
    }
}

/// YAML takes fewer tokens than JSON and is easier to read.
pub fn render<T: Serialize>(answer: &T, json: bool) -> Result<String, String> {
    let text = serde_json::to_string(answer).map_err(|e| e.to_string())?;
    let safe: Tree = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    match json {
        true => serde_json::to_string_pretty(&safe).map_err(|e| e.to_string()),
        false => serde_saphyr::to_string(&safe).map_err(|e| e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_string_is_cleaned_and_the_order_stays() {
        #[derive(Serialize)]
        struct Answer {
            z: Vec<&'static str>,
            a: (i64, Option<bool>),
        }
        let answer = Answer { z: vec!["probe exec mysql --password=HUNTER2 ping"], a: (3, None) };
        let text = render(&answer, true).unwrap();
        assert!(!text.contains("HUNTER2") && text.find("\"z\"") < text.find("\"a\""), "{text}");
        assert!(render(&answer, false).unwrap().starts_with("z:"));
    }
}
