//! Bounded replay admission for authenticated read-only Profile requests.

use std::{
    collections::{HashSet, VecDeque},
    sync::Mutex,
    time::Instant,
};

use sha2::{Digest, Sha256};

use crate::{Fingerprint, SESSION_TTL, python_space};

const CAPACITY: usize = 100_000;

/// The browser's canonical, normalized operation identity.
pub struct ContractRequestId(String);

impl ContractRequestId {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        let value = value.trim_matches(python_space);
        let bytes = value.as_bytes();
        if bytes.len() != 36
            || !matches!(bytes[14], b'1'..=b'8')
            || !matches!(bytes[19].to_ascii_lowercase(), b'8' | b'9' | b'a' | b'b')
            || !bytes.iter().enumerate().all(|(index, byte)| {
                if matches!(index, 8 | 13 | 18 | 23) {
                    *byte == b'-'
                } else {
                    byte.is_ascii_hexdigit()
                }
            })
        {
            return None;
        }
        Some(Self(value.to_ascii_lowercase()))
    }

    /// Return the normalized UUID for Broker request correlation.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReadReplayError {
    Replayed,
    Capacity,
    Unavailable,
}

#[derive(Default)]
pub(crate) struct ReadReplayGuard(Mutex<ReadReplayState>);

#[derive(Default)]
struct ReadReplayState {
    ids: HashSet<Fingerprint>,
    // The idle interval is fixed and insertion happens under the same lock.
    // Entries retire in insertion order without extending their own horizon.
    expires: VecDeque<(Instant, Fingerprint)>,
}

impl ReadReplayGuard {
    pub(crate) fn consume(
        &self,
        journal_session: &str,
        request: &ContractRequestId,
    ) -> Result<(), ReadReplayError> {
        let key = Sha256::new()
            .chain_update(journal_session.as_bytes())
            .chain_update(request.as_str().as_bytes())
            .finalize()
            .into();
        self.0
            .lock()
            .map_err(|_| ReadReplayError::Unavailable)?
            .consume_at(key, Instant::now(), CAPACITY)
    }
}

impl ReadReplayState {
    fn consume_at(
        &mut self,
        key: Fingerprint,
        now: Instant,
        capacity: usize,
    ) -> Result<(), ReadReplayError> {
        while self.expires.front().is_some_and(|(until, _)| *until <= now) {
            let (_, expired) = self.expires.pop_front().expect("front was expired");
            self.ids.remove(&expired);
        }
        if self.ids.contains(&key) {
            return Err(ReadReplayError::Replayed);
        }
        if self.ids.len() >= capacity {
            return Err(ReadReplayError::Capacity);
        }
        self.ids
            .try_reserve(1)
            .map_err(|_| ReadReplayError::Capacity)?;
        self.expires
            .try_reserve(1)
            .map_err(|_| ReadReplayError::Capacity)?;
        self.ids.insert(key);
        self.expires.push_back((now + SESSION_TTL, key));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn normalizes_only_the_browser_uuid_versions_and_variant() {
        let id = ContractRequestId::parse(" 664A59BB-7099-49E3-BA02-09EB50D53329 ").unwrap();
        assert_eq!(id.as_str(), "664a59bb-7099-49e3-ba02-09eb50d53329");
        for bad in [
            "664a59bb-7099-09e3-ba02-09eb50d53329",
            "664a59bb-7099-49e3-7a02-09eb50d53329",
            "664a59bb709949e3ba0209eb50d53329",
        ] {
            assert!(ContractRequestId::parse(bad).is_none());
        }
    }

    #[test]
    fn read_ids_share_the_journal_scope_and_survive_for_their_original_term() {
        let mut state = ReadReplayState::default();
        let now = Instant::now();
        let first = [1; 32];
        let second = [2; 32];
        assert_eq!(state.consume_at(first, now, 1), Ok(()));
        let later = now + Duration::from_secs(1);
        assert_eq!(
            state.consume_at(first, later, 1),
            Err(ReadReplayError::Replayed)
        );
        assert_eq!(
            state.consume_at(second, later, 1),
            Err(ReadReplayError::Capacity)
        );
        assert_eq!(state.consume_at(second, now + SESSION_TTL, 1), Ok(()));

        let guard = ReadReplayGuard::default();
        let id = ContractRequestId::parse("664a59bb-7099-49e3-ba02-09eb50d53329").unwrap();
        assert_eq!(guard.consume("journal-a", &id), Ok(()));
        assert_eq!(
            guard.consume("journal-a", &id),
            Err(ReadReplayError::Replayed)
        );
        assert_eq!(guard.consume("journal-b", &id), Ok(()));
    }
}
