//! Looks for a key in what a program has written. For tests only: the crate's
//! own and `examples/signed_check.rs`, which includes this file.

/// The first form of `key` that occurs in `data`.
pub fn find(data: &[u8], key: &[u8; 32]) -> Option<&'static str> {
    let hex = hex::encode(key);
    let decimal = format!("{key:?}");
    let base64 = base64_prefix(key);
    let forms = [
        ("raw bytes", key.to_vec()),
        ("lowercase hex", hex.clone().into_bytes()),
        ("uppercase hex", hex.to_uppercase().into_bytes()),
        (
            "list of numbers",
            decimal.trim_matches(['[', ']']).to_owned().into_bytes(),
        ),
        (
            "compact list of numbers",
            decimal
                .trim_matches(['[', ']'])
                .replace(' ', "")
                .into_bytes(),
        ),
        ("base64", base64.clone().into_bytes()),
        (
            "url-safe base64",
            base64.replace('+', "-").replace('/', "_").into_bytes(),
        ),
    ];
    forms
        .into_iter()
        .find(|(_, form)| data.windows(form.len()).any(|window| window == form))
        .map(|(name, _)| name)
}

/// Without the last character and the padding, which depend on what follows.
fn base64_prefix(key: &[u8; 32]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in key.chunks(3) {
        let mut group = [0; 4];
        group[1..=chunk.len()].copy_from_slice(chunk);
        let bits = u32::from_be_bytes(group);
        for position in 0..chunk.len() {
            let index = bits >> (18 - 6 * position) & 0x3f;
            out.push(char::from(ALPHABET[index as usize]));
        }
        if chunk.len() == 3 {
            out.push(char::from(ALPHABET[(bits & 0x3f) as usize]));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_every_form() {
        let key: [u8; 32] = std::array::from_fn(|i| 0xff - i as u8 * 5);
        for (name, written) in [
            ("raw bytes", key.to_vec()),
            ("lowercase hex", format!("0x{}", hex::encode(key)).into()),
            ("uppercase hex", hex::encode_upper(key).into()),
            ("list of numbers", format!("{key:?}").into()),
            (
                "compact list of numbers",
                format!("{key:?}").replace(' ', "").into(),
            ),
            // From `base64` and `tr '+/' '-_'`.
            (
                "base64",
                "//r18Ovm4dzX0s3Iw765tK+qpaCblpGMh4J9eHNuaWQ=".into(),
            ),
            (
                "url-safe base64",
                "__r18Ovm4dzX0s3Iw765tK-qpaCblpGMh4J9eHNuaWQ".into(),
            ),
        ] {
            let data = [b"before ", &written[..], b" after"].concat();
            assert_eq!(find(&data, &key), Some(name));
        }
        assert_eq!(find(b"nothing here", &key), None);
    }
}
