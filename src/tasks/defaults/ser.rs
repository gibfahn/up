/*!
Convert between yaml and plist values, preserving plist binary data.

`serde_yaml` can't serialize binary data (<https://github.com/dtolnay/serde-yaml/issues/91>), and
silently drops the standard `!!binary` tag when parsing, so binary data is represented as a base64
string with a local `!data` tag instead, e.g. `!data SGVsbG8=`.
*/

use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use plist::Value;
use serde::de::Error as _;
use serde_yaml::Mapping;
use serde_yaml::Value as YamlValue;
use serde_yaml::value::Tag;
use serde_yaml::value::TaggedValue;

/// Yaml tag used for plist binary data.
const DATA_TAG: &str = "!data";

/// Convert a plist value to yaml, representing binary data as `!data <base64>`.
pub(super) fn plist_to_yaml(value: &Value) -> Result<YamlValue, serde_yaml::Error> {
    Ok(match value {
        Value::Array(arr) => {
            YamlValue::Sequence(arr.iter().map(plist_to_yaml).collect::<Result<_, _>>()?)
        }
        Value::Dictionary(dict) => YamlValue::Mapping(
            dict.iter()
                .map(|(k, v)| Ok((YamlValue::String(k.clone()), plist_to_yaml(v)?)))
                .collect::<Result<Mapping, serde_yaml::Error>>()?,
        ),
        Value::Data(bytes) => YamlValue::Tagged(Box::new(TaggedValue {
            tag: Tag::new(DATA_TAG),
            value: YamlValue::String(BASE64_STANDARD.encode(bytes)),
        })),
        _ => serde_yaml::to_value(value)?,
    })
}

/// Convert a yaml value to plist, parsing `!data <base64>` values as binary data.
pub(super) fn yaml_to_plist(value: YamlValue) -> Result<Value, serde_yaml::Error> {
    Ok(match value {
        YamlValue::Sequence(seq) => Value::Array(
            seq.into_iter()
                .map(yaml_to_plist)
                .collect::<Result<_, _>>()?,
        ),
        YamlValue::Mapping(mapping) => Value::Dictionary(
            mapping
                .into_iter()
                .map(|(k, v)| Ok((serde_yaml::from_value::<String>(k)?, yaml_to_plist(v)?)))
                .collect::<Result<_, serde_yaml::Error>>()?,
        ),
        YamlValue::Tagged(tagged) if tagged.tag == DATA_TAG => {
            let YamlValue::String(encoded) = tagged.value else {
                return Err(serde_yaml::Error::custom(format!(
                    "{DATA_TAG} value must be a base64 string, found: {:?}",
                    tagged.value
                )));
            };
            // Allow wrapping long values over multiple lines.
            let encoded: String = encoded.split_ascii_whitespace().collect();
            Value::Data(BASE64_STANDARD.decode(encoded).map_err(|e| {
                serde_yaml::Error::custom(format!("invalid base64 in {DATA_TAG} value: {e}"))
            })?)
        }
        _ => serde_yaml::from_value(value)?,
    })
}

#[cfg(test)]
mod tests {
    use crate::tasks::defaults::ser::plist_to_yaml;
    use crate::tasks::defaults::ser::yaml_to_plist;
    use color_eyre::Result;
    use color_eyre::eyre::ensure;
    use test_log::test;
    use testutils::ensure_eq;
    use tracing::info;

    #[test]
    fn test_serialize_binary() -> Result<()> {
        // Modified version of ~/Library/Preferences/com.apple.humanunderstanding.plist
        let binary_plist_as_hex = "62706c6973743030d101025f10124861736847656e657261746f722e73616c744f10201111111122222222333333334444444455555555666666667777777788888888080b200000000000000101000000000000000300000000000000000000000000000043";
        let expected_yaml =
            "HashGenerator.salt: !data ERERESIiIiIzMzMzRERERFVVVVVmZmZmd3d3d4iIiIg=\n";

        let binary_plist = hex::decode(binary_plist_as_hex)?;

        let value: plist::Value = plist::from_bytes(&binary_plist)?;
        info!("Plist value: {value:?}");
        let yaml_string = serde_yaml::to_string(&plist_to_yaml(&value)?)?;
        info!("Yaml value: {yaml_string}");
        ensure_eq!(expected_yaml, yaml_string);

        // Converting back should give the original plist.
        let round_tripped = yaml_to_plist(serde_yaml::from_str(&yaml_string)?)?;
        ensure_eq!(value, round_tripped);
        Ok(())
    }

    #[test]
    fn test_deserialize_binary() -> Result<()> {
        let yaml = "
            data: !data SGVs
                bG8=
            nested: [{inner: !data V29ybGQ=}]
            int: 1
            string: '!data not data'
        ";
        let expected = plist::Value::Dictionary(plist::Dictionary::from_iter([
            ("data", plist::Value::Data(b"Hello".to_vec())),
            (
                "nested",
                plist::Value::Array(vec![plist::Value::Dictionary(
                    plist::Dictionary::from_iter([(
                        "inner",
                        plist::Value::Data(b"World".to_vec()),
                    )]),
                )]),
            ),
            ("int", plist::Value::Integer(1.into())),
            ("string", plist::Value::String("!data not data".to_owned())),
        ]));
        ensure_eq!(expected, yaml_to_plist(serde_yaml::from_str(yaml)?)?);

        for invalid in ["!data not*base64", "!data [1, 2]"] {
            ensure!(
                yaml_to_plist(serde_yaml::from_str(invalid)?).is_err(),
                "Expected {invalid:?} to fail to convert."
            );
        }
        Ok(())
    }
}
