use std::hash::BuildHasher;
use std::hash::RandomState;
use std::num::NonZeroU8;
use std::time::Duration;

use chrono_machines::Exponential;
use chrono_machines::Retry;

const RECONNECT_MAX_DELAY: Duration = Duration::from_secs(30);

pub(crate) fn retry(base: Duration, attempts: Option<NonZeroU8>) -> Option<Retry> {
    Exponential::new(base.min(RECONNECT_MAX_DELAY), 2.0, RECONNECT_MAX_DELAY, 1.0)
        .map(|shape| Retry::new(shape.into(), attempts))
}

pub(crate) fn reconnect_retry(base: Duration) -> Option<Retry> {
    retry(base, None)
}

pub(crate) fn draw() -> u64 {
    RandomState::new().hash_one(0_u8)
}
