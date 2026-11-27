//! MOAVI: an optional base64 field (absent / null = None).
use data_encoding::BASE64;
use serde::{Deserialize, Serializer};

pub fn serialize<S: Serializer, B: AsRef<[u8]>>(
    bytes: &Option<B>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match bytes {
        Some(bytes) => serializer.serialize_str(&BASE64.encode(bytes.as_ref())),
        None => serializer.serialize_none(),
    }
}

pub fn deserialize<'de, D: serde::Deserializer<'de>, B: From<Vec<u8>>>(
    deserializer: D,
) -> Result<Option<B>, D::Error> {
    let Some(s) = Option::<String>::deserialize(deserializer)? else {
        return Ok(None);
    };
    Ok(Some(
        BASE64
            .decode(s.as_bytes())
            .map_err(serde::de::Error::custom)?
            .into(),
    ))
}
