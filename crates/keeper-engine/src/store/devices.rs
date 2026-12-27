//! The devices the user has paired, and the link that brings them here.

use keeper_events::Timestamp;
use rusqlite::params;

use super::settings::{PAIRED_AT, put_link_generation};
use super::{Result, Store, corrupt, to_json, to_sql};

/// The public key a device proves itself with in the handshake of the encrypted
/// channel: P-256, an uncompressed point.
pub type DeviceKey = [u8; 65];

/// A phone that was paired.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Phone {
    pub channel_key: DeviceKey,
    /// The public key that its commands are signed with: P-256, an uncompressed
    /// point.
    pub command_key: [u8; 65],
    /// SHA-256 of what the phone said about itself when it was paired.
    pub claims_sha256: [u8; 32],
    /// What it got for an answer: a serialized `SignedPairingReceipt`.
    pub receipt: Vec<u8>,
}

impl Store {
    /// Lets a device into the channel from now on. Pinning it again changes
    /// nothing.
    pub fn pin_device(&mut self, now: Timestamp, key: &DeviceKey) -> Result<()> {
        self.commit(now, true, |transaction| {
            transaction.execute(
                "INSERT INTO devices (channel_key, pinned_at) VALUES (?1, ?2)
                 ON CONFLICT DO NOTHING",
                params![key, to_sql(now)?],
            )?;
            Ok(())
        })
    }

    /// Pins the first phone, together with the link that it came through. From now
    /// on, this Keeper [is paired](Store::paired_at). Returns `false`, and changes
    /// nothing, if it was before.
    pub fn pair(&mut self, now: Timestamp, phone: &Phone, link_generation: u64) -> Result<bool> {
        let time = to_json(&now)?;
        self.commit(now, true, |transaction| {
            let is_first = transaction.execute(
                "INSERT INTO settings VALUES (?1, ?2) ON CONFLICT DO NOTHING",
                params![PAIRED_AT, time],
            )?;
            if is_first == 0 {
                return Ok(false);
            }
            transaction.execute(
                "INSERT INTO devices VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    phone.channel_key,
                    to_sql(now)?,
                    phone.command_key,
                    phone.claims_sha256,
                    phone.receipt
                ],
            )?;
            put_link_generation(transaction, link_generation)?;
            Ok(true)
        })
    }

    /// Tells whether the device was pinned.
    pub fn remove_device(&mut self, now: Timestamp, key: &DeviceKey) -> Result<bool> {
        self.commit(now, true, |transaction| {
            let removed =
                transaction.execute("DELETE FROM devices WHERE channel_key = ?1", params![key])?;
            Ok(removed == 1)
        })
    }

    /// Every device that is let in.
    pub fn devices(&self) -> Result<Vec<DeviceKey>> {
        self.connection
            .prepare_cached("SELECT channel_key FROM devices ORDER BY channel_key")?
            .query_map([], |row| row.get::<_, Vec<u8>>(0))?
            .map(|key| fixed(key?))
            .collect()
    }

    /// The devices among them that can sign commands.
    pub fn phones(&self) -> Result<Vec<Phone>> {
        self.connection
            .prepare_cached(
                "SELECT channel_key, command_key, claims_sha256, receipt FROM devices
                 WHERE command_key IS NOT NULL ORDER BY channel_key",
            )?
            .query_map([], |row| {
                Ok((
                    row.get::<_, Vec<u8>>(0)?,
                    row.get::<_, Vec<u8>>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                    row.get(3)?,
                ))
            })?
            .map(|row| {
                let (channel_key, command_key, claims_sha256, receipt) = row?;
                Ok(Phone {
                    channel_key: fixed(channel_key)?,
                    command_key: fixed(command_key)?,
                    claims_sha256: fixed(claims_sha256)?,
                    receipt,
                })
            })
            .collect()
    }
}

fn fixed<const N: usize>(bytes: Vec<u8>) -> Result<[u8; N]> {
    bytes
        .try_into()
        .map_err(|_| corrupt(&"something about a device has the wrong length"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn phone(number: u8) -> Phone {
        Phone {
            channel_key: [number; 65],
            command_key: [number + 100; 65],
            claims_sha256: [number; 32],
            receipt: vec![number],
        }
    }

    #[test]
    fn devices_are_pinned_once() {
        let mut store = Store::in_memory().unwrap();
        assert_eq!(store.devices().unwrap(), Vec::<DeviceKey>::new());
        for key in [[2; 65], [1; 65], [2; 65]] {
            store.pin_device(1, &key).unwrap();
        }
        assert_eq!(store.devices().unwrap(), [[1; 65], [2; 65]]);
        assert_eq!(store.phones().unwrap(), []);
        assert_eq!(store.paired_at().unwrap(), None);
    }

    #[test]
    fn a_keeper_is_paired_once_and_stays_so() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("keeper.db");
        let mut store = Store::open(&path).unwrap();
        assert!(store.pair(5, &phone(1), 7).unwrap());
        assert!(!store.pair(6, &phone(2), 8).unwrap());
        drop(store);

        let mut store = Store::open(&path).unwrap();
        assert_eq!(store.phones().unwrap(), [phone(1)]);
        assert_eq!(store.devices().unwrap(), [[1; 65]]);
        assert_eq!(store.link_generation().unwrap(), 7);
        assert_eq!(store.paired_at().unwrap(), Some(5));

        // Otherwise, whoever can remove the phone could pair another one.
        assert!(store.remove_device(7, &[1; 65]).unwrap());
        assert!(!store.remove_device(7, &[1; 65]).unwrap());
        assert_eq!(store.devices().unwrap(), Vec::<DeviceKey>::new());
        assert_eq!(store.paired_at().unwrap(), Some(5));
        assert!(!store.pair(8, &phone(2), 9).unwrap());
    }

    /// The engine writes from its thread while a phone is paired from another.
    #[test]
    fn two_stores_can_write_to_one_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("keeper.db");
        let first = Store::open(&path).unwrap();
        let writers = [first, Store::open(&path).unwrap()].map(|mut store| {
            std::thread::spawn(move || {
                for time in 1..=50 {
                    store.set_heard_until(time, time).unwrap();
                    store.set_link_generation(time, time).unwrap();
                }
            })
        });
        for writer in writers {
            writer.join().unwrap();
        }
        let store = Store::open(&path).unwrap();
        assert_eq!(store.link_generation().unwrap(), 50);
    }
}
