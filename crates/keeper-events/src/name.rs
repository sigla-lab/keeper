use std::fmt;

use serde::{Deserialize, Serialize};

/// Not 1 to 64 characters out of `A-Z a-z 0-9 . _ : -`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidName(String);

impl fmt::Display for InvalidName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let shown: String = self.0.chars().take(80).collect();
        write!(
            f,
            "{shown:?} is not 1 to 64 characters out of A-Z a-z 0-9 . _ : -"
        )
    }
}

impl std::error::Error for InvalidName {}

macro_rules! name {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);

        impl $name {
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = InvalidName;

            fn try_from(text: String) -> Result<Self, InvalidName> {
                let allowed = |byte: u8| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte);
                if (1..=64).contains(&text.len()) && text.bytes().all(allowed) {
                    Ok(Self(text))
                } else {
                    Err(InvalidName(text))
                }
            }
        }

        impl std::str::FromStr for $name {
            type Err = InvalidName;

            fn from_str(text: &str) -> Result<Self, InvalidName> {
                text.to_owned().try_into()
            }
        }

        impl From<$name> for String {
            fn from(name: $name) -> Self {
                name.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

name! {
    /// Names one write for the life of a deployment. Chosen by the strategy.
    IntentKey
}

name! {
    /// Names a timer within a deployment. Chosen by the strategy.
    TimerId
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_documented_characters() {
        let longest = "k".repeat(64);
        for good in ["a", "buy-1767225600000", "A.b_c:d-9", &longest] {
            assert_eq!(good.parse::<IntentKey>().unwrap().as_str(), good);
        }
        let too_long = "k".repeat(65);
        for bad in ["", "a b", "a/b", "é", "a\n", &too_long] {
            assert!(bad.parse::<IntentKey>().is_err(), "{bad:?}");
        }
    }
}
