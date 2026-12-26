//! The devices the user has paired, and the link that brings them here.

use keeper_events::Timestamp;
use rusqlite::params;

use super::{Result, Store, corrupt, to_sql};

/// The public key a device proves itself with in the handshake of the encrypted
/// channel: P-256, an uncompressed point.
pub type DeviceKey = [u8; 65];

impl Store {
    /// Lets a device into the channel from now on. Pinning it again changes
    /// nothing.
    pub fn pin_device(&mut self, now: Timestamp, key: &DeviceKey) -> Result<()> {
        self.commit(now, true, |transaction| {
            transaction.execute(
                "INSERT INTO devices VALUES (?1, ?2) ON CONFLICT DO NOTHING",
                params![key, to_sql(now)?],
            )?;
            Ok(())
        })
    }

    /// Every device that is let in.
    pub fn devices(&self) -> Result<Vec<DeviceKey>> {
        self.connection
            .prepare_cached("SELECT channel_key FROM devices ORDER BY channel_key")?
            .query_map([], |row| row.get::<_, Vec<u8>>(0))?
            .map(|key| {
                key?.try_into()
                    .map_err(|_| corrupt(&"the key of a device has the wrong length"))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devices_are_pinned_once() {
        let mut store = Store::in_memory().unwrap();
        assert_eq!(store.devices().unwrap(), Vec::<DeviceKey>::new());
        for key in [[2; 65], [1; 65], [2; 65]] {
            store.pin_device(1, &key).unwrap();
        }
        assert_eq!(store.devices().unwrap(), [[1; 65], [2; 65]]);
    }
}
