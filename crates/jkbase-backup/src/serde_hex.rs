//! Serde forms for the seal types, which carry no serde themselves: ids as the lower-case hex
//! `to_hex` writes (anything else is refused), keys as base64, encodings by name.

pub(crate) mod object_id {
    use jkbase_seal::ObjectId;
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(id: &ObjectId, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&id.to_hex())
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<ObjectId, D::Error> {
        let s = String::deserialize(d)?;
        ObjectId::from_hex(&s).map_err(D::Error::custom)
    }
}

pub(crate) mod object_key {
    use jkbase_seal::ObjectKey;
    use serde::{Deserialize, Deserializer, Serializer, de::Error};
    use zeroize::Zeroizing;

    pub fn serialize<S: Serializer>(k: &ObjectKey, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&k.to_secret_base64())
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<ObjectKey, D::Error> {
        let s = Zeroizing::new(String::deserialize(d)?);
        ObjectKey::from_secret_base64(&s).map_err(D::Error::custom)
    }
}

pub(crate) mod encoding {
    use jkbase_seal::Encoding;
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn name(e: Encoding) -> &'static str {
        match e {
            Encoding::None => "none",
            Encoding::Zstd => "zstd",
        }
    }
    pub fn serialize<S: Serializer>(e: &Encoding, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(name(*e))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Encoding, D::Error> {
        match String::deserialize(d)?.as_str() {
            "none" => Ok(Encoding::None),
            "zstd" => Ok(Encoding::Zstd),
            other => Err(D::Error::custom(format!("unknown encoding {other}"))),
        }
    }
}
